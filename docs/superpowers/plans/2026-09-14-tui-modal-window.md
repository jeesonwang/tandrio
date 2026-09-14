# TUI Skills / MCP / Resume / Help 独立浮窗 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: 使用 superpowers:subagent-driven-development（推荐）或 superpowers:executing-plans 按任务执行。步骤用 checkbox 跟踪。

**Goal:** 把 `/skills`、`/mcps`、`/resume`、`/help` 从 transcript 底部 8 行卡改成共享的居中浮窗（搜索栏 + 可折叠分组 + 底栏快捷键），操作语义保持不变。

**Architecture:** `extensions_ui` 放分组纯函数（不依赖 ratatui）。`tui/modal_window.rs` 只画 chrome。`tui/modal_list.rs` 管搜索/折叠/可见行/滚动。`TuiView` 同一时刻一份 `ModalListState` + `ModalWindowState`；四个 setter 互斥。`session_ui` 在 `build_skills_overlay` 写入 `SkillModalGroup`（`SessionWiring.skill_user_dir` / `skill_home`），Resume 条目补 `modified`。`allocate_screen` 不再把这四张算进 `slash_rows`。

**Tech Stack:** 现有 ratatui / crossterm；不新增 crate。几何对齐 Grok `ModalSizing::{large,medium}` 与 `compute_modal_dims`。

**Spec:** [2026-09-14-tui-modal-window-design.md](../specs/2026-09-14-tui-modal-window-design.md)

## Global Constraints

- 无 Tab、无 vim、无 click-outside 关闭、无 footer 可点、无 embedded 模式。
- 不改 `SetSkillEnabled`、写盘、斜杠解析、Skill 名规范化、MCP 连接、会话删盘语义。
- `/model` `/copy` `/rewind` `/status` `/rename` `/queue`、权限卡、`/delete`、slash / `@` 仍是底卡或下拉。
- `InputEvent` 不新增变体。Esc / `[X]` 关窗不发事件。Ctrl+C 关窗仍发 `CtrlC`。
- `extensions_ui` **禁止** `use crate::tui::…`（模块循环）。
- 工作目录：仓库根 `/Users/wjs/work/ossp/nanobuild`。测试：`cargo test -p nanobuild --lib <filter>`（一次一个 filter）。
- 每个任务单独提交；不要 `git add .`；不要把无关 spec/plan 塞进本功能提交。
- crate 名是 `nanobuild`，不是 `nanobuild-tui`。

---

## 文件结构

| 路径 | 职责 |
| --- | --- |
| `crates/nanobuild/src/extensions_ui.rs` | 分组枚举、分类、组头文案 |
| `crates/nanobuild/src/tui/modal_window.rs` | chrome：尺寸、Clear、圆角框、标题、`[X]`、底栏（过窄折行） |
| `crates/nanobuild/src/tui/modal_list.rs` | 查询、折叠、可见行、滚动偏移、选中钳位 |
| `crates/nanobuild/src/tui/mod.rs` | `mod modal_window; mod modal_list;` |
| `crates/nanobuild/src/tui/slash.rs` | Help 行拆成 Keyboard / Commands，session 行当字幕 |
| `crates/nanobuild/src/session_ui.rs` | `SessionPickerEntry.modified`；`SkillsOverlayItem` 带组；`build_skills_overlay` 分类 |
| `crates/nanobuild/src/tui/app.rs` | 绘制、键鼠、四窗互斥、`slash_rows` 不计这四张 |
| `README.md` / `README.zh-CN.md` | 浮窗一句 |

执行顺序：**T1 → T2 → T3 → T4 → T5 → T6 → T7 → T8 → T9**。

## 计划审核订正（执行前必读）

1. **打开时选中第一条叶子，不是组头。** 今日 `selected = 0` 是第一条 Skill / 第一条会话。加组头后 0 是组头，Enter 会变成折叠而不是调用。`ModalListState` 用 `fresh: true`，第一次 `sync_selection` 跳到第一条 `VisibleRow::Leaf`。
2. **`TuiView` 只持有一份 `modal_list` / `modal_chrome`。** 四窗互斥。`set_*` 从 `None → Some` 时 `ModalListState::default()`（fresh=true，query 空，折叠空）。`Some → Some` 刷新时保留 query/折叠，按 identity 保住选中。
3. **现有 help / resume 的 8 行卡断言会红。** `help_overlay_scrollbar_when_more_than_eight_rows`、`resume_picker_has_no_gutter_with_seven_rows`、`help_overlay_swallows_clicks_outside_the_card` 的 `card_layout` 必须在对应任务里改成浮窗矩形，不要为了保绿继续画底卡。
4. **`SessionPickerEntry` 加 `modified` 会编译失败。** T4 必须改 `app.rs` 里所有结构体字面量（约 16 处）和 `resume_picker_entries`。测试用 `UNIX_EPOCH` 即可。
5. **Skills 分组用 `Path` 组件，不要 `source.ends_with("/.nanobuild/skills")` 字符串。** `{user_dir}/skills` 等于 `~/.nanobuild/skills` 时是 User，必须先比 `user_dir`。
6. **`skills_invoke_selected` / `skills_toggle_selected` / MCP `r` 必须看可见行身份，不要再 `overlay.selected` 当叶子下标。** 组头上 Space/`r`（MCP）/Resume `d` 为空操作。
7. **Resume 的 `SessionPickerState.query` 迁到 `modal_list.query`。** T8 之前 Resume 仍可走旧字段；T8 删掉 picker 自己的 query，避免两套过滤。
8. **权限卡开着不画浮窗，但状态可仍开着。** 输入仍进权限卡。`/new` 必须把四张都清掉（今日已清 mcps/skills，补 help/picker 若有漏）。
9. **`cargo test -p nanobuild` 不能一次传多个测试名。** 每个 Step 一个 filter。
10. **Skills 分组在快照写入，禁止 TuiView 猜 `NANOBUILD_HOME`。** `run_session_loop_with_factory` 的 `_wiring` 今日未使用；T6 把它传进 loop，`build_skills_overlay(..., user_dir, home)` 调 `classify_skill_source`。`SkillsOverlayItem::Skill { skill, group }`。测试夹具显式写 `group: User`，不要设 `v.skill_user_dir`。
11. **`ModalListState` 必须有 `scroll`。** 选中行始终夹在 content 列表高度内。Page 步长用该高度，停用 `overlay_page_step()` 的 `MAX_BODY_ROWS`（8）。停用 `move_skills_selection` / `move_mcps_selection` 对 `overlay.selected` 的修改。
12. **`set_session_picker(Some)` 不得一律 reset。** `None → Some` 才 reset；删除刷新是 `Some → Some`，按 path 保住选中与 query。
13. **四个 setter 共用 `dismiss_peer_modals()`。** 今日 `set_mcps`/`set_skills` 不清 picker，`set_session_picker` 不清 mcps/skills。T5 引入该函数，T6–T8 必须调用。
14. **`retain_selection` 叶子消失时先找同组 Header。** 清查询后折叠恢复必须落到组头，不能 `first_leaf_index` 跳到别组。
15. **Ctrl+C 在 `handle_crossterm` 约 478 行。** 今日清 picker/help/copy，**不清 mcps/skills**。T9 在该 match 臂加 `self.mcps = None; self.skills = None;`（或 `close_modal()`）。

---

### Task 1: 分组纯函数

**Files:**
- Modify: `crates/nanobuild/src/extensions_ui.rs`
- Test: 同文件 `#[cfg(test)]`

**Interfaces:**
- Consumes: `mcp::McpServerStatus`
- Produces:
  - `pub enum SkillModalGroup { Project, User, Config, Diagnostics }`
  - `pub enum McpModalGroup { Ready, Attention, Disabled }`
  - `pub enum ResumeAgeGroup { Today, ThisWeek, Older }`
  - `pub fn classify_skill_source(source: &Path, user_dir: Option<&Path>, home: Option<&Path>) -> SkillModalGroup`
  - `pub fn mcp_modal_group(status: McpServerStatus) -> McpModalGroup`
  - `pub fn resume_age_group(modified: SystemTime, now: SystemTime) -> ResumeAgeGroup`
  - `pub fn skill_group_header(group: SkillModalGroup, n: usize) -> String`
  - `pub fn mcp_group_header(group: McpModalGroup, n: usize) -> String`
  - `pub fn resume_group_header(group: ResumeAgeGroup, n: usize) -> String`

- [ ] **Step 1: 写失败测试**

在 `extensions_ui.rs` 顶部 `use` 增加：

```rust
use std::path::{Component, Path};
use std::time::{Duration, SystemTime};
```

（若已有 `use std::path::Path` 则合并，不要重复。）文件末尾 `#[cfg(test)]` 的 tests 模块追加：

