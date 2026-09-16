# TUI / session_ui 分层 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: 使用 superpowers:subagent-driven-development（推荐）或 superpowers:executing-plans 按任务执行。步骤用 checkbox 跟踪。

**Goal:** 拆掉 `session_ui` ↔ `tui` 的模块环和 overlay 镜像状态：协议进 `ui/`，循环进 `SessionRuntime`，面板进 `tui/overlays/`。行为不变。

**Architecture:** 三层只在 `crates/nanobuild` 内。`session_ui/` 发 `OverlayCommand`（领域快照）并收现有 `InputEvent`。`TuiView` 是壳，`OverlayHost` 持有 selected/搜索/展开。不抽 crate，不上 Action/Effect。

**Tech Stack:** 现有 ratatui / crossterm / tokio `select!`。crate 名 `nanobuild`。

**Spec:** [2026-09-16-tui-session-ui-layering-design.md](../specs/2026-09-16-tui-session-ui-layering-design.md)

## Global Constraints

- 不改 overlay 视觉、键位、优先级、Esc/Ctrl+C 语义。不改 `-p`。不改 `shell` / `chat`。
- 权限卡、斜杠补全、`@` mention 不是 `OverlayCommand`。rename / model 提交仍是 `Line("/rename …")` / `Line("/model {id}")`。
- `OverlayHost` 用 `Option` 字段，不是互斥 enum。rewind picker Enter 切 confirm 只改 TUI，不发 `OverlayCommand`。
- 只有 `Open + Unhosted` 才 dump。`Refresh` / `Close` 未打开是 no-op。
- `ui/` 不能 `use crate::tui` 或 `crate::session_ui`。`session_ui/mod.rs` 继续再导出 `InputEvent` 等现有 pub 名字。
- 工作目录：仓库根 `/Users/wjs/work/ossp/nanobuild`。验证命令一律一次调用、至多一个 `TESTNAME`：`cargo test -p nanobuild --offline --lib` 或 `cargo test -p nanobuild --offline --lib <one.filter>`。禁止 `cargo test … foo bar`（Cargo 会 `unexpected argument`）。
- 每个任务单独提交。不要 `git add .`。
- 搬家时用 `git mv`。不要重写像素断言。`TuiView::headless_for_test` 保留。
- 过渡期（T1–T8）`SessionView` 可同时留旧 `set_*_overlay`；T9 删除。
- `OverlayCtx` 不含 `modal_list` / `modal_chrome`。`OverlayHost::handle_key(&mut self, ctx)` 内部拆借自己的 chrome 字段。slash/mention 由 `TuiView::dismiss_peer_modals` 关。
- `overlays/*.rs` 只收不读 `TuiView` 私有字段的测试。跨 overlay / 鼠标 / 整屏像素测试留在 `app.rs`。
- `NullView` 留在 `tui`，继续持有 `TranscriptModel`。不要改成空壳。

---

## 文件结构

| 路径 | 职责 |
| --- | --- |
| `crates/nanobuild/src/ui/mod.rs` | 再导出 |
| `crates/nanobuild/src/ui/input_event.rs` | `InputEvent` |
| `crates/nanobuild/src/ui/snapshots.rs` | 快照类型、`SystemKind`、`SkillSlashEntry`、`PromptQueueView`、`UiOperation` |
| `crates/nanobuild/src/ui/overlay.rs` | `OverlayCommand` 等（T3 起） |
| `crates/nanobuild/src/ui/session_view.rs` | `SessionView` trait |
| `crates/nanobuild/src/session_ui/mod.rs` | 入口、`TerminalEvents`、再导出 |
| `crates/nanobuild/src/session_ui/loop.rs` | `select!` |
| `crates/nanobuild/src/session_ui/runtime.rs` | `SessionRuntime` |
| `crates/nanobuild/src/session_ui/commands.rs` | `handle_line` |
| `crates/nanobuild/src/session_ui/input.rs` | `dispatch_input` |
| `crates/nanobuild/src/session_ui/session_ops.rs` | replace / exit / rewind / delete |
| `crates/nanobuild/src/session_ui/overlay_build.rs` | 领域快照建造 |
| `crates/nanobuild/src/tui/overlays/mod.rs` | `OverlayHost`、`OverlayCtx`、`OverlayLayout` |
| `crates/nanobuild/src/tui/overlays/*.rs` | 各面板状态 / 键 / 绘制 / 测试 |
| `crates/nanobuild/src/tui/app.rs` | 壳：终端、布局、路由、`SessionView` |
| `crates/nanobuild/src/tui/test_support.rs` | `#[cfg(test)]` 共享 `key()` / headless |

`transcript.rs` / `render.rs` / `tool_renderers/` / `card.rs` / `modal_window.rs` / `modal_list.rs` 职责不动。

执行顺序：**T1 → T2 → T3 → T4 → T5 → T6 → T7 → T8 → T9**。

---

### Task 1: 抽出 `ui/`，拆掉模块环

**Files:**
- Create: `crates/nanobuild/src/ui/mod.rs`
- Create: `crates/nanobuild/src/ui/input_event.rs`
- Create: `crates/nanobuild/src/ui/snapshots.rs`
- Create: `crates/nanobuild/src/ui/session_view.rs`
- Modify: `crates/nanobuild/src/lib.rs`（`mod ui;`）
- Modify: `crates/nanobuild/src/session_ui.rs`（类型改 `pub use crate::ui::…`，删结构体定义）
- Modify: `crates/nanobuild/src/tui/mod.rs`（`SessionView` 改 `pub use crate::ui::SessionView`；`NullView` **留在本文件**，继续持有 `TranscriptModel`）
- Modify: `crates/nanobuild/src/tui/transcript.rs`（`SystemKind` 改 `pub use crate::ui::SystemKind`）
- Modify: `crates/nanobuild/src/tui/slash.rs`（`SkillSlashEntry` 改 `pub use crate::ui::SkillSlashEntry`）
- Modify: `crates/nanobuild/src/tui/app.rs`、`tui/modal_window.rs`、`tui/turn_status.rs`（`use crate::ui::…` 替代 `use crate::session_ui::…`）
- Modify: `crates/nanobuild/src/session_ui_tests.rs`、`extensions_e2e_tests.rs`（`NullView`/`SessionView` 可继续 `crate::tui::`，因再导出）