```rust
    #[test]
    fn classify_skill_source_user_before_nanobuild_suffix() {
        let home = Path::new("/Users/me");
        let user_dir = Path::new("/Users/me/.nanobuild");
        assert_eq!(
            classify_skill_source(
                Path::new("/Users/me/.nanobuild/skills"),
                Some(user_dir),
                Some(home)
            ),
            SkillModalGroup::User
        );
        assert_eq!(
            classify_skill_source(
                Path::new("/Users/me/.agents/skills"),
                Some(user_dir),
                Some(home)
            ),
            SkillModalGroup::User
        );
        assert_eq!(
            classify_skill_source(
                Path::new("/repo/.nanobuild/skills"),
                Some(user_dir),
                Some(home)
            ),
            SkillModalGroup::Project
        );
        assert_eq!(
            classify_skill_source(
                Path::new("/repo/.agents/skills"),
                Some(user_dir),
                Some(home)
            ),
            SkillModalGroup::Project
        );
        assert_eq!(
            classify_skill_source(
                Path::new("/opt/team-skills"),
                Some(user_dir),
                Some(home)
            ),
            SkillModalGroup::Config
        );
    }

    #[test]
    fn mcp_and_resume_groups_and_headers() {
        assert_eq!(mcp_modal_group(McpServerStatus::Ready), McpModalGroup::Ready);
        assert_eq!(
            mcp_modal_group(McpServerStatus::Connecting),
            McpModalGroup::Ready
        );
        assert_eq!(
            mcp_modal_group(McpServerStatus::Failed),
            McpModalGroup::Attention
        );
        assert_eq!(
            mcp_modal_group(McpServerStatus::AuthRequired),
            McpModalGroup::Attention
        );
        assert_eq!(
            mcp_modal_group(McpServerStatus::Disabled),
            McpModalGroup::Disabled
        );
        assert_eq!(
            mcp_modal_group(McpServerStatus::Stopped),
            McpModalGroup::Disabled
        );
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert_eq!(
            resume_age_group(now - Duration::from_secs(23 * 3600), now),
            ResumeAgeGroup::Today
        );
        assert_eq!(
            resume_age_group(now + Duration::from_secs(5), now),
            ResumeAgeGroup::Today
        );
        assert_eq!(
            resume_age_group(now - Duration::from_secs(2 * 86400), now),
            ResumeAgeGroup::ThisWeek
        );
        assert_eq!(
            resume_age_group(now - Duration::from_secs(8 * 86400), now),
            ResumeAgeGroup::Older
        );
        assert_eq!(skill_group_header(SkillModalGroup::Project, 1), "Project (1 skill)");
        assert_eq!(skill_group_header(SkillModalGroup::Project, 2), "Project (2 skills)");
        assert_eq!(
            skill_group_header(SkillModalGroup::Diagnostics, 3),
            "Diagnostics (3)"
        );
        assert_eq!(mcp_group_header(McpModalGroup::Attention, 1), "Needs attention (1 server)");
        assert_eq!(mcp_group_header(McpModalGroup::Ready, 2), "Ready (2 servers)");
        assert_eq!(resume_group_header(ResumeAgeGroup::Today, 4), "Today (4)");
        assert_eq!(
            resume_group_header(ResumeAgeGroup::ThisWeek, 1),
            "This week (1)"
        );
        assert_eq!(resume_group_header(ResumeAgeGroup::Older, 2), "Older (2)");
    }
```

- [ ] **Step 2: 跑测试确认失败**

Run:

```bash
cargo test -p nanobuild --lib classify_skill_source_user_before_nanobuild_suffix
```

Expected: FAIL，`cannot find function classify_skill_source`（或同类 unresolved）。

- [ ] **Step 3: 实现**

在 `extensions_ui.rs` 的 `FALLBACK_DETAIL_COLS` 之后插入（`Path` / `SystemTime` 的 use 放文件顶）：

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SkillModalGroup {
    Project,
    User,
    Config,
    Diagnostics,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum McpModalGroup {
    Ready,
    Attention,
    Disabled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ResumeAgeGroup {
    Today,
    ThisWeek,
    Older,
}

fn ends_with_components(path: &Path, parts: &[&str]) -> bool {
    let mut comps = path.components().rev();
    for part in parts.iter().rev() {
        match comps.next() {
            Some(Component::Normal(name)) if name == *part => {}
            _ => return false,
        }
    }
    true
}

pub fn classify_skill_source(
    source: &Path,
    user_dir: Option<&Path>,
    home: Option<&Path>,
) -> SkillModalGroup {
    if user_dir
        .map(|dir| dir.join("skills") == source)
        .unwrap_or(false)
        || home
            .map(|dir| dir.join(".agents").join("skills") == source)
            .unwrap_or(false)
    {
        return SkillModalGroup::User;
    }
    if ends_with_components(source, &[".nanobuild", "skills"])
        || ends_with_components(source, &[".agents", "skills"])
    {
        SkillModalGroup::Project
    } else {
        SkillModalGroup::Config
    }
}

pub fn mcp_modal_group(status: McpServerStatus) -> McpModalGroup {
    match status {
        McpServerStatus::Ready | McpServerStatus::Connecting => McpModalGroup::Ready,
        McpServerStatus::Failed | McpServerStatus::AuthRequired => McpModalGroup::Attention,
        McpServerStatus::Disabled | McpServerStatus::Stopped => McpModalGroup::Disabled,
    }
}

pub fn resume_age_group(modified: SystemTime, now: SystemTime) -> ResumeAgeGroup {
    let secs = now
        .duration_since(modified)
        .unwrap_or(Duration::ZERO)
        .as_secs();
    if secs < 24 * 3600 {
        ResumeAgeGroup::Today
    } else if secs < 7 * 24 * 3600 {
        ResumeAgeGroup::ThisWeek
    } else {
        ResumeAgeGroup::Older
    }
}

fn counted(noun_one: &str, noun_many: &str, n: usize) -> String {
    if n == 1 {
        noun_one.to_string()
    } else {
        noun_many.to_string()
    }
}

pub fn skill_group_header(group: SkillModalGroup, n: usize) -> String {
    match group {
        SkillModalGroup::Project => {
            format!("Project ({n} {})", counted("skill", "skills", n))
        }
        SkillModalGroup::User => format!("User ({n} {})", counted("skill", "skills", n)),
        SkillModalGroup::Config => {
            format!("Config ({n} {})", counted("skill", "skills", n))
        }
        SkillModalGroup::Diagnostics => format!("Diagnostics ({n})"),
    }
}

pub fn mcp_group_header(group: McpModalGroup, n: usize) -> String {
    let noun = counted("server", "servers", n);
    match group {
        McpModalGroup::Ready => format!("Ready ({n} {noun})"),
        McpModalGroup::Attention => format!("Needs attention ({n} {noun})"),
        McpModalGroup::Disabled => format!("Disabled ({n} {noun})"),
    }
}

pub fn resume_group_header(group: ResumeAgeGroup, n: usize) -> String {
    match group {
        ResumeAgeGroup::Today => format!("Today ({n})"),
        ResumeAgeGroup::ThisWeek => format!("This week ({n})"),
        ResumeAgeGroup::Older => format!("Older ({n})"),
    }
}
```

本任务不要改 TUI 绘制。

- [ ] **Step 4: 跑测试确认通过**

Run:

```bash
cargo test -p nanobuild --lib extensions_ui
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/extensions_ui.rs
git commit -m "feat(tui): add modal grouping helpers for skills, mcp, resume"
```

---

### Task 2: 浮窗 chrome

**Files:**
- Create: `crates/nanobuild/src/tui/modal_window.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs`（`mod modal_window;`，放在 `mod markdown;` 附近）

**Interfaces:**
- Consumes: `super::{DIM, FG}`，ratatui `Buffer`/`Rect`/`Clear`/`Block`
- Produces:
  - `pub struct ModalSizing { width_pct: f32, max_width: u16, min_width: u16, v_margin: u16, h_pad: u16, v_pad: u16, footer_lines: u16 }` + `large()` / `medium()`
  - `pub fn compute_modal_dims(area: Rect, sizing: &ModalSizing) -> (u16, u16)`
  - `pub struct ModalWindowConfig<'a> { title: &'a str, shortcuts: &'a [&'a str], sizing: ModalSizing }`
  - `pub struct ModalWindowState { pub popup_area: Option<Rect>, pub close_button_rect: Option<Rect> }`
  - `pub struct ModalContentArea { pub content: Rect, pub footer: Rect, pub inner_width: u16 }`
  - `pub fn render_modal_window(buf: &mut Buffer, area: Rect, state: &mut ModalWindowState, config: &ModalWindowConfig<'_>) -> Option<ModalContentArea>`
  - `pub fn shortcuts_rows_needed(shortcuts: &[&str], width: u16) -> u16`

- [ ] **Step 1: 写失败测试**

创建 `crates/nanobuild/src/tui/modal_window.rs`，先只放测试会编译失败的空壳不够——按 TDD：先在该文件写 `#[cfg(test)]` 引用将要实现的函数。完整文件见 Step 3；本步先把测试模块写上，实现用 `todo!()` 或先不定义使编译失败。

推荐：直接写 Step 3 的完整文件（含 tests），但先把 `render_modal_window` 写成 `todo!()`，跑测试确认 panic/fail。更干净的做法：先提交测试所在文件时函数未定义。本仓库模块测试与实现同文件，所以 **Step 3 一次写完，Step 2 用一个最小测试文件确认模块未注册会失败。**

先只改 `mod.rs` 增加 `mod modal_window;` 并创建只含测试、不含实现的文件会 `cannot find`。按下面 Step 3 写完整实现+测试。

最小失败：创建文件仅 tests 调用 `ModalSizing::large`，不写 impl。

- [ ] **Step 2: 跑测试确认失败**

Run:

```bash
cargo test -p nanobuild --lib modal_window
```

Expected: FAIL 编译，`cannot find struct ModalSizing` 或 `mod modal_window` 尚未加入。

- [ ] **Step 3: 实现 chrome + 测试**

`crates/nanobuild/src/tui/mod.rs` 在 `mod markdown;` 后只加（不要提前 `mod modal_list`，文件还不存在）：

```rust
mod modal_window;
```

`crates/nanobuild/src/tui/modal_window.rs` 全文：

```rust
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::Span;
use ratatui::widgets::{Block, BorderType, Borders, Clear, Widget};
use unicode_width::UnicodeWidthStr;

use super::{DIM, FG};

fn rgb(c: (u8, u8, u8)) -> ratatui::style::Color {
    ratatui::style::Color::Rgb(c.0, c.1, c.2)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ModalSizing {
    pub width_pct: f32,
    pub max_width: u16,
    pub min_width: u16,
    pub v_margin: u16,
    pub h_pad: u16,
    pub v_pad: u16,
    pub footer_lines: u16,
}

impl ModalSizing {
    pub fn large() -> Self {
        Self {
            width_pct: 0.9,
            max_width: 140,
            min_width: 60,
            v_margin: 7,
            h_pad: 2,
            v_pad: 2,
            footer_lines: 2,
        }
    }

    pub fn medium() -> Self {
        Self {
            width_pct: 0.60,
            max_width: 120,
            min_width: 44,
            v_margin: 4,
            h_pad: 2,
            v_pad: 1,
            footer_lines: 2,
        }
    }
}

pub struct ModalWindowConfig<'a> {
    pub title: &'a str,
    pub shortcuts: &'a [&'a str],
    pub sizing: ModalSizing,
}

#[derive(Clone, Debug, Default)]
pub struct ModalWindowState {
    pub popup_area: Option<Rect>,
    pub close_button_rect: Option<Rect>,
}

impl ModalWindowState {
    pub fn new() -> Self {
        Self::default()
    }
}

pub struct ModalContentArea {
    pub content: Rect,
    pub footer: Rect,
    pub inner_width: u16,
}

pub fn compute_modal_dims(area: Rect, sizing: &ModalSizing) -> (u16, u16) {
    let max_width = area.width.saturating_sub(4).min(sizing.max_width);
    let preferred_width = (area.width as f32 * sizing.width_pct) as u16;
    let modal_width = preferred_width
        .min(max_width)
        .max(sizing.min_width)
        .min(area.width);
    let modal_height = area.height.saturating_sub(sizing.v_margin.saturating_mul(2));
    (modal_width, modal_height)
}

pub fn shortcuts_rows_needed(shortcuts: &[&str], width: u16) -> u16 {
    if width == 0 || shortcuts.is_empty() {
        return 0;
    }
    let avail = width as usize;
    let sep = " · ";
    let sep_w = sep.width();
    let mut rows = 1u16;
    let mut cur = 0usize;
    for label in shortcuts {
        let label_w = label.width();
        let needed = if cur == 0 {
            label_w
        } else {
            cur + sep_w + label_w
        };
        if needed > avail && cur > 0 {
            rows = rows.saturating_add(1);
            cur = label_w;
        } else {
            cur = needed;
        }
    }
    rows
}

pub fn render_modal_window(
    buf: &mut Buffer,
    area: Rect,
    state: &mut ModalWindowState,
    config: &ModalWindowConfig<'_>,
) -> Option<ModalContentArea> {
    let (modal_width, modal_height) = compute_modal_dims(area, &config.sizing);
    if modal_width < 20 || modal_height < 6 {
        state.popup_area = None;
        state.close_button_rect = None;
        return None;
    }
    let modal_area = Rect {
        x: area.x + (area.width.saturating_sub(modal_width)) / 2,
        y: area.y + (area.height.saturating_sub(modal_height)) / 2,
        width: modal_width,
        height: modal_height,
    };
    state.popup_area = Some(modal_area);
    Clear.render(modal_area, buf);

    let border_style = Style::default().fg(rgb(DIM));
    let title_style = Style::default().fg(rgb(FG)).add_modifier(Modifier::BOLD);
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style);
    if !config.title.is_empty() {
        let title = ratatui::text::Line::from(vec![
            Span::styled("\u{2500} ", border_style),
            Span::styled(config.title, title_style),
            Span::styled(" \u{2500}", border_style),
        ]);
        block = block.title(title);
    }
    let inner = block.inner(modal_area);
    block.render(modal_area, buf);
    render_close_button(buf, modal_area, state);

    let footer_width = inner.width.saturating_sub(config.sizing.h_pad.saturating_mul(2));
    let footer_lines = config
        .sizing
        .footer_lines
        .max(shortcuts_rows_needed(config.shortcuts, footer_width));
    let content_top = inner.y + config.sizing.v_pad;
    let content_height = inner.height.saturating_sub(
        config
            .sizing
            .v_pad
            .saturating_add(footer_lines),
    );
    let content = Rect {
        x: inner.x + config.sizing.h_pad,
        y: content_top,
        width: inner.width.saturating_sub(config.sizing.h_pad.saturating_mul(2)),
        height: content_height,
    };
    let footer_height = footer_lines.min(inner.height);
    let footer = Rect {
        x: inner.x + config.sizing.h_pad,
        y: inner.y + inner.height.saturating_sub(footer_height),
        width: footer_width,
        height: footer_height,
    };
    render_footer(buf, footer, config.shortcuts);
    Some(ModalContentArea {
        content,
        footer,
        inner_width: inner.width,
    })
}

fn render_close_button(buf: &mut Buffer, modal_area: Rect, state: &mut ModalWindowState) {
    let close_cells = [" ", "[", "X", "]", " "];
    let close_width = close_cells.len() as u16;
    let close_rect = Rect {
        x: modal_area.x + modal_area.width.saturating_sub(close_width + 2),
        y: modal_area.y,
        width: close_width,
        height: 1,
    };
    for (offset, sym) in close_cells.iter().enumerate() {
        let col = close_rect.x + offset as u16;
        if let Some(cell) = buf.cell_mut((col, close_rect.y)) {
            cell.set_symbol(sym);
            cell.set_style(Style::default().fg(rgb(DIM)));
        }
    }
    state.close_button_rect = Some(close_rect);
}

fn render_footer(buf: &mut Buffer, area: Rect, shortcuts: &[&str]) {
    if area.width == 0 || area.height == 0 || shortcuts.is_empty() {
        return;
    }
    let sep = " · ";
    let sep_w = sep.width();
    let avail = area.width as usize;
    let mut lines: Vec<String> = vec![String::new()];
    for label in shortcuts {
        let cur = lines.last().map(|s| s.width()).unwrap_or(0);
        let needed = if cur == 0 {
            label.width()
        } else {
            cur + sep_w + label.width()
        };
        if needed > avail && cur > 0 {
            lines.push(label.to_string());
        } else if cur == 0 {
            *lines.last_mut().unwrap() = label.to_string();
        } else {
            let last = lines.last_mut().unwrap();
            last.push_str(sep);
            last.push_str(label);
        }
    }
    let start_y = area
        .y
        .saturating_add(area.height.saturating_sub(lines.len() as u16));
    for (i, line) in lines.iter().enumerate() {
        let y = start_y.saturating_add(i as u16);
        if y >= area.y + area.height {
            break;
        }
        let width = line.width().min(avail);
        let x0 = area.x + (area.width.saturating_sub(width as u16)) / 2;
        let mut x = x0;
        for ch in line.chars() {
            let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1) as u16;
            if x + w > area.x + area.width {
                break;
            }
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_symbol(&ch.to_string());
                cell.set_style(Style::default().fg(rgb(DIM)));
            }
            x = x.saturating_add(w);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn buf_has(buf: &Buffer, needle: &str) -> bool {
        (0..buf.area().height).any(|y| {
            let mut row = String::new();
            let mut x = 0u16;
            while x < buf.area().width {
                let sym = buf[(x, y)].symbol();
                row.push_str(sym);
                x = x.saturating_add(sym.width().max(1) as u16);
            }
            row.contains(needle)
        })
    }

    #[test]
    fn large_is_wider_than_medium_and_centered() {
        let area = Rect::new(0, 0, 100, 40);
        let (lw, lh) = compute_modal_dims(area, &ModalSizing::large());
        let (mw, mh) = compute_modal_dims(area, &ModalSizing::medium());
        assert_eq!(lw, 90);
        assert_eq!(mw, 60);
        assert_eq!(lh, 26);
        assert_eq!(mh, 32);
        let mut state = ModalWindowState::new();
        let mut term = Terminal::new(TestBackend::new(100, 40)).unwrap();
        term.draw(|f| {
            let cfg = ModalWindowConfig {
                title: "Skills",
                shortcuts: &["↑/↓ nav", "Esc close"],
                sizing: ModalSizing::large(),
            };
            let content = render_modal_window(f.buffer_mut(), f.area(), &mut state, &cfg)
                .expect("draw");
            assert!(content.content.width > 0);
            assert!(buf_has(f.buffer(), "Skills"));
            assert!(buf_has(f.buffer(), "[X]"));
            assert!(buf_has(f.buffer(), "↑/↓ nav"));
            assert!(buf_has(f.buffer(), "Esc close"));
        })
        .unwrap();
        let popup = state.popup_area.expect("popup");
        assert_eq!(popup.x, (100 - 90) / 2);
    }

    #[test]
    fn footer_wraps_on_narrow_width_instead_of_clipping() {
        let mut state = ModalWindowState::new();
        let mut term = Terminal::new(TestBackend::new(50, 24)).unwrap();
        let shortcuts = [
            "↑/↓ nav",
            "Enter run",
            "space toggle",
            "r reload",
            "←/→ fold",
            "Esc close",
        ];
        term.draw(|f| {
            let cfg = ModalWindowConfig {
                title: "Skills",
                shortcuts: &shortcuts,
                sizing: ModalSizing::medium(),
            };
            assert!(render_modal_window(f.buffer_mut(), f.area(), &mut state, &cfg).is_some());
            assert!(
                buf_has(f.buffer(), "Esc close"),
                "wrapped footer must keep the last shortcut"
            );
        })
        .unwrap();
    }

    #[test]
    fn too_small_does_not_draw() {
        let mut state = ModalWindowState::new();
        let mut term = Terminal::new(TestBackend::new(19, 10)).unwrap();
        term.draw(|f| {
            let cfg = ModalWindowConfig {
                title: "Help",
                shortcuts: &[],
                sizing: ModalSizing::large(),
            };
            assert!(render_modal_window(f.buffer_mut(), f.area(), &mut state, &cfg).is_none());
            assert!(!buf_has(f.buffer(), "Help"));
        })
        .unwrap();
        assert!(state.popup_area.is_none());
    }
}
```

断言一律写在 `term.draw(|f| …)` 闭包里，用 `f.buffer()`，不要在闭包外借 `term.backend()`。

- [ ] **Step 4: 跑测试确认通过**

Run:

```bash
cargo test -p nanobuild --lib modal_window
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/modal_window.rs crates/nanobuild/src/tui/mod.rs
git commit -m "feat(tui): add shared modal window chrome"
```

---

### Task 3: 分组列表状态

**Files:**
- Create: `crates/nanobuild/src/tui/modal_list.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs`（`mod modal_list;`）

**Interfaces:**
- Consumes: 无 ratatui、无 extensions_ui
- Produces:
  - `pub struct ModalListState { pub query: String, pub collapsed: BTreeSet<String>, pub selected: usize, pub scroll: usize, pub fresh: bool }`
  - `pub fn ensure_visible(state: &mut ModalListState, n_rows: usize, view_rows: usize)`
  - `pub struct ModalGroup<'a> { pub id: &'a str, pub label: &'a str, pub items: Vec<ModalLeaf<'a>> }`
  - `pub struct ModalLeaf<'a> { pub id: &'a str, pub search_text: &'a str }`
  - `pub enum VisibleRow { Header { group_id: String, collapsed: bool, count: usize }, Leaf { group_id: String, item_id: String } }`
  - `pub fn visible_rows(groups: &[ModalGroup<'_>], state: &ModalListState) -> Vec<VisibleRow>`
  - `pub fn query_hits(query: &str, text: &str) -> bool`
  - `pub fn sync_selection(state: &mut ModalListState, rows: &[VisibleRow])`
  - `pub fn retain_selection(state: &mut ModalListState, old: &[VisibleRow], new: &[VisibleRow])`
  - `pub fn first_leaf_index(rows: &[VisibleRow]) -> usize`
  - `pub fn move_selection(state: &mut ModalListState, rows: &[VisibleRow], delta: i32)`
  - `pub fn push_query_char(state: &mut ModalListState, ch: char)`
  - `pub fn backspace_query(state: &mut ModalListState)`
  - `pub fn clear_query(state: &mut ModalListState)`
  - `pub fn toggle_fold(state: &mut ModalListState, group_id: &str)`
  - `pub fn set_fold(state: &mut ModalListState, group_id: &str, collapsed: bool)`
  - `pub fn selected_row<'a>(rows: &'a [VisibleRow], state: &ModalListState) -> Option<&'a VisibleRow>`

- [ ] **Step 1–3: 写文件（测试 + 实现）**

`mod.rs` 加 `mod modal_list;`。

`modal_list.rs`：

```rust
use std::collections::BTreeSet;

#[derive(Clone, Debug, Default)]
pub struct ModalListState {
    pub query: String,
    pub collapsed: BTreeSet<String>,
    pub selected: usize,
    pub scroll: usize,
    pub fresh: bool,
}

impl ModalListState {
    pub fn new() -> Self {
        Self {
            fresh: true,
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug)]
pub struct ModalLeaf<'a> {
    pub id: &'a str,
    pub search_text: &'a str,
}

#[derive(Clone, Debug)]
pub struct ModalGroup<'a> {
    pub id: &'a str,
    pub label: &'a str,
    pub items: Vec<ModalLeaf<'a>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VisibleRow {
    Header {
        group_id: String,
        collapsed: bool,
        count: usize,
    },
    Leaf {
        group_id: String,
        item_id: String,
    },
}

impl VisibleRow {
    pub fn identity(&self) -> String {
        match self {
            Self::Header { group_id, .. } => format!("h:{group_id}"),
            Self::Leaf { item_id, .. } => format!("i:{item_id}"),
        }
    }

    pub fn is_header(&self) -> bool {
        matches!(self, Self::Header { .. })
    }

    pub fn group_id(&self) -> &str {
        match self {
            Self::Header { group_id, .. } | Self::Leaf { group_id, .. } => group_id,
        }
    }
}

pub fn query_hits(query: &str, text: &str) -> bool {
    query.is_empty() || text.to_lowercase().contains(&query.to_lowercase())
}

pub fn visible_rows(groups: &[ModalGroup<'_>], state: &ModalListState) -> Vec<VisibleRow> {
    let searching = !state.query.is_empty();
    let mut out = Vec::new();
    for group in groups {
        let group_hit = query_hits(&state.query, group.label);
        let leaves: Vec<&ModalLeaf<'_>> = group
            .items
            .iter()
            .filter(|leaf| group_hit || query_hits(&state.query, leaf.search_text))
            .collect();
        if leaves.is_empty() {
            continue;
        }
        let collapsed = !searching && state.collapsed.contains(group.id);
        out.push(VisibleRow::Header {
            group_id: group.id.to_string(),
            collapsed,
            count: leaves.len(),
        });
        if collapsed {
            continue;
        }
        for leaf in leaves {
            out.push(VisibleRow::Leaf {
                group_id: group.id.to_string(),
                item_id: leaf.id.to_string(),
            });
        }
    }
    out
}

pub fn first_leaf_index(rows: &[VisibleRow]) -> usize {
    rows.iter()
        .position(|row| matches!(row, VisibleRow::Leaf { .. }))
        .unwrap_or(0)
}

pub fn sync_selection(state: &mut ModalListState, rows: &[VisibleRow]) {
    if rows.is_empty() {
        state.selected = 0;
        state.fresh = false;
        return;
    }
    if state.fresh {
        state.selected = first_leaf_index(rows);
        state.fresh = false;
        return;
    }
    state.selected = state.selected.min(rows.len() - 1);
}

pub fn retain_selection(state: &mut ModalListState, old: &[VisibleRow], new: &[VisibleRow]) {
    state.fresh = false;
    if new.is_empty() {
        state.selected = 0;
        state.scroll = 0;
        return;
    }
    if let Some(old_row) = old.get(state.selected) {
        let id = old_row.identity();
        if let Some(index) = new.iter().position(|row| row.identity() == id) {
            state.selected = index;
            return;
        }
        let gid = old_row.group_id();
        if let Some(index) = new.iter().position(|row| {
            matches!(row, VisibleRow::Header { group_id, .. } if group_id == gid)
        }) {
            state.selected = index;
            return;
        }
    }
    state.selected = first_leaf_index(new).min(new.len() - 1);
}

pub fn ensure_visible(state: &mut ModalListState, n_rows: usize, view_rows: usize) {
    if view_rows == 0 || n_rows == 0 {
        state.scroll = 0;
        return;
    }
    if state.selected < state.scroll {
        state.scroll = state.selected;
    } else if state.selected >= state.scroll.saturating_add(view_rows) {
        state.scroll = state.selected.saturating_add(1).saturating_sub(view_rows);
    }
    let max_scroll = n_rows.saturating_sub(view_rows);
    state.scroll = state.scroll.min(max_scroll);
}

pub fn move_selection(state: &mut ModalListState, rows: &[VisibleRow], delta: i32) {
    if rows.is_empty() {
        state.selected = 0;
        return;
    }
    let last = rows.len().saturating_sub(1) as i32;
    state.selected = (state.selected as i32).saturating_add(delta).clamp(0, last) as usize;
}

pub fn selected_row<'a>(rows: &'a [VisibleRow], state: &ModalListState) -> Option<&'a VisibleRow> {
    rows.get(state.selected)
}

pub fn push_query_char(state: &mut ModalListState, ch: char) {
    if ch.is_control() {
        return;
    }
    state.query.push(ch);
}

pub fn backspace_query(state: &mut ModalListState) {
    let mut chars: Vec<char> = state.query.chars().collect();
    if chars.pop().is_some() {
        state.query = chars.into_iter().collect();
    }
}

pub fn clear_query(state: &mut ModalListState) {
    state.query.clear();
}

pub fn toggle_fold(state: &mut ModalListState, group_id: &str) {
    if !state.collapsed.remove(group_id) {
        state.collapsed.insert(group_id.to_string());
    }
}

pub fn set_fold(state: &mut ModalListState, group_id: &str, collapsed: bool) {
    if collapsed {
        state.collapsed.insert(group_id.to_string());
    } else {
        state.collapsed.remove(group_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_groups() -> Vec<ModalGroup<'static>> {
        vec![
            ModalGroup {
                id: "project",
                label: "Project",
                items: vec![
                    ModalLeaf {
                        id: "review",
                        search_text: "review the diff",
                    },
                    ModalLeaf {
                        id: "lint",
                        search_text: "lint sources",
                    },
                ],
            },
            ModalGroup {
                id: "user",
                label: "User",
                items: vec![ModalLeaf {
                    id: "presentations",
                    search_text: "presentations slides",
                }],
            },
        ]
    }

    #[test]
    fn fresh_selection_skips_header() {
        let groups = sample_groups();
        let mut state = ModalListState::new();
        let rows = visible_rows(&groups, &state);
        assert!(matches!(
            rows.first(),
            Some(VisibleRow::Header { group_id, .. }) if group_id == "project"
        ));
        sync_selection(&mut state, &rows);
        assert!(matches!(
            selected_row(&rows, &state),
            Some(VisibleRow::Leaf { item_id, .. }) if item_id == "review"
        ));
    }

    #[test]
    fn query_filters_and_group_label_reveals_all() {
        let groups = sample_groups();
        let mut state = ModalListState::new();
        state.fresh = false;
        push_query_char(&mut state, 'p');
        push_query_char(&mut state, 'r');
        let rows = visible_rows(&groups, &state);
        let ids: Vec<_> = rows
            .iter()
            .filter_map(|row| match row {
                VisibleRow::Leaf { item_id, .. } => Some(item_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ids, vec!["review", "presentations"]);

        state.query = "project".into();
        let rows = visible_rows(&groups, &state);
        let ids: Vec<_> = rows
            .iter()
            .filter_map(|row| match row {
                VisibleRow::Leaf { item_id, .. } => Some(item_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ids, vec!["review", "lint"]);
    }

    #[test]
    fn collapse_hides_leaves_until_searching() {
        let groups = sample_groups();
        let mut state = ModalListState::new();
        set_fold(&mut state, "project", true);
        let rows = visible_rows(&groups, &state);
        assert!(matches!(
            &rows[0],
            VisibleRow::Header {
                collapsed: true,
                count: 2,
                ..
            }
        ));
        assert!(!rows.iter().any(|row| matches!(
            row,
            VisibleRow::Leaf { item_id, .. } if item_id == "review"
        )));
        state.query = "review".into();
        let rows = visible_rows(&groups, &state);
        assert!(rows.iter().any(|row| matches!(
            row,
            VisibleRow::Leaf { item_id, .. } if item_id == "review"
        )));
        assert!(matches!(
            &rows[0],
            VisibleRow::Header {
                collapsed: false,
                ..
            }
        ));
        assert!(state.collapsed.contains("project"));
    }

    #[test]
    fn retain_selection_by_identity_and_backspace_unicode() {
        let groups = sample_groups();
        let mut state = ModalListState::new();
        let old = visible_rows(&groups, &state);
        sync_selection(&mut state, &old);
        move_selection(&mut state, &old, 1);
        assert!(matches!(
            selected_row(&old, &state),
            Some(VisibleRow::Leaf { item_id, .. }) if item_id == "lint"
        ));
        let new = visible_rows(&groups, &state);
        retain_selection(&mut state, &old, &new);
        assert!(matches!(
            selected_row(&new, &state),
            Some(VisibleRow::Leaf { item_id, .. }) if item_id == "lint"
        ));
        state.query = "a中b".into();
        backspace_query(&mut state);
        assert_eq!(state.query, "a中");
        backspace_query(&mut state);
        assert_eq!(state.query, "a");
    }

    #[test]
    fn clear_query_after_search_selects_collapsed_group_header() {
        let groups = sample_groups();
        let mut state = ModalListState::new();
        set_fold(&mut state, "project", true);
        state.query = "review".into();
        let old = visible_rows(&groups, &state);
        state.selected = old
            .iter()
            .position(|row| matches!(row, VisibleRow::Leaf { item_id, .. } if item_id == "review"))
            .unwrap();
        state.fresh = false;
        clear_query(&mut state);
        let new = visible_rows(&groups, &state);
        retain_selection(&mut state, &old, &new);
        assert!(matches!(
            selected_row(&new, &state),
            Some(VisibleRow::Header { group_id, collapsed: true, .. }) if group_id == "project"
        ));
    }

    #[test]
    fn ensure_visible_keeps_selected_in_window() {
        let mut state = ModalListState::new();
        state.fresh = false;
        state.selected = 12;
        ensure_visible(&mut state, 20, 5);
        assert_eq!(state.scroll, 8);
        state.selected = 2;
        ensure_visible(&mut state, 20, 5);
        assert_eq!(state.scroll, 2);
    }
}
```

- [ ] **Step 4: 跑测试**

Run:

```bash
cargo test -p nanobuild --lib modal_list
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/modal_list.rs crates/nanobuild/src/tui/mod.rs
git commit -m "feat(tui): add modal list filter and fold state"
```

---

### Task 4: Resume `modified` 字段

**Files:**
- Modify: `crates/nanobuild/src/session_ui.rs`（`SessionPickerEntry`、`resume_picker_entries`）
- Modify: `crates/nanobuild/src/tui/app.rs` 所有 `SessionPickerEntry {` 字面量

**Interfaces:**
- Produces: `SessionPickerEntry { path, title, detail, modified: SystemTime }`

- [ ] **Step 1: 改类型并让测试编译**

`session_ui.rs`：

```rust
use std::time::{Duration, Instant, SystemTime};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionPickerEntry {
    pub path: PathBuf,
    pub title: String,
    pub detail: String,
    pub modified: SystemTime,
}
```

`resume_picker_entries` 的 `Some(SessionPickerEntry {` 增加 `modified,`（已有局部 `modified`）。

`app.rs` 每个字面量加：

```rust
modified: std::time::SystemTime::UNIX_EPOCH,
```

在 `app.rs` 测试模块加 helper，减少重复（可选，但推荐）：

```rust
    fn picker_entry(path: &str, title: &str, detail: &str) -> SessionPickerEntry {
        SessionPickerEntry {
            path: PathBuf::from(path),
            title: title.into(),
            detail: detail.into(),
            modified: std::time::SystemTime::UNIX_EPOCH,
        }
    }
```

本任务不要改分组 UI。`session_ui_tests` 不手写该结构体则不用改。

- [ ] **Step 2: 跑测试确认通过**

Run:

```bash
cargo test -p nanobuild --lib resume_picker
```

Expected: PASS（旧 resume 卡测试仍绿）。再跑：

```bash
cargo test -p nanobuild --lib
```

Expected: PASS。若只有缺字段编译错误，补全字面量。

- [ ] **Step 3: Commit**

```bash
git add crates/nanobuild/src/session_ui.rs crates/nanobuild/src/tui/app.rs
git commit -m "feat(tui): store resume picker mtime for age groups"
```

---

### Task 5: Help 浮窗（第一条端到端路径）

**Files:**
- Modify: `crates/nanobuild/src/tui/slash.rs`（拆组）
- Modify: `crates/nanobuild/src/tui/app.rs`（状态、slash_rows、绘制、键）

**Interfaces:**
- Consumes: T1–T3 的类型；`ModalSizing::large()`；Help 底栏 `["↑/↓ nav", "←/→ fold", "Esc close"]`
- Produces: Help 不再走 `card_layout`；`TuiView` 字段 `modal_list: ModalListState`、`modal_chrome: ModalWindowState`

- [ ] **Step 1: 写失败测试（改现有 help 卡断言）**

在 `slash.rs` 的 `help_overlay_rows` 旁加（先写测试调用）：

```rust
pub fn help_modal_sections(session_id: &str) -> (String, Vec<HelpRow>, Vec<HelpRow>)
```

在 `slash.rs` tests 追加：

```rust
    #[test]
    fn help_modal_sections_split_keyboard_and_commands() {
        let (session, keyboard, commands) = help_modal_sections("sess-1");
        assert_eq!(session, "session sess-1");
        assert!(keyboard.iter().any(|row| row.label == "Esc"));
        assert!(commands.iter().any(|row| row.command_like()), "has /exit");
        assert!(!keyboard.iter().any(|row| row.heading));
        assert!(!commands.iter().any(|row| row.heading));
    }
```

`command_like` 不要真写：改成 `commands.iter().any(|row| row.label == "/exit")`。

把 `app.rs` 的 `help_overlay_scrollbar_when_more_than_eight_rows` **改写**为：

```rust
    #[test]
    fn help_modal_is_centered_and_not_a_bottom_card() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert!(v.set_help_overlay(Some(HelpOverlay {
            session_id: "sess-1".into(),
            selected: 0,
        })));
        let _ = v.draw();
        assert!(v.card_layout.is_none(), "help must not use the 8-row card");
        assert!(buffer_has(&v, "Help"), "{}", v.test_backend());
        assert!(buffer_has(&v, "[X]"), "{}", v.test_backend());
        assert!(buffer_has(&v, "/ to search"), "{}", v.test_backend());
        assert!(buffer_has(&v, "session sess-1"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Keyboard"), "{}", v.test_backend());
        assert!(buffer_has(&v, "↑/↓ nav"), "{}", v.test_backend());
        let popup = v.modal_chrome.popup_area.expect("popup");
        assert!(popup.x > 0, "centered, not full width");
        assert!(popup.y > 0, "not glued to the top");
    }
```

`help_overlay_lists_shortcuts_and_esc_closes` 保留「有 Keyboard / session / Esc 关」，允许现在是浮窗。

`help_overlay_swallows_clicks_outside_the_card`：把 `card_layout.outer` 换成 `v.modal_chrome.popup_area`，断言 click 的 `row < popup.y`（或点不在 popup 内）。

本步测试会红：还没有 `modal_chrome` 字段、Help 仍画底卡。

- [ ] **Step 2: 跑测试确认失败**

Run:

```bash
cargo test -p nanobuild --lib help_modal_is_centered_and_not_a_bottom_card
```

Expected: FAIL，`no field modal_chrome` 或 `card_layout is Some`。

- [ ] **Step 3: 实现**

`slash.rs`：

```rust
pub fn help_modal_sections(session_id: &str) -> (String, Vec<HelpRow>, Vec<HelpRow>) {
    let rows = help_overlay_rows(session_id);
    // 契约：help_overlay_rows 第 0 行是 session 字幕，随后 heading 切段。
    let session = rows
        .first()
        .filter(|row| !row.heading)
        .map(|row| row.label.clone())
        .unwrap_or_default();
    let mut keyboard = Vec::new();
    let mut commands = Vec::new();
    let mut section = 0u8;
    for row in rows.into_iter().skip(1) {
        if row.heading {
            section = if row.label == "Commands" { 2 } else { 1 };
            continue;
        }
        if section == 2 {
            commands.push(row);
        } else {
            keyboard.push(row);
        }
    }
    (session, keyboard, commands)
}
```

`TuiView` 加字段（`new()` / `headless` 初始化）：

```rust
    modal_list: crate::tui::modal_list::ModalListState,
    modal_chrome: crate::tui::modal_window::ModalWindowState,
```

`new()`：`modal_list: ModalListState::new()`，`modal_chrome: ModalWindowState::new()`。

抽 `fn dismiss_peer_modals(&mut self, keep: ModalKind)`：清掉另外三张浮窗以及 copy/status/model/rename/queue/slash/`@`。`set_help_overlay(Some)` 必须调用它（含 `session_picker = None`）。T6–T8 的 setter 同样调用，禁止再漏 picker↔mcps。

`set_help_overlay`：打开时：

```rust
        let opening = overlay.is_some() && self.help.is_none();
        if opening {
            self.modal_list = ModalListState::new();
            self.modal_chrome = ModalWindowState::new();
        }
        if overlay.is_none() {
            self.modal_list = ModalListState::new();
            self.modal_chrome = ModalWindowState::new();
        }
```

`allocate_screen` 的 `slash_rows`：**不要**再 `.max(help_rows)`（T5 只改 help；mcps/skills/picker 留到各自任务）。T5 只去掉 `help_rows`。

绘制：`else if let Some(state) = self.help.as_ref()` 整段 **删除**（不再填 `card_*`）。在 `self.terminal.draw(move |f| { ... })` 闭包末尾、画完 footer 之后，若 `self.help.is_some() && self.permission.is_none()`，调用 chrome + 列表。闭包要捕获 `help` 克隆、`modal_list` 需要 `&mut self.modal_chrome`——chrome state 必须在闭包里更新 `popup_area`。做法：闭包外 `let mut chrome = std::mem::take(&mut self.modal_chrome);`，闭包用 `chrome`，draw 后再 `self.modal_chrome = chrome;`。列表绘制写一个 `fn render_help_modal(...)` 放在 `app.rs` 底部或 `modal_list.rs` 的 render 函数。

搜索栏（content 第一行之后是字幕？Spec：字幕在搜索栏之上）：

```
y+0: session {id}   DIM
y+1: ` / to search` 或 ` search: {query}`  DIM
y+2+: 组头 / 叶子
```

组头：`Keyboard (n)` / `Commands (n)`，`n` 用 `VisibleRow::Header.count`。叶子用现有 `slash_row(label, detail, selected, width, true)`。选中行前缀 `›`（与卡相同，`slash_row` 已处理 selected）。

空查询占位必须含前导空格：`" / to search"`。

`handle_help_key` 重写：

- `↑` `↓`：`move_selection` + `ensure_visible(rows.len(), list_view_rows)`（`list_view_rows` = content 高度减去字幕与搜索栏）
- PageUp/PageDown：步长为 `list_view_rows.max(1)`，**不要**用 `overlay_page_step()` / `MAX_BODY_ROWS`
- 列表超过可视高度时在 content 右侧画滚动条（复用 `scrollbar_thumb` / `paint_overlay_scrollbar`，view 参数用 `list_view_rows`）
- 组头 `←`/`h`：`set_fold(id, true)`；`→`/`l`：`set_fold(id, false)`；组头 Enter：`toggle_fold`
- 叶子 `h`/`l`：`push_query_char`
- Enter / Space：吞掉
- Backspace：`backspace_query`
- Esc：query 非空则 `clear_query`，否则 `self.help = None`
- 其它无修饰 Char：`push_query_char`
- Paste：写入 query（去控制字符）
- 查询变化后 `retain_selection`

组头才 fold。toggle/set_fold 之后重新 `visible_rows` 并 `retain_selection`（T3 已规定叶子消失则选同组 Header）。叶子 `h`/`l` 只进 query。

`handle_wheel` 的 help 分支改成对 `modal_list` `move_selection`。

画搜索栏：

```rust
fn render_search_bar(buf: &mut Buffer, area: Rect, query: &str) {
    let text = if query.is_empty() {
        " / to search".to_string()
    } else {
        format!(" search: {query}")
    };
    // write DIM into area.y, clip to width
}
```

可放 `modal_list.rs`（需要 ratatui）。为避免 T3 再改，本任务把 `render_search_bar` 放 `modal_window.rs` 或 `app.rs` 私有函数。

- [ ] **Step 4: 跑测试**

Run:

```bash
cargo test -p nanobuild --lib help_modal
```

```bash
cargo test -p nanobuild --lib help_overlay
```

```bash
cargo test -p nanobuild --lib help_modal_sections
```

Expected: PASS。`help_overlay_unfocuses_input_box` 仍绿（输入框非 INPUT_FOCUS）。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/slash.rs crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/modal_window.rs crates/nanobuild/src/tui/modal_list.rs
git commit -m "feat(tui): render /help as a centered modal window"
```

---

### Task 6: Skills 浮窗

**Files:**
- Modify: `crates/nanobuild/src/session_ui.rs`（`SkillsOverlayItem`、`build_skills_overlay`、`open_skills_overlay`、loop 传入 wiring 根）
- Modify: `crates/nanobuild/src/tui/app.rs`（绘制、键、测试夹具）

**Interfaces:**
- Consumes: `classify_skill_source`、`skill_group_header`
- `SkillsOverlayItem::Skill { skill: SkillInfo, group: SkillModalGroup }`
- `build_skills_overlay(skills, diagnostics, selected_key, user_dir: Option<&Path>, home: Option<&Path>)`
- 底栏：`["↑/↓ nav", "Enter run", "space toggle", "r reload", "←/→ fold", "Esc close"]`
- `ModalSizing::large()`
- `InputEvent::SkillsToggle` / `SkillsReload` / `Line("/skills {name}")` 不变
- **不要**给 `TuiView` 加 `skill_user_dir`，不要在绘制里调 `classify_skill_source`

- [ ] **Step 1: 改测试并补分组/搜索用例**

`slash_rows` 去掉 `skills_rows`。删除 skills 走 `card_layout` 的绘制分支。

把 `skills_overlay_enter_invokes_and_space_toggles` 保持事件断言（打开后 Space 仍 toggle `review`，Enter 仍 `/skills review`）。实现必须 `fresh` 选中叶子 `review`，即使前面有 `Project` 组头。

追加测试：

```rust
    fn overlay_item(skill: SkillInfo, group: SkillModalGroup) -> SkillsOverlayItem {
        SkillsOverlayItem::Skill { skill, group }
    }

    #[test]
    fn skills_modal_groups_search_and_space_not_in_query() {
        let mut v = TuiView::headless_for_test(80, 24);
        let mut user = overlay_skill(true, true);
        user.name = "presentations".into();
        user.source = "/Users/me/.agents/skills".into();
        user.description = "slides".into();
        assert!(v.set_skills_overlay(Some(SkillsOverlay {
            items: vec![
                overlay_item(overlay_skill(true, true), SkillModalGroup::Project),
                overlay_item(user, SkillModalGroup::User),
            ],
            selected: 0,
        })));
        let _ = v.draw();
        assert!(v.card_layout.is_none());
        assert!(buffer_has(&v, "Project"), "{}", v.test_backend());
        assert!(buffer_has(&v, "User"), "{}", v.test_backend());
        assert!(buffer_has(&v, "/ to search"), "{}", v.test_backend());
        assert!(v.handle_crossterm(key('z')).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "search: z"), "{}", v.test_backend());
        assert!(buffer_has(&v, "No matches"), "{}", v.test_backend());
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(v.skills_overlay_is_open());
        assert!(v.handle_crossterm(key(' ')).is_some());
        assert!(v.skills.as_ref().is_some());
        assert!(v.modal_list.query.is_empty());
    }