**Interfaces:**
- Consumes: 无
- Produces:
  - `crate::ui::InputEvent`（变体与今天 `session_ui::InputEvent` 完全相同）
  - `crate::ui::{SessionPickerEntry, RewindPick, HelpOverlay, McpsOverlay, McpsOverlayRow, SkillsOverlay, SkillsOverlayItem, CopyOverlay, StatusOverlay, ModelOverlay, RenameOverlay, QueuePane, DeleteOverlay, RewindOverlay, PromptQueueView, UiOperation, SystemKind, SkillSlashEntry}`
  - `crate::ui::SessionView`
  - `crate::tui::NullView`（位置不变；`echo_user` / `apply_event` / `system` 仍写 `TranscriptModel`）
  - `session_ui` 与 `tui` 对上述名字的 `pub use` 保持可用
  - 本任务 **不** 加 `OverlayCommand`

- [ ] **Step 1: 写失败单测**

先在 `crates/nanobuild/src/ui/mod.rs` 建空模块并在 `lib.rs` 加 `mod ui;` **之前**，跑下面命令应失败。`tui/mod.rs` 现有 `null_view_*` 测试不要搬。

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p nanobuild --offline --lib ui::`

Expected: FAIL，`ui` 模块不存在。

- [ ] **Step 3: 实现最小搬家**

`lib.rs` 在 `mod tui;` 前加 `mod ui;`。

`ui/mod.rs`：

```rust
mod input_event;
mod session_view;
mod snapshots;

pub use input_event::InputEvent;
pub use session_view::SessionView;
pub use snapshots::*;
```

`input_event.rs`：把 `session_ui.rs` 里 `pub enum InputEvent` **原样**剪过来（`Line` / `ResumeSession` / `DeleteListedSession` / `RewindConfirm` / `RewindCancel` / `DeleteConfirm` / `DeleteCancel` / `McpsReconnect` / `SkillsReload` / `SkillsToggle` / `QueueRemove` / `QueueReorder` / `QueueTake` / `QueueSendNow` / `CtrlC` / `Eof` / `Error`）。

`snapshots.rs`：从 `session_ui.rs` 剪走这些定义（含 impl）：`SessionPickerEntry`、`RewindPick`、`RewindOverlay`（含 `picker` / `confirm`）、`DeleteOverlay`、`HelpOverlay`、`McpsOverlayRow`、`McpsOverlay`、`SkillsOverlayItem`、`SkillsOverlay`、`CopyOverlay`、`StatusOverlay`、`ModelOverlay`、`RenameOverlay`（含 grapheme 编辑方法）、`QueuePane`、`PromptQueueView`、`UiOperation`。再从 `tui/transcript.rs` 剪走 `SystemKind`，从 `tui/slash.rs` 剪走 `SkillSlashEntry`。`RewindOverlay` / `DeleteOverlay` 的 `use` 保持 `BTreeSet` 等只在需要的类型上。

`session_view.rs`：把 `tui/mod.rs` 的 `SessionView` trait **原样**搬过来（旧 `set_*_overlay` 全留着）。`use` 改成 `crate::ui::{…}`、`shell::SessionEvent`、`protocol::ConversationItem`、`tools::PermissionPreview`。

**不要**把 `NullView` 搬进 `ui/`，**不要**把它改成空壳。`tui/mod.rs` 保留 `NullView { transcript: TranscriptModel }` 和现有 `null_view_*` 测试；`impl SessionView for NullView` 的 `use` 改为 `crate::ui::SessionView` 以及 `crate::ui` 快照类型。

`tui/mod.rs`：

```rust
pub use crate::ui::{SessionView, SystemKind};
```

删掉对 `crate::session_ui::{CopyOverlay, …}` 的 `use`（trait 已不在此文件）。`TuiView` 的 `impl SessionView` 仍在 `app.rs`，改为 `use crate::ui::*`。

`transcript.rs`：删 `enum SystemKind`，加 `pub use crate::ui::SystemKind;`。`slash.rs`：删 `struct SkillSlashEntry`，加 `pub use crate::ui::SkillSlashEntry;`。

`session_ui.rs` 顶部：

```rust
pub use crate::ui::{
    CopyOverlay, DeleteOverlay, HelpOverlay, InputEvent, McpsOverlay, McpsOverlayRow, ModelOverlay,
    PromptQueueView, QueuePane, RenameOverlay, RewindOverlay, RewindPick, SessionPickerEntry,
    SkillsOverlay, SkillsOverlayItem, StatusOverlay, UiOperation,
};
```

并删掉这些类型的本地定义。`pub use shell::{QueuedKind, QueuedPromptView};` 保留。

`tui/app.rs`、`tui/modal_window.rs`、`tui/turn_status.rs`：把 `use crate::session_ui::{…}` 里属于快照的类型改成 `use crate::ui::{…}`。`InputEvent` 在 `app.rs` 的 `handle_crossterm` 返回类型跟着走。

禁止 `ui/` 里出现 `use crate::tui` 或 `use crate::session_ui`。

- [ ] **Step 4: 跑测试确认通过**

Run: `cargo test -p nanobuild --offline --lib`

Expected: PASS。必须包含 `null_view_permission_roundtrip_does_not_panic`。若失败，先修导入环，不要改断言，不要把 `NullView.system` 改成空实现。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/ui crates/nanobuild/src/lib.rs \
  crates/nanobuild/src/session_ui.rs crates/nanobuild/src/tui \
  crates/nanobuild/src/session_ui_tests.rs \
  crates/nanobuild/src/extensions_e2e_tests.rs
git commit -m "$(cat <<'EOF'
refactor(tui): extract ui protocol module

Move SessionView, InputEvent, and overlay snapshots out of session_ui
and tui so the two modules no longer import each other's types.
EOF
)"
```

---

### Task 2: `session_ui/` 拆文件 + `SessionRuntime`

**Files:**
- Move: `crates/nanobuild/src/session_ui.rs` → `crates/nanobuild/src/session_ui/mod.rs`（`git mv`）
- Create: `crates/nanobuild/src/session_ui/loop.rs`
- Create: `crates/nanobuild/src/session_ui/runtime.rs`
- Create: `crates/nanobuild/src/session_ui/commands.rs`
- Create: `crates/nanobuild/src/session_ui/input.rs`
- Create: `crates/nanobuild/src/session_ui/session_ops.rs`
- Create: `crates/nanobuild/src/session_ui/overlay_build.rs`
- Modify: `crates/nanobuild/src/lib.rs`（`mod session_ui;` 已存在，不必改成目录以外的东西）

**Interfaces:**
- Consumes: T1 的 `crate::ui::*`
- Produces:

```rust
pub(crate) struct SessionRuntime {
    pub handle: SessionHandle,
    pub permission: Arc<InteractivePermission>,
    pub factory: SessionFactory,
    pub config_path: Option<PathBuf>,
    pub skill_user_dir: Option<PathBuf>,
    pub skill_home: Option<PathBuf>,
    pub queue: PromptQueueView,
    pub active_ask: Option<PermissionAsk>,
    pub cancel_ack: Option<oneshot::Receiver<()>>,
    pub compact_rx: Option<oneshot::Receiver<Result<bool, String>>>,
    pub rewind_rx: Option<oneshot::Receiver<RewindReport>>,
    pub mcp_rx: Option<oneshot::Receiver<Result<(), String>>>,
    pub mcp_cache: Vec<McpServerInfo>,
    pub skills_rx: Option<oneshot::Receiver<Result<(), String>>>,
    pub skill_toggle_rx: Option<oneshot::Receiver<Result<(), String>>>,
    pub skills_cache: Vec<SkillInfo>,
    pub overlays: McpsSkillsUi,
    pub delete_rx: Option<oneshot::Receiver<Result<(), String>>>,
    pub delete_overlay_open: bool,
    pub pending_rewind: Option<u64>,
    pub after_cancel: AfterCancel,
    pub pending_line: Option<String>,
    pub replace_phase: Option<SessionReplacePhase>,
    pub status: StatusSnapshot,
    pub catalog: ModelCatalogLoad,
}
```

本任务 **仍走旧 `set_*_overlay`**。`PendingRewind { target }` 收成 `Option<u64>`（`handle_line` 里 `Line("y")` 用这个值）。`McpsSkillsUi` 先原样搬到 `runtime.rs`。

函数归属（从 `git mv` 后的 `mod.rs` 剪）：

| 文件 | 函数 |
| --- | --- |
| `mod.rs` | `pub use`、`TerminalEvents`、`run_session_ui*` 转发、`#[cfg(test)] mod tests` |
| `loop.rs` | `run_session_loop`、`run_session_loop_with_factory`、`run_session_loop_with_max_turns`、`spawn_crossterm_events` |
| `runtime.rs` | `SessionRuntime`、`McpsSkillsUi`、`StatusSnapshot`、`AfterCancel` |
| `commands.rs` | `handle_line` |
| `input.rs` | `dispatch_input`、`handle_ctrl_c` |
| `session_ops.rs` | `SessionReplace*`、`handle_clear`、`handle_exit`、`start_rewind`、`start_delete`、`request_session_replace`、`install_prepared_session`、`apply_replaced_session_to_view`、`apply_after_cancel`、`session_busy`、`cancellable_busy`、`delete_pending` |
| `overlay_build.rs` | `resume_picker_entries`、`open_session_picker`、`rewind_picks_from_items`、`rewind_preview`、`show_help`、`show_rewind_report`、`handle_copy_command`、`handle_status_command`、`handle_model_command`、`apply_model_id`、`handle_rename_command`、`handle_queue_command`、`build_mcps_overlay`、`build_skills_overlay`、`open_mcps_overlay`、`refresh_mcps_overlay`、`open_skills_overlay`、`refresh_skills_overlay`、`start_mcp_reconnect`、`start_skills_reload`、`toggle_skill_enabled`、`try_invoke_skill`、`status_overlay_from`、`notify_user` |

- [ ] **Step 1: `git mv` 再编译一次**

```bash
mkdir -p crates/nanobuild/src/session_ui
git mv crates/nanobuild/src/session_ui.rs crates/nanobuild/src/session_ui/mod.rs
cargo test -p nanobuild --offline --lib --no-run
```

Expected: 编译通过（Rust 把 `session_ui.rs` 换成 `session_ui/mod.rs` 对 `mod session_ui` 透明）。

- [ ] **Step 2: 按上表剪模块**

`mod.rs` 声明：

```rust
mod commands;
mod input;
mod loop_mod;
mod overlay_build;
mod runtime;
mod session_ops;
```

`loop.rs` 作为模块名是关键字。文件叫 `loop.rs` 时在 `mod.rs` 写 `#[path = "loop.rs"] mod session_loop;`，或文件命名 `event_loop.rs` 模块名 `event_loop`。**用 `event_loop.rs`，模块名 `event_loop`。**

`handle_line` / `dispatch_input` 的二十个参数改成 `runtime: &mut SessionRuntime` 加 `view: &mut dyn SessionView`。例如：

```rust
impl SessionRuntime {
    async fn handle_line(&mut self, line: String, view: &mut dyn SessionView) -> Option<i32> { /* 原 body，字段改 self.xxx */ }
}
```

`run_session_loop_with_max_turns` 里那些 `let mut queue` 等改成 `let mut rt = SessionRuntime { … };`，`select!` 分支改 `rt.handle.xxx` / `rt.queue`。**不要改分支语义。**

`notify_user` 本任务仍吃 `overlays.mcps_open`。

- [ ] **Step 3: 跑测试**

Run: `cargo test -p nanobuild --offline --lib`

Expected: PASS。这是纯搬家，失败就是漏 `pub(crate)` 或漏 `use`。

- [ ] **Step 4: Commit**

```bash
git add crates/nanobuild/src/session_ui crates/nanobuild/src/lib.rs
git commit -m "$(cat <<'EOF'
refactor(session_ui): split modules and SessionRuntime

Keep overlay setters. Collapse the session loop locals into one
struct so later OverlayCommand work does not thread 20 arguments.
EOF
)"
```

---

### Task 3: `OverlayCommand` 协议 + runtime 改调用