```

所有现有 `SkillsOverlayItem::Skill(x)` 改成 `Skill { skill: x, group: SkillModalGroup::Project }`（诊断保持 `Diagnostic`）。

在 `session_ui.rs` 的 tests（`sample_skill` 旁）追加：

```rust
    #[test]
    fn build_skills_overlay_tags_user_dir_as_user_group() {
        let mut skill = sample_skill();
        skill.source = "/Users/me/.nanobuild/skills".into();
        let overlay = build_skills_overlay(
            &[skill],
            &[],
            None,
            Some(Path::new("/Users/me/.nanobuild")),
            Some(Path::new("/Users/me")),
        );
        match &overlay.items[0] {
            SkillsOverlayItem::Skill { group, .. } => {
                assert_eq!(*group, SkillModalGroup::User)
            }
            _ => panic!("expected skill"),
        }
    }
```

诊断行进 `Diagnostics` 组。空 overlay：content 画 `No skills found` 与现有第二行放置说明（`format_skills_status` 前两行），搜索栏仍在。

- [ ] **Step 2: 跑测试确认失败**

Run:

```bash
cargo test -p nanobuild --lib skills_modal_groups_search_and_space_not_in_query
```

Expected: FAIL。

- [ ] **Step 3: 实现**

`SkillsOverlayItem`：

```rust
pub enum SkillsOverlayItem {
    Skill {
        skill: SkillInfo,
        group: crate::extensions_ui::SkillModalGroup,
    },
    Diagnostic(SkillDiagnostic),
}
```

`build_skills_overlay` 对每条 Skill：`classify_skill_source(Path::new(&skill.source), user_dir, home)`。诊断不分类。

把 `run_session_loop_with_factory` 的 `_wiring: SessionWiring` 改成使用：向下传入 `skill_user_dir` / `skill_home`。`run_session_loop_with_max_turns` 增加这两个 `Option<PathBuf>` 参数（或直接传 `SessionWiring`）。`open_skills_overlay` / `refresh_skills_overlay` / `finish_skills_reload` 签名补上 `user_dir`/`home`，所有调用点改掉（含 `session_ui.rs` 测试里的 `open_skills_overlay(..., Path::new("/repo"), None, ...)`，测试要传 `Some(user_dir)` 才能断言 User 组）。

`set_skills_overlay`：调用 `dismiss_peer_modals`（含 picker）。`None→Some` 重置 `modal_list`；`Some→Some` 保留 query/折叠/scroll，`retain_selection`。**停止** `move_skills_selection` 改 `overlay.selected`。键盘只动 `modal_list`。

构建 groups：按快照上的 `group` 字段，顺序 `Project, User, Config, Diagnostics`。空组不放。叶子 `id` = skill name 或 `d:{path}`。`search_text` = `name + " " + description`；诊断 = kind 文案 + message + 父目录名。组 `label` = `"Project"` 等。组头用 `skill_group_header(group, visible_count)`。

叶子行继续用 `skills_skill_line` / 诊断行函数。导航后 `ensure_visible`。Page 步长 = 列表可视行数。

`handle_skills_overlay_key`：

- Space：仅 `Leaf` 且是 Skill（非诊断）→ `SkillsToggle`；组头 no-op
- `r`/`R`：`SkillsReload`（组头也重扫）
- Enter：组头 `toggle_fold`；Skill 叶子 `Line("/skills {name}")`；诊断 no-op
- 组头 `←`/`h` 折叠、`→`/`l` 展开；叶子 `h`/`l` 进 query
- Esc：清 query 或关窗
- 其它 char 进 query（不含 Space）

`slash_rows` 去掉 `skills_rows`。权限开着不画。

`skills_invoke_selected` / `toggle` 改为看 `selected_row` 的 `item_id`。

- [ ] **Step 4: 跑测试**

Run:

```bash
cargo test -p nanobuild --lib skills_overlay
```

```bash
cargo test -p nanobuild --lib skills_modal
```

Expected: PASS。再跑 session_ui 里 overlay 刷新：

```bash
cargo test -p nanobuild --lib refresh_skills_overlay
```

```bash
cargo test -p nanobuild --lib build_skills_overlay_tags_user_dir_as_user_group
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/app.rs crates/nanobuild/src/session_ui.rs
git commit -m "feat(tui): render /skills as a grouped modal window"
```

---

### Task 7: MCP 浮窗

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs`