**Files:**
- Create: `crates/nanobuild/src/ui/overlay.rs`
- Modify: `crates/nanobuild/src/ui/mod.rs`、`ui/session_view.rs`
- Modify: `crates/nanobuild/src/tui/app.rs`（`impl SessionView` 加 `overlay` / `overlay_open` / `hosts_overlays`，内部转调现有 setter）
- Modify: `crates/nanobuild/src/session_ui/overlay_build.rs`、`commands.rs`、`input.rs`、`runtime.rs`、`session_ops.rs`、`event_loop.rs`
- Modify: `crates/nanobuild/src/session_ui_tests.rs`（`RecordingView` 实现 `overlay`；Delete 开闭仍可观察）
- Modify: `session_ui` 内 `ModelProbe`（`set_model_overlay` 改走 `overlay`，或两者都实现）

**Interfaces:**
- Consumes: T1 快照类型、T2 `SessionRuntime`
- Produces: spec §4 的枚举，**必须带 derive**（不是无 derive 的“原样粘贴”）：

```rust
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverlayCommand { /* Open/Refresh/Close/CloseAll */ }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayKind { /* … */ }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayAck { Hosted, Unhosted }

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverlayOpen { /* … */ }

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverlayRefresh { /* … */ }
```

`OverlayKind` / `OverlayAck` 可 `Copy`。`OverlayCommand` / `Open` / `Refresh` 含 `String`/`Vec`，不要 `Copy`。`SessionView` 增加：

```rust
fn overlay(&mut self, cmd: OverlayCommand) -> OverlayAck {
    let _ = cmd;
    OverlayAck::Unhosted
}
fn overlay_open(&self, kind: OverlayKind) -> bool {
    let _ = kind;
    false
}
fn hosts_overlays(&self) -> bool {
    self.hosts_extension_overlays()
}
```

`NullView` 覆写：`Open(_) => Unhosted`，其它 `Hosted`。`TuiView::hosts_overlays` 返回 `true`。

删除 `McpsSkillsUi`。`delete_overlay_open` 改名为 `pending_delete: bool`。`notify_user(view, view.overlay_open(OverlayKind::Mcps), …)`。

- [ ] **Step 1: 写失败单测**

`NullView` 测试放在 `tui/mod.rs` 现有 `mod tests`（`ui/` 不能 `use crate::tui`）。`TuiView` 测试放 `tui/app.rs`。

```rust
#[test]
fn null_view_open_is_unhosted_refresh_is_hosted() {
    let mut v = NullView::default();
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Help {
            session_id: "s".into()
        })),
        OverlayAck::Unhosted
    );
    v.system("dumped", SystemKind::Info);
    assert_eq!(
        v.overlay(OverlayCommand::Refresh(OverlayRefresh::Resume {
            entries: Vec::new()
        })),
        OverlayAck::Hosted
    );
    assert_eq!(
        v.overlay(OverlayCommand::Close(OverlayKind::Help)),
        OverlayAck::Hosted
    );
    assert!(!v.overlay_open(OverlayKind::Help));
    assert!(!v.hosts_overlays());
}
```

`system("dumped")` 必须继续写进 `TranscriptModel`（现有 `null_view_permission_roundtrip_does_not_panic` 覆盖不 panic；不要断言私有 transcript 字段）。

在 `tui/app.rs` 的 `#[cfg(test)]` 加：

```rust
#[test]
fn tui_view_hosts_help_overlay_command() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert!(v.hosts_overlays());
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Help {
            session_id: "s".into()
        })),
        OverlayAck::Hosted
    );
    assert!(v.overlay_open(OverlayKind::Help));
    assert_eq!(
        v.overlay(OverlayCommand::Close(OverlayKind::Help)),
        OverlayAck::Hosted
    );
    assert!(!v.overlay_open(OverlayKind::Help));
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p nanobuild --offline --lib null_view_open_is_unhosted_refresh_is_hosted`

Expected: FAIL，`overlay` 还是默认 `Unhosted` / 方法不存在。

然后再跑：`cargo test -p nanobuild --offline --lib tui_view_hosts_help_overlay_command`

Expected: 同样 FAIL。

- [ ] **Step 3: 实现协议与转调**

`overlay.rs` 按上面 **带 derive** 的枚举实现，变体与 spec §4 相同。`McpsServerSnapshot` 字段与今天 `McpsOverlayRow` 相同（`name` / `status` / `tool_count` / `last_error` / `tools`）。T3 可 `pub type McpsServerSnapshot = McpsOverlayRow;` 避免双结构；T9 再改名。

`TuiView::overlay` 内部转调现有 setter，**在 TuiView 里**填 `selected: 0`：

```rust
OverlayOpen::Help { session_id } => {
    self.set_help_overlay(Some(HelpOverlay { session_id, selected: 0 }));
    OverlayAck::Hosted
}
OverlayOpen::Resume { entries } => {
    self.set_session_picker(Some(&entries));
    OverlayAck::Hosted
}
OverlayOpen::Mcps { servers } => {
    self.set_mcps_overlay(Some(McpsOverlay {
        servers,
        selected: 0,
        expanded: BTreeSet::new(),
    }));
    OverlayAck::Hosted
}
OverlayOpen::Copy { items } => {
    self.set_copy_overlay(Some(CopyOverlay { selected: 0, items }));
    OverlayAck::Hosted
}
OverlayOpen::Queue => {
    self.set_queue_pane(Some(QueuePane { selected: 0 }));
    OverlayAck::Hosted
}
OverlayOpen::RewindPicker { points } => {
    self.set_rewind_overlay(RewindOverlay::picker(points));
    OverlayAck::Hosted
}
OverlayOpen::RewindConfirm { target, preview } => {
    self.set_rewind_overlay(Some(RewindOverlay::confirm(target, preview)));
    OverlayAck::Hosted
}
OverlayOpen::Delete => {
    self.set_delete_overlay(Some(DeleteOverlay::confirm()));
    OverlayAck::Hosted
}
```

`Refresh(Mcps { servers })`：若 `self.mcps.is_none()` 返回 `Hosted`；否则保留 `selected` 对应的 server name 和 `expanded`，再 `set_mcps_overlay`（与今天 `refresh_mcps_overlay` 相同）。Skills / Resume 同理。

`Close(kind)` / `CloseAll` 调现有 `None` setter。`overlay_open` 读对应 `Option`。`Rewind` 在 picker 或 confirm 下都为 true。

runtime / overlay_build 所有 `view.set_*_overlay` 改 `view.overlay(…)`。Unhosted dump 对照今天的 `if !view.set_*`：

| Open | Unhosted 时 |
| --- | --- |
| Help | `system("session {id}")` + `slash_commands()` 表 |
| Resume | 空列表本就不应 Open；列目录失败 `system(err)` |
| Mcps | `format_mcp_status` 逐行 `system` |
| Skills | `format_skills_status` 逐行 `system` |
| Copy 空 | `system("no assistant reply to copy")` |
| Copy 非空 | `copy_text_best_effort(newest)` |
| Status | 逐行 `system("{label}  {value}")` |
| Model | 现有 `dump_model_catalog` |
| Rename | `system("title: …")` + usage |
| Queue 空 | 不 Open；hosted toast / 否则 `system("queue empty")` |
| Queue 非空 | 逐条 `system("{n}. {preview}")` |
| Rewind / Delete | **不 dump**（今天也没有） |

`/rewind`：`rt.pending_rewind = Some(last_or_target)` 然后 `Open(RewindPicker)` 或 `Open(RewindConfirm)`。`Line("y")` 仍读 `pending_rewind`。TUI 的 `RewindConfirm { target }` 仍清 `pending_rewind` 并用事件 target。

`/delete`：`rt.pending_delete = true`；`Open(Delete)`。Ctrl+C 分支按 spec §5：`pending_rewind` → `Close(Rewind)`；`active_ask` 时 `Close(Delete)` 且清 `pending_delete`；否则 `pending_delete` → `Close(Delete)` 且不取消 turn。

`apply_replaced_session_to_view` 一次 `overlay(CloseAll)`。

删 `McpsSkillsUi` 及 `sync_from_view`。

`RecordingView`：实现 `overlay`，`Open(Delete)` 把 `delete_overlay` 设为 `Some(DeleteOverlay::confirm())`，`Close(Delete)` / `CloseAll` 设为 `None`。`overlay()` 对 Delete 返回 `Unhosted`（与 NullView 一致）；runtime 不 dump。测试里 `overlay.lock().is_some()` 继续有效。`set_delete_overlay` 可暂时转调 `overlay`。

- [ ] **Step 4: 跑测试**

Run: `cargo test -p nanobuild --offline --lib`

Expected: PASS。重点：`ctrl_c_dismisses_delete_overlay`、`delete_confirmation_sends_delete_and_exits_tui`、rewind `Line("y")`、mcp/skills 刷新。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/ui crates/nanobuild/src/tui/app.rs \
  crates/nanobuild/src/session_ui crates/nanobuild/src/session_ui_tests.rs
git commit -m "$(cat <<'EOF'
refactor(ui): drive overlays through OverlayCommand

Session runtime opens panels with domain snapshots. TuiView still
stores selected internally via existing setters.
EOF
)"
```

---

### Task 4: `OverlayHost` + 抽出 help

**Files:**
- Create: `crates/nanobuild/src/tui/overlays/mod.rs`
- Create: `crates/nanobuild/src/tui/overlays/help.rs`
- Create: `crates/nanobuild/src/tui/test_support.rs`（`#[cfg(test)]`，从 `app.rs` tests 剪 `key` / `key_code` / `headless` 辅助）
- Modify: `crates/nanobuild/src/tui/mod.rs`（`mod overlays;`）
- Modify: `crates/nanobuild/src/tui/app.rs`（`help: Option<HelpOverlay>` 改 `overlays: OverlayHost`；`dispatch_key` 先问 host；help 的 handle/render 函数删掉）

**Interfaces:**
- Consumes: T3 `OverlayCommand`
- Produces:

```rust
pub(crate) struct OverlayCtx<'a> {
    pub width: u16,
    pub height: u16,
    pub page_step: i32,
    pub queued: &'a [QueuedPromptView],
    pub cwd: &'a Path,
}
```

`OverlayCtx` **禁止**包含 `modal_list` / `modal_chrome`。调用方是：

```rust
let page_step = self.overlay_page_step();
let ctx = OverlayCtx {
    width: self.width,
    height: self.height,
    page_step,
    queued: &self.queued,
    cwd: &self.cwd,
};
self.overlays.handle_key(key, ctx)
```

`page_step` 必须在可变借用 `overlays` 之前算好。`queued` / `cwd` 与 `overlays` 是 `TuiView` 的不相交字段，NLL 允许。`OverlayHost::handle_key` 内部再拆借 `self.help` 与 `self.modal_list`：

```rust
pub fn handle_key(&mut self, key: KeyEvent, ctx: OverlayCtx<'_>) -> Option<InputEvent> {
    if let Some(state) = self.help.as_mut() {
        return help::handle_key(state, key, ctx, &mut self.modal_list, &mut self.modal_chrome);
    }
    // …
    None
}
```

```rust
pub(crate) struct OverlayLayout {
    pub copy_rows: usize,
    pub status_rows: usize,
    pub model_rows: usize,
    pub rename_rows: usize,
    pub queue_rows: usize,
    pub rewind_rows: usize,
    pub delete_rows: usize,
}

pub(crate) struct OverlayHost {
    pub help: Option<HelpState>,
    pub resume: Option<SessionPickerState>,
    pub mcps: Option<McpsOverlay>,
    pub skills: Option<SkillsOverlay>,
    pub copy: Option<CopyOverlay>,
    pub status: Option<StatusOverlay>,
    pub model: Option<ModelOverlay>,
    pub rename: Option<RenameOverlay>,
    pub queue: Option<QueuePane>,
    pub rewind: Option<RewindOverlay>,
    pub delete: Option<DeleteOverlay>,
    pub modal_list: ModalListState,
    pub modal_chrome: ModalWindowState,
}

impl OverlayHost {
    pub fn open(&mut self, cmd: OverlayOpen) -> OverlayAck;
    pub fn refresh(&mut self, cmd: OverlayRefresh) -> OverlayAck;
    pub fn close(&mut self, kind: OverlayKind);
    pub fn close_all(&mut self);
    pub fn is_open(&self, kind: OverlayKind) -> bool;
    pub fn handle_key(&mut self, key: KeyEvent, ctx: OverlayCtx<'_>) -> Option<InputEvent>;
    pub fn layout(&self, queued_len: usize) -> OverlayLayout;
    pub fn dismiss_peers(&mut self, keep: OverlayKind);
}
```