**Interfaces:**
- 底栏：`["↑/↓ nav", "Enter tools", "r reconnect", "←/→ fold", "Esc close"]`
- `mcp_modal_group` / `mcp_group_header`
- Space 吞掉，不进 query
- 工具展开仍用 `overlay.expanded: BTreeSet<String>`，与组折叠独立

- [ ] **Step 1: 改测试**

`slash_rows` 去掉 `mcps_rows`。删除 MCP 底卡绘制。

`mcps_overlay_lists_servers_and_reconnects_selected`：断言无 `card_layout`、有 `Ready`、有 `docs`、Enter 仍展开 `echo`、`r` 仍 `McpsReconnect { docs }`。打开后 `fresh` 选中 `docs` 叶子，不是 `Ready` 组头。

`mcps_overlay_swallows_space_and_paste`：Space 仍无事件；**Paste 改为写入 query**（spec：粘贴进查询）。改断言：

```rust
        assert!(v.handle_crossterm(key(' ')).is_none());
        assert!(v.handle_crossterm(Event::Paste("docs".into())).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "search: docs") || v.modal_list.query == "docs");
```

空列表仍显示 overlay spec 空态两行。

追加：Failed 服务器出现在 `Needs attention`。

- [ ] **Step 2: 跑测试确认失败**