`SessionPickerState` 本任务从 `app.rs` 挪到 `overlays/mod.rs`（或先留 `pub(crate) use`）。T5–T7 再把各 `Option<旧类型>` 换成专用 `*State`。

`dismiss_peers` **只**清 overlay 字段并重置 `modal_list` / `modal_chrome`。slash / mention 由 `TuiView` 包装（`OverlayHost` 碰不到 `input`）：

```rust
fn dismiss_peer_modals(&mut self, keep: OverlayKind) {
    self.overlays.dismiss_peers(keep);
    self.input.dismiss_slash();
    self.input.dismiss_mention();
    self.sync_mention_list();
}
```

T4 只把 **help** 的状态/键/绘制真正搬进 `help.rs`。其它字段在 `OverlayHost` 里暂时仍是现在的 `McpsOverlay` 等类型，键处理仍可从 `app.rs` 转调，避免一次搬 12 个面板。

`HelpState`：

```rust
pub struct HelpState {
    pub session_id: String,
}
```

选中/搜索在共用 `modal_list`。`Open(Help)` 重置 `modal_list`，然后走 `TuiView::dismiss_peer_modals(OverlayKind::Help)`（不是 `OverlayHost::dismiss_peers` 单独关 slash）。

从 `app.rs` **剪到** `help.rs` 的函数：`handle_help_key`、`move_help_selection`、`push_help_query_chars`、`help_list_view_rows`、`prepare_help_rows`、`help_modal_groups`、`help_row_search_text`、`render_help_modal`。签名：

```rust
pub(crate) fn handle_key(
    state: &mut HelpState,
    key: KeyEvent,
    ctx: OverlayCtx<'_>,
    modal_list: &mut ModalListState,
    modal_chrome: &mut ModalWindowState,
) -> Option<InputEvent>
```

不要 `&mut TuiView`。chrome 由 `OverlayHost::handle_key` 传入，不放进 `OverlayCtx`。

`dispatch_key` 优先级不变；help 分支改 `self.overlays.handle_key`。`draw_at` 里 help 绘制改调用 `overlays::help::render`。

`dismiss_peers` 清的集合锁死：help / mcps / skills / resume 互斥，并清 copy / status / model / rename / queue。**不清** rewind / delete / permission。slash/mention 只在 `TuiView::dismiss_peer_modals` 里关。

- [ ] **Step 1: 把 help 相关测试改成 `overlay(Open(Help {…}))`**

在 `app.rs` tests 里所有 `set_help_overlay(Some(HelpOverlay { session_id, selected: 0 }))` 换成 `overlay(Open(Help { session_id }))`。测试函数**留在 `app.rs`**。

- [ ] **Step 2: 抽出 `OverlayHost` + `help.rs`**

只把不读 `TuiView` 私有字段的纯 `HelpState` + `handle_key` 单测放到 `help.rs`。`help_modal_click_outside_closes_without_selecting_scrollback` 这类读 `v.help` / `v.modal_chrome` / `v.focus` / `v.header_hits` 的测试必须留在 `app.rs`。共享 `key()` 可放到 `tui/test_support.rs`。不要为搬家把 `TuiView` 字段改 `pub`。

- [ ] **Step 3: 跑测试**

Run: `cargo test -p nanobuild --offline --lib`

Expected: PASS。

- [ ] **Step 4: Commit**

```bash
git add crates/nanobuild/src/tui/overlays crates/nanobuild/src/tui/app.rs \
  crates/nanobuild/src/tui/mod.rs crates/nanobuild/src/tui/test_support.rs
git commit -m "$(cat <<'EOF'
refactor(tui): add OverlayHost and extract help overlay

TuiView keeps routing and layout. Help owns its key and paint path.
EOF
)"
```

---

### Task 5: 抽出 resume / mcps / skills

**Files:**
- Create: `crates/nanobuild/src/tui/overlays/resume.rs`
- Create: `crates/nanobuild/src/tui/overlays/mcps.rs`
- Create: `crates/nanobuild/src/tui/overlays/skills.rs`
- Modify: `crates/nanobuild/src/tui/overlays/mod.rs`、`tui/app.rs`

**Interfaces:**
- Consumes: T4 `OverlayHost` / `OverlayCtx`
- Produces:
  - `ResumeState`：现 `SessionPickerState` 字段（`entries` / `pending_delete` / `expanded` / `transcript_cache`）。`Open` 重置搜索；默认选第一项（保持今天 `set_session_picker` 行为，不要改成 last）。
  - `McpsState`：`servers: Vec<McpsOverlayRow>` + `expanded: BTreeSet<String>`。选中在 `modal_list`。`Open` 重置展开和搜索；`Refresh` 保留展开 key（仍存在的）和选中 name。
  - `SkillsState`：`items: Vec<SkillsOverlayItem>`。`Refresh` 按 `s:{name}` / `d:{path}` 保住选中。

从 `app.rs` 剪函数：

- resume：`handle_session_picker_key` 及所有 `resume_*`、`render_resume_modal`、`SessionPickerState`
- mcps：`handle_mcps_overlay_key`、`prepare_mcps_modal`、`render_mcps_modal`、`move_mcps_selection`、`toggle_mcps_expanded`、`mcp_*`、`ensure_mcps_visible`
- skills：`handle_skills_overlay_key`、`prepare_skills_modal`、`render_skills_modal`、`move_skills_selection`、`skills_*`

`handle_crossterm` 里 paste 进 resume/help/mcps/skills 查询的分支改问 `overlays`。Ctrl+C `close_modal` 改 `overlays.close` 这四个 kind。