Run:

```bash
cargo test -p nanobuild --lib mcps_overlay_lists_servers_and_reconnects_selected
```

Expected: FAIL（仍是底卡或 `r` 打在组头上变成 no-op）。

- [ ] **Step 3: 实现**

组顺序 Ready → Attention → Disabled。叶子 id = server name。`search_text` = name + last_error + tools.join + 组 label。

Enter：组头折叠；叶子切换 `expanded`。工具行画在该服务器下面，缩进，不可选，`move_selection` 只走 Header/Leaf。

`r`：仅叶子发 `McpsReconnect`。组头 no-op。

`set_mcps_overlay`：`dismiss_peer_modals`（含 picker）。刷新保留 `expanded`（今日已有）和 `modal_list` query/折叠/scroll。`None→Some` 才 reset。停止用 `overlay.selected` 导航；`r`/Enter 看 `selected_row`。工具行不可选、不进 `modal_row_hits`。`ensure_visible` + Page 步长同 T5。

- [ ] **Step 4: 跑测试**

Run:

```bash
cargo test -p nanobuild --lib mcps_overlay
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/app.rs
git commit -m "feat(tui): render /mcps as a grouped modal window"
```

---

### Task 8: Resume 浮窗

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs`（`SessionPickerState`、绘制、键）

**Interfaces:**
- `ModalSizing::medium()`
- 底栏：`["↑/↓ nav", "Enter select", "d delete", "←/→ fold", "Esc close"]`；武装删除：`["y confirm", "n cancel"]`，标题 `Delete this session?`
- 分组用 `entry.modified` 与打开时冻结的 `now`（`SessionPickerState` 存 `grouped_at: SystemTime`，`new()` 里 `SystemTime::now()`）
- `j`/`k` 移动；Space 进 query；叶子 `h`/`l` 进 query

- [ ] **Step 1: 改测试**

`slash_rows` 去掉 `picker_rows`。删除 resume 底卡绘制。

`resume_picker_overlays_history_and_emits_selected_path`：改为断言浮窗（`Resume session`、`[X]`、`/ to search`），Enter 仍 resume 第二条。打开后选中第一条**叶子**。`transcript_area` 仍可变可不变，不要依赖底卡。

`resume_picker_selection_stops_at_ends`：`selected` 现在是可见行下标（含组头）。不要断言 `Some(0)` 是第一条会话。改成：Up 停在第一行（组头或叶子）；连续 Down 停在最后一行；最后一行 Enter 仍是第三条会话。

`resume_picker_has_no_gutter_with_seven_rows`：改成「7 条都是 Today/Older 之一，能看到 S0 和组头，`card_layout` 为 None」。UNIX_EPOCH 全是 Older。

过滤测试（打字、Backspace、Esc 先清 query）：query 走 `modal_list`。`j` 仍下移。`d` 再 `y` 仍 `DeleteListedSession`。组头 `d` 不武装。

`resume_picker_click_disarms_pending_delete`：本任务改成键盘 Down 解除武装（`move_selection` 已把 `pending_delete = false`）。点行命中改到 T9，用 `modal_row_hits`，不要再读 `card.row_hits`。

追加：两条 `modified = now`、一条 8 天前 → 有 `Today` 与 `Older`。

追加：过滤后删一条仍保住 query，选中落到仍可见的另一条（`Some → Some` 不 reset）。可在 TuiView 单测里 `set_session_picker` 第二次传入更短列表，断言 `modal_list.query` 仍在。

- [ ] **Step 2: 跑测试确认失败**

Run:

```bash
cargo test -p nanobuild --lib resume_picker_overlays_history
```

Expected: FAIL。

- [ ] **Step 3: 实现**

`SessionPickerState`：

```rust
struct SessionPickerState {
    entries: Vec<SessionPickerEntry>,
    pending_delete: bool,
    grouped_at: SystemTime,
}
```

query/selected 全部用 `TuiView.modal_list`。`set_session_picker`：`dismiss_peer_modals`（**必须**清 mcps/skills/help）。`None → Some` 才 `modal_list = ModalListState::new()`；`Some → Some`（删除刷新）保留 query/折叠/scroll，按 path identity `retain_selection`。`new()` 设 `grouped_at = SystemTime::now()`（仅 opening 时刷新时钟；刷新重列沿用已有 `grouped_at`，避免删一条后跳桶）。

`selected_path`：当前可见行是 Leaf 时用 `item_id`（path 的 `display` 可能不稳）。**叶子 id 用 `path.to_string_lossy()` 或在 entries 里按 path 比。** 推荐 id = `path.to_str()` 的 owned string，查找 `entries.iter().find(|e| e.path.to_string_lossy() == id)`。

Esc：`pending_delete` → 清 query → 关窗。`[X]` 在 T9。Ctrl+C 已有关 picker：保持关窗 + `CtrlC`。

Enter 组头：toggle fold，不 resume。

`handle_session_picker_key` 的 `Char('j'|'k')` 仍移动；Space `push_query_char(' ')`。

标题短：`Resume session`；武装删除时 `Delete this session?`。

- [ ] **Step 4: 跑测试**

Run:

```bash
cargo test -p nanobuild --lib resume_picker
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/app.rs
git commit -m "feat(tui): render /resume as a grouped modal window"
```

---

### Task 9: 鼠标、互斥、权限、README

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs`（鼠标、`/new` 清窗、权限不画）
- Modify: `README.md`、`README.zh-CN.md`

**Interfaces:**
- 点 `[X]`：关当前浮窗，不发事件（Resume 武装也直接关）
- 点可见行：选中该行，解除 Resume 武装，不 Enter
- 点窗外：吞掉，不关，不进 scrollback
- 底栏不可点
- 权限卡开着：不调用 `render_modal_window`
- README：`/skills` `/mcps` `/resume` `/help` 改为居中浮窗（可搜索、按组折叠）

- [ ] **Step 1: 写测试**

把 `help_overlay_swallows_clicks_outside_the_card` 的 popup 矩形断言做实（若 T5 已改则补 `[X]`）：

```rust
    #[test]
    fn modal_close_button_closes_help() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert!(v.set_help_overlay(Some(HelpOverlay {
            session_id: "sess-1".into(),
            selected: 0,
        })));
        let _ = v.draw();
        let close = v.modal_chrome.close_button_rect.expect("close");
        assert!(v
            .handle_crossterm(mouse_down(close.x + 2, close.y))
            .is_none());
        assert!(v.help.is_none());
    }
```

权限优先：

```rust
    #[test]
    fn permission_hides_skills_modal() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert!(v.set_skills_overlay(Some(SkillsOverlay {
            items: vec![SkillsOverlayItem::Skill {
                skill: overlay_skill(true, true),
                group: SkillModalGroup::Project,
            }],
            selected: 0,
        })));
        v.set_permission_ask(Some(("bash", "echo")));
        let _ = v.draw();
        assert!(v.skills_overlay_is_open());
        assert!(v.modal_chrome.popup_area.is_none());
        assert!(buffer_has(&v, "Run"), "{}", v.test_backend());
    }
```