测试入口 `set_session_picker` / `set_mcps_overlay` / `set_skills_overlay` 改 `overlay(Open/Refresh)`，函数仍留在 `app.rs`。只有纯 `ResumeState`/`McpsState`/`SkillsState` 键处理单测可以进对应 overlay 文件。读 `v.session_picker` / `v.modal_chrome` / `v.focus` 的点击测试留在 `app.rs`。

- [ ] **Step 1: 搬家并改测试入口**
- [ ] **Step 2: 跑测试**

Run: `cargo test -p nanobuild --offline --lib`

Expected: PASS。

- [ ] **Step 3: Commit**

```bash
git add crates/nanobuild/src/tui/overlays crates/nanobuild/src/tui/app.rs
git commit -m "$(cat <<'EOF'
refactor(tui): extract resume, mcps, and skills overlays

Fullscreen modals share OverlayHost modal_list chrome and keep
refresh selection behavior.
EOF
)"
```

---

### Task 6: 抽出 copy / status / model / rename / queue 底卡

**Files:**
- Create: `crates/nanobuild/src/tui/overlays/copy.rs`
- Create: `crates/nanobuild/src/tui/overlays/status.rs`
- Create: `crates/nanobuild/src/tui/overlays/model.rs`
- Create: `crates/nanobuild/src/tui/overlays/rename.rs`
- Create: `crates/nanobuild/src/tui/overlays/queue.rs`
- Modify: `crates/nanobuild/src/tui/overlays/mod.rs`、`tui/app.rs`

**Interfaces:**
- Consumes: T4 `OverlayCtx`（queue 用 `ctx.queued`）
- Produces:
  - `CopyState { items: Vec<String>, selected: usize }`。空 `items`：`open` 里 toast「no assistant reply to copy」、不设 `copy`、仍 `Hosted`。
  - `StatusState { lines: Vec<(String, String)>, selected: usize }`
  - `ModelState { current: String, entries: Vec<ModelCatalogEntry>, selected: usize }`。Enter → `InputEvent::Line(format!("/model {id}"))`，当前模型则只关卡。
  - `RenameState { buffer: String, cursor: usize }`。把 `ui::RenameOverlay` 上的 grapheme 方法 **移到本文件**（`insert_str` / `insert_char` / `backspace` / `delete` / `move_*` / `clamp_cursor`）。Enter → `Line("/rename {title}")`（空标题不发）。
  - `QueueState { selected: usize }`。`j`/`k`/`d`/`e`/Enter 仍发现有 `Queue*` 事件。`layout().queue_rows = queued_len.max(1)`。

从 `app.rs` 剪对应 `handle_*_overlay_key`、`move_*_selection`、`submit_*`、`copy_overlay_preview`、`status_overlay_row`。`draw_at` 的底卡绘制改各 `render`。`OverlayLayout` 行数由 `OverlayHost::layout` 提供，`allocate_screen` 调用处改读它。

`set_copy_overlay` 等改 `overlay(Open(…))`。读 `TuiView` 私有字段的测试留在 `app.rs`。`rename.rs` 可以收 grapheme 编辑的纯函数测试（不需要 `TuiView`）。

- [ ] **Step 1: 搬家**
- [ ] **Step 2: 跑测试**

Run: `cargo test -p nanobuild --offline --lib`

Expected: PASS。

- [ ] **Step 3: Commit**

```bash
git add crates/nanobuild/src/tui/overlays crates/nanobuild/src/tui/app.rs crates/nanobuild/src/ui
git commit -m "$(cat <<'EOF'
refactor(tui): extract copy, status, model, rename, and queue cards

Rename editing lives beside the card. Model and rename still submit
as slash Line events.
EOF
)"
```

若 `RenameOverlay` 方法已从 `ui/snapshots.rs` 删掉，这一提交必须包含 `ui` 的删除，避免双份 impl。

---

### Task 7: 抽出 rewind / delete 确认卡

**Files:**
- Create: `crates/nanobuild/src/tui/overlays/rewind.rs`
- Create: `crates/nanobuild/src/tui/overlays/delete.rs`
- Modify: `crates/nanobuild/src/tui/overlays/mod.rs`、`tui/app.rs`

**Interfaces:**
- Consumes: T3 `RewindConfirm` / `DeleteConfirm` `InputEvent`
- Produces:
  - `RewindState`：内部 enum `Picker { points, selected }` | `Confirm { target, preview, selected }`。`Open(RewindPicker)` 用 `RewindOverlay::picker` 的规则：**默认选最后一项**。Picker 里 Enter **只改本地** 到 `Confirm`，返回 `None`。Confirm 的 y/Enter → `InputEvent::RewindConfirm { target }`；n/Esc → `RewindCancel`。
  - `DeleteState { selected: usize }`。y/Enter（选 Yes）→ `DeleteConfirm`；n/Esc/选 Cancel → `DeleteCancel`。
  - `handle_key` 优先级：permission（仍在 app）→ delete → rewind → 全屏 modal → 底卡。与现在 `dispatch_key` 一致。
  - `Open(Rewind*)` / `Open(Delete)` **不清** 对方，也不清 permission。

从 `app.rs` 剪：`handle_rewind_key`、`handle_delete_key`、`rewind_card_*`、`delete_card_rows` 及 confirm 辅助。`draw_at` 确认卡改各 `render`。

`rewind_confirm_accepts_only_yes_or_no` / `delete_confirm_*` 若只操 `RewindState`/`DeleteState`，可进 overlay 文件；否则留 `app.rs`。`ctrl_c_dismisses_delete_overlay` 留在 `session_ui_tests.rs`。

- [ ] **Step 1: 搬家**
- [ ] **Step 2: 跑测试**

Run: `cargo test -p nanobuild --offline --lib`

Expected: PASS。包括 `rewind_confirm_accepts_only_yes_or_no`、`delete_confirm_*`、`ctrl_c_dismisses_delete_overlay`、session_ui rewind `Line("y")`。

- [ ] **Step 3: Commit**

```bash
git add crates/nanobuild/src/tui/overlays crates/nanobuild/src/tui/app.rs
git commit -m "$(cat <<'EOF'
refactor(tui): extract rewind and delete confirm cards

Picker-to-confirm stays local to the TUI. Runtime still owns
pending_rewind and pending_delete.
EOF
)"
```