实现：permission 开着不 render modal，draw 后 `self.modal_chrome.popup_area = None`（关闭按钮失效，避免点穿）。

互斥：补测 `set_skills_overlay(Some)` 后 `session_picker.is_none()`；`set_session_picker(Some)` 后 `skills`/`mcps`/`help` 皆无。

Resume 点行：把 T8 挪来的 `resume_picker_click_disarms_pending_delete` 改成 `draw` 后用 `modal_row_hits` 里第二条**叶子**的 `Rect` 点击，断言解除武装且选中该行。MCP 工具行不得出现在 `modal_row_hits`。

Ctrl+C：改 `handle_crossterm` 里 `ctrl_char(&key, 'c')` 那一臂（约 478 行，今日清 picker/help/copy，**不清 mcps/skills**）。改为 `close_modal()`（help/mcps/skills/picker 全 None）再 `Some(InputEvent::CtrlC)`。测试：`set_mcps_overlay(Some(...))` 后 Ctrl+C，`!v.mcps_overlay_is_open()` 且事件是 `CtrlC`。Skills 同样一条。

README 英文 Features 里 skills/mcps 行和交互段 `/help` `/resume` 各加「centered modal」；中文「居中浮窗，可搜索、按组折叠」。

- [ ] **Step 2: 跑测试确认失败**

Run:

```bash
cargo test -p nanobuild --lib modal_close_button_closes_help
```

Expected: FAIL。

- [ ] **Step 3: 实现**

`handle_mouse`：在 permission/delete/rewind 之后、text selection 之前：

```rust
        if self.modal_is_open() {
            // wheel already handled
            if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
                return self.handle_modal_click(mouse.column, mouse.row);
            }
            if matches!(mouse.kind, MouseEventKind::Up(_) | MouseEventKind::Drag(_)) {
                return None;
            }
        }
```

`handle_modal_click`：close rect 包含点 → `close_modal()`；`popup_area` 包含点 → 命中行则 `move` selected；否则吞掉。窗外吞掉。

绘制时记下每条可见行的 `Rect`（content 里 y = search/subtitle 之下的行）。存在 `modal_row_hits: Vec<(usize, Rect)>`（可见行下标）。

`close_modal()`：help/mcps/skills/picker 全 None，reset modal_list/chrome。

Ctrl+C 不走 `dispatch_key`：它在 `handle_crossterm` 的 `ctrl_char('c')` 臂，早于 overlay key。只改那一臂，调用 `close_modal()`。

`/new` 清窗：搜 `set_mcps_overlay(None)` 的 session_ui 路径，确认 help/picker 也关。TuiView `replace` 会话已有 `set_session_picker(None)`。

- [ ] **Step 4: 跑测试**

Run:

```bash
cargo test -p nanobuild --lib modal_close_button_closes_help
```

```bash
cargo test -p nanobuild --lib permission_hides_skills_modal
```

```bash
cargo test -p nanobuild --lib help_overlay_swallows_clicks
```

```bash
cargo test -p nanobuild --lib
```

Expected: 全部 PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/app.rs README.md README.zh-CN.md
git commit -m "feat(tui): close modal on [X] and document floating windows"
```

---

## Spec coverage（自检）

| Spec | 任务 |
| --- | --- |
| large/medium 几何、`<20x6` 不画、`[X]`、圆角、Clear、底栏 | T2、T5–T8 |
| `slash_rows` 不计四张、居中叠整帧 | T5–T8 |
| 搜索栏 ` / to search`、动作键不进查询 | T3、T5–T8 |
| Skills 来源组；`{user_dir}/skills` 是 User（快照写入） | T1、T6 |
| MCP 三态组；工具展开独立 | T1、T7 |
| Resume 24h/7d；mtime 冻结 | T1、T4、T8 |
| Help Keyboard/Commands；session 字幕 | T5 |
| 折叠；清查询后选中落组头 | T3 |
| 列表滚动偏移；Page 步长 = 可视行 | T3、T5–T8 |
| Esc 分层；`[X]`/Ctrl+C 关四张 | T5、T8、T9 |
| 刷新 `Some→Some` 保住选中与 query | T6–T8 |
| 四窗 setter 互斥（含 picker↔mcps） | T5–T8 |
| 点窗外不关；点行只选中 | T9 |
| 权限不画浮窗 | T9 |
| 底栏过窄折行 | T2 |
| 回退表格不改 | 无任务（不碰 `format_*_status` 调用） |
| README | T9 |
| 不改写盘 / InputEvent 变体 | 全局 |

无 TBD。类型名以 T1–T3 Produces 为准：后续任务不得改成 `GroupId` / `PickerList` 等别名。