---

### Task 8: 抽出 permission 卡

**Files:**
- Create: `crates/nanobuild/src/tui/overlays/permission.rs`
- Modify: `crates/nanobuild/src/tui/app.rs`、`tui/overlays/mod.rs`

**Interfaces:**
- Consumes: 现有 `PermissionCardState`（`card.rs`）、`SessionView::set_permission_ask` / `set_permission_preview`（**不**改成 `OverlayCommand`）
- Produces: `permission.rs` 里的 `handle_key` / 绘制辅助。权限字段 **留在 `TuiView`**（`permission`、`permission_text_selection`、`permission_press`、`last_permission_click`）。

因为权限键会滚 transcript、改 text selection、toast，`handle_key` 允许 `fn handle_key(view: &mut TuiView, key: KeyEvent) -> Option<InputEvent>`。这是唯一允许传入整 `TuiView` 的 overlay。其它 overlay 仍只吃 `OverlayCtx`。

从 `app.rs` 剪：`handle_permission_key`、`permission_context_visible`、`move_permission_selection`、`submit_permission_*`、`handle_permission_hover/click/release`、`scroll_permission`、`clear_permission_state`、`permission_selectable_lines`、`begin_permission_text_selection` 等。`dispatch_key` 第一项改 `permission::handle_key`。Esc 仍 `Line("n")`。

permission 测试读 `v.focus` / transcript / 鼠标命中的全部留在 `app.rs`。`permission.rs` 只收不碰 `TuiView` 的纯辅助函数测试（若有）。

- [ ] **Step 1: 搬家**
- [ ] **Step 2: 跑测试**

Run: `cargo test -p nanobuild --offline --lib`

Expected: PASS。

- [ ] **Step 3: Commit**

```bash
git add crates/nanobuild/src/tui/overlays/permission.rs crates/nanobuild/src/tui/app.rs \
  crates/nanobuild/src/tui/overlays/mod.rs
git commit -m "$(cat <<'EOF'
refactor(tui): extract permission card handlers

Keep permission off OverlayCommand. The card still coexists with
modals and stays highest key priority.
EOF
)"
```

---

### Task 9: 删除旧 setter，验收

**Files:**
- Modify: `crates/nanobuild/src/ui/session_view.rs`（删 `set_*_overlay`、`set_session_picker`、`set_queue_pane`、`mcps_overlay_is_open`、`skills_overlay_is_open`、`hosts_extension_overlays`）
- Modify: `crates/nanobuild/src/tui/app.rs`（删转调用的旧 `fn set_help_overlay` 等；`overlay` 直接改 `OverlayHost`）
- Modify: `crates/nanobuild/src/ui/snapshots.rs`（若 `HelpOverlay`/`QueuePane`/`CopyOverlay` 等只剩 `selected` 包装，删掉只给旧 setter 用的结构体；保留领域快照 `SessionPickerEntry`、`RewindPick`、`McpsOverlayRow`、`SkillsOverlayItem`）
- Modify: 所有还在调用旧 setter 的测试（改 `overlay()`）
- Modify: `session_ui_tests.rs` / `extensions_e2e_tests.rs` 的 `RecordingView` / e2e views

**Interfaces:**
- Consumes: T3–T8
- Produces: `SessionView` 的 overlay API 只剩 `overlay` / `overlay_open` / `hosts_overlays`。`TuiView` 不再有 `handle_help_key`、`handle_mcps_overlay_key`、`render_help_modal` 这类函数。

- [ ] **Step 1: 删旧 API 并修编译**

`rg -n "set_help_overlay|set_mcps_overlay|set_skills_overlay|set_copy_overlay|set_status_overlay|set_model_overlay|set_rename_overlay|set_queue_pane|set_rewind_overlay|set_delete_overlay|set_session_picker|hosts_extension_overlays|mcps_overlay_is_open|skills_overlay_is_open" crates/nanobuild`

每一处改 `overlay` / `overlay_open` / `hosts_overlays`。`session_ui` 里禁止再出现 `HelpOverlay { selected`、`QueuePane { selected`、`CopyOverlay { selected`。

- [ ] **Step 2: 验收 grep**

```bash
rg -n "fn handle_help_key|fn handle_mcps_overlay_key|fn render_help_modal|fn handle_rewind_key" crates/nanobuild/src/tui/app.rs
rg -n "HelpOverlay \{ selected" crates/nanobuild/src/session_ui
rg -n "use crate::session_ui::" crates/nanobuild/src/tui
rg -n "use crate::tui::" crates/nanobuild/src/ui
```

Expected: 前三条无匹配（`tui` 对 `session_ui` 只允许 `TuiView` 被 session_ui 用，反向 `tui → session_ui` 应为 0）。`ui/` 无 `use crate::tui`。

- [ ] **Step 3: 跑全测试**

Run: `cargo test -p nanobuild --offline`

Expected: PASS（含 `--lib` 与 `crates/nanobuild/tests` 的 headless / cli）。

- [ ] **Step 4: Commit**

```bash
git add crates/nanobuild/src
git commit -m "$(cat <<'EOF'
refactor(tui): drop legacy overlay setters from SessionView

Overlays are opened only through OverlayCommand. session_ui no
longer constructs selected indices.
EOF
)"
```

---

## 自检

| Spec | 任务 |
| --- | --- |
| `ui/` 协议、拆环 | T1 |
| `SessionRuntime` + 拆 `session_ui/` | T2 |
| `OverlayCommand`、删 `McpsSkillsUi`、`pending_delete` | T3 |
| OverlayHost、help | T4 |
| resume/mcps/skills | T5 |
| 底卡 | T6 |
| rewind/delete，本地 picker→confirm | T7 |
| permission 不进 OverlayCommand | T8 |
| 删旧 setter、验收 grep | T9 |
| 不抽 crate、不上 Action/Effect、不改 `-p` | Global Constraints |
| `InputEvent` 不扩 rename/model | T6 |
| 纯 overlay 单测可搬；整屏/鼠标测试留 `app.rs` | T4–T8 |
| `NullView` 留 tui + TranscriptModel | T1 |
| `OverlayCtx` 不含 chrome；TuiView 关 slash/mention | T4 |
