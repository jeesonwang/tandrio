# 本轮修改清单（`/changes` 与右栏入口） Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 提供只读的 `Changes this turn` TUI 面板，消费当前绑定父会话的 `TurnDiffSnapshot`，支持右栏摘要点击、`/changes` 命令、窄屏与子会话查看。

**Architecture:** `/changes` 为 TUI 专属命令（不改动 ACP 协议与 `BUILTIN_COMMANDS`，ACP 客户端继续从工具调用通知展示文件修改）。`TuiView` 依据 `PromptStarted` / `BackgroundWakeStarted` 携带的轮次 ID 追踪当前父轮次与快照到达状态，过滤乱序与过期快照；`ChangesState` 作为只读可滚动模态面板展示按路径排序的文件与 `+n −m` 行数，右栏保留既有单行摘要样式并通过 `RailControl::OpenChanges` 返回 `InputEvent::OpenChanges` 打开同一面板。

**Tech Stack:** Rust 2021、Ratatui 0.29、Tokio `watch`、现有 `TurnDiffSnapshot` 与 `OverlayHost` / `ModalWindowConfig` 协议。

**Spec:** [第二批 · 本轮修改清单](../specs/2026-12-10-session-ux-and-reliability-design.md#本轮修改清单)。本计划可独立实施。因第二批三份计划存在共用 TUI 文件，须串行执行，推荐顺序：**计划一 → 计划三 → 计划二**。

## Global Constraints

- 面板标题固定为 `Changes this turn`，只读；回退继续走 `/rewind`，本计划不提供逐行 diff 或直接回退动作。
- ACP 不支持 `/changes`，不向 `shell::slash_commands::BUILTIN_COMMANDS` 添加 `/changes`，不修改 `crates/acp/`。
- 右栏保留一行摘要（不展开文件列表），点击打开 `Changes this turn`；键盘与窄屏通过 `/changes` 打开同一面板，入口列在 `/help`；用户同名 skill `changes` 在 TUI 补全中被内建 `/changes` 屏蔽。
- 每行显示路径、状态（增加／修改／删除／未知），能取得行数时显示 `+n −m`（使用 Unicode 减号 `−` `\u{2212}`），按路径排序并可滚动；`Esc` 关闭面板并回到原输入位置（保留草稿、光标与子会话焦点）。
- 明确区分正在加载、无已记录修改和快照不可用三种状态，并在面板内说明覆盖范围为本轮写入和编辑工具记录的文件。
- 首版消费当前绑定父会话的 `TurnDiffSnapshot`。在子会话界面打开时，标题下显示 `Parent session · <name>`（名称遵循与恢复列表一致的优先级：显式重命名 > 当前日志首个有效用户回合摘要；均不可用时显示父会话 ID）；按快照所属轮次显示 `Current turn` 或 `Last completed turn`；新轮开始后在对应 `turn_id` 快照到达前显示加载状态；切换会话或开始新轮时跟随新快照、丢弃过期更新。
- 禁止从 Git 状态推断本轮贡献：工作区原有脏文件或任意 shell 写入不得混入清单；非 Git 目录同样工作。
- 新增测试名称、夹具正文和断言消息优先使用英文。按 `rust-dev` 串行运行 Cargo，每个任务只暂存所列文件。

## Review Focus

- `PromptStarted { prompt_id, .. }` 或 `BackgroundWakeStarted { turn_id, .. }` 到达早于 `changes_rx` 交付新 `turn_id` 快照时，上一轮的 `Ready` 快照可能仍在视图中：面板必须显示加载态，不得把上一轮文件清单误标为 `Current turn`；反之若新快照先于 `PromptStarted` 到达，一旦 `turn_id` 对上即直接显示 `Current turn` 而不卡在加载态。见 Task 1、Task 2。
- 后台异步推送或会话切换期间出现 `revision` 倒退或 `parent_session_id` 不匹配的乱序快照时，视图与已打开面板都必须忽略该更新。见 Task 1、Task 2。
- 二进制文件、超大文件或 `FileChangeStatus::Unknown` 条目缺失行数（`additions: None` / `deletions: None`）时，行展示不得补造 `+0 −0`，应仅显示路径与状态。见 Task 2。
- 子会话中打开 `/changes` 时，父会话已显式重命名显示手动标题，未重命名但已有用户回合显示首条有效用户回合摘要，空白/图片独占且无标题的会话回退显示父会话 ID；`/rename --reset` 后按新规则同步；按 `Esc` 关闭后不得破坏子会话草稿与焦点。见 Task 1、Task 2。
- 窄屏（右栏隐藏）或非 Git 目录中运行 `/changes` 与真实工具写入时，面板仍能打开、正确截断/滚动长路径，且不把工作区预存脏文件或 `bash` 写入的文件列入清单。见 Task 2。

---

## 文件分工

| 文件 | 职责 |
| --- | --- |
| `crates/tandrio/src/input.rs`、`crates/tandrio/src/tui/slash.rs` | TUI 专属 `/changes` 解析与屏蔽同名 skill、注册补全菜单与 `/help` 入口 |
| `crates/tandrio/src/ui/{overlay.rs,input_event.rs,session_view.rs}` | `OverlayKind::Changes`、`OverlayOpen::Changes`、父会话名称同步与 `InputEvent::OpenChanges` |
| `crates/tandrio/src/session_ui/{commands.rs,event_loop.rs,overlay_build.rs,runtime.rs}` | 路由 `/changes` 与 `InputEvent::OpenChanges`、维护并推送父会话名称 |
| `crates/tandrio/src/tui/overlays/{mod.rs,changes.rs}` | `ChangesState` 只读可滚动面板状态、渲染与按键/滚轮处理 |
| `crates/tandrio/src/tui/rail.rs`、`crates/tandrio/src/tui/app/{app.rs,activity_rail.rs,frame.rs,frame_commit.rs,mouse.rs,input.rs,session_view.rs,subagent_transcript.rs,overlay_commands.rs,completion.rs}` | 右栏 `changes_area` 布局与 `RailControl::OpenChanges` 返回 `InputEvent::OpenChanges`、父轮次 ID 与快照等待判定、面板生命周期联动 |
| `crates/shell/src/session/changes.rs` | 轻量化本轮观察边界验收测试（同文件改两次只列一行、排除脏文件与 shell 写入、非 Git 目录） |

### Task 1 — TUI `/changes` 命令路由、父会话名称与轮次快照状态机

**Files:**
- Modify: `crates/tandrio/src/input.rs`
- Modify: `crates/tandrio/src/tui/slash.rs`
- Modify: `crates/tandrio/src/ui/overlay.rs`
- Modify: `crates/tandrio/src/ui/input_event.rs`
- Modify: `crates/tandrio/src/ui/session_view.rs`
- Modify: `crates/tandrio/src/tui/app.rs`
- Modify: `crates/tandrio/src/tui/app/session_view.rs`
- Modify: `crates/tandrio/src/tui/app/subagent_transcript.rs`
- Modify: `crates/tandrio/src/session_ui/commands.rs`
- Modify: `crates/tandrio/src/session_ui/event_loop.rs`
- Modify: `crates/tandrio/src/session_ui/overlay_build.rs`
- Modify: `crates/tandrio/src/session_ui/runtime.rs`
- Test: `crates/tandrio/src/input.rs`、`crates/tandrio/src/tui/slash.rs`、`crates/tandrio/src/session_ui_tests.rs`

**Interfaces:**
- `crates/tandrio/src/input.rs`:
  - `pub(crate) const TUI_ONLY_SLASH_NAMES: &[&str] = &["changes"];`
  - `pub(crate) enum TuiChangesCommand { Open, InvalidUsage }`
  - `pub(crate) fn parse_tui_changes_command(line: &str) -> Option<TuiChangesCommand>`（精确匹配 `/changes` 无多余参数返回 `Some(Open)`，带多余参数返回 `Some(InvalidUsage)`，其他返回 `None`）。
- `crate::ui::OverlayKind::Changes`、`OverlayOpen::Changes`、`InputEvent::OpenChanges`。
- `crate::ui::SessionView::set_changes_parent_name(&mut self, name: Option<&str>)`（默认空实现以兼容 `NullView` 及测试桩，`TuiView` 持久化 `bound_changes_parent_name: Option<String>`）。
- `crate::tui::ChangesTurnScope::{CurrentTurn, LastCompletedTurn, None}` 与 `TuiView::changes_turn_scope(&self) -> ChangesTurnScope`、`TuiView::changes_loading_for_new_turn(&self) -> bool`：
  - `TuiView` 保存 `active_parent_turn_id: Option<String>`。
  - `changes_loading_for_new_turn(&self)` 返回 `self.active_parent_turn_id.as_deref().is_some_and(|id| self.changes.turn_id.as_deref() != Some(id))`。
  - `changes_turn_scope(&self)` 在 `active_parent_turn_id.is_some()` 时返回 `CurrentTurn`，否则在 `self.changes.turn_id.is_some()` 时返回 `LastCompletedTurn`，否则返回 `None`。

- [ ] **Step 1: 写失败测试**

  在 `crates/tandrio/src/input.rs`、`crates/tandrio/src/tui/slash.rs` 和 `crates/tandrio/src/session_ui_tests.rs` 添加测试：

```rust
// crates/tandrio/src/input.rs — parse_tui_changes_command_handles_valid_and_extra_args
assert!(matches!(parse_tui_changes_command("/changes"), Some(TuiChangesCommand::Open)));
assert!(matches!(parse_tui_changes_command("/changes  "), Some(TuiChangesCommand::Open)));
assert!(matches!(parse_tui_changes_command("/changes extra"), Some(TuiChangesCommand::InvalidUsage)));
assert!(parse_tui_changes_command("/changes2").is_none());
assert!(parse_tui_changes_command("hello").is_none());

// crates/tandrio/src/tui/slash.rs — changes_command_appears_in_slash_help_and_shadows_skill
assert!(slash_commands().iter().any(|e| e.command == "/changes"));
let (_, _, commands) = help_modal_sections("sess-1");
assert!(commands.iter().any(|row| row.label == "/changes"));
// A user skill named `changes` is excluded from `skill_slash_entries`.

// crates/tandrio/src/session_ui_tests.rs — changes_turn_id_tracking_parent_name_and_stale_rejection
// 1. After turn-1 completes with Ready snapshot (turn_id: Some("turn-1"), revision 2),
//    changes_turn_scope() == LastCompletedTurn and changes_loading_for_new_turn() == false.
// 2. PromptStarted { prompt_id: "turn-2" } arriving before turn-2 snapshot sets
//    changes_loading_for_new_turn() == true and changes_turn_scope() == CurrentTurn.
// 3. When snapshot with turn_id: Some("turn-2"), revision 3 arrives -> loading becomes false.
// 4. Reverse order: turn-3 snapshot arrives before BackgroundWakeStarted { turn_id: "turn-3" } ->
//    loading stays false and scope is CurrentTurn.
// 5. Stale snapshot (revision < current or wrong parent_session_id) is dropped.
// 6. Switching session via bind_changes resets active_parent_turn_id, changes to Loading, and parent name.
// 7. Parent name uses explicit rename > first user turn summary > None (fallback to parent session ID),
//    and updates after /rename and /rename --reset.
```

- [ ] **Step 2: 确认失败**

  串行运行：`cargo test -p tandrio --lib input::tests --message-format short` 与 `cargo test -p tandrio --lib slash::tests --message-format short`。确认 `parse_tui_changes_command` 与 `/changes` 尚未定义。

- [ ] **Step 3: 实现 TUI `/changes` 解析、父名称同步与轮次 ID 状态机**

  1. 在 `crates/tandrio/src/input.rs` 实现 `TUI_ONLY_SLASH_NAMES`、`TuiChangesCommand` 和 `parse_tui_changes_command`。不修改 `crates/shell/src/slash_commands.rs` 或 `crates/acp/`。
  2. 在 `crates/tandrio/src/tui/slash.rs`：
     - `COMMANDS` 添加 `/changes`（`help: "Show files changed this turn"`），同步更新 `slash_matches("/").len()` 既有计数断言（25 → 26）。
     - `skill_slash_entries` 同时过滤 `!TUI_ONLY_SLASH_NAMES.contains(&s.name.as_str())`。
  3. 在 `crates/tandrio/src/ui/{overlay.rs,input_event.rs,session_view.rs}` 声明 `OverlayKind::Changes`、`OverlayOpen::Changes`、`InputEvent::OpenChanges` 和 `SessionView::set_changes_parent_name`。
  4. 在 `crates/tandrio/src/tui/app.rs` 和 `app/session_view.rs` 为 `TuiView` 维护 `bound_changes_parent_name: Option<String>` 与 `active_parent_turn_id: Option<String>`：
     - `apply_event`：收到 `SessionEvent::PromptStarted { prompt_id, .. }` 时设为 `Some(prompt_id.clone())`；收到 `SessionEvent::BackgroundWakeStarted { turn_id, .. }` 时设为 `Some(turn_id.clone())`；收到 `SessionEvent::TurnEnded { .. } | SessionEvent::Error { .. }` 时设为 `None`。
     - `set_changes`：保持现有的 `changes_snapshot_applies` 与 `snapshot.revision < self.changes.revision` 过滤；当 `self.overlays.changes.is_some()` 且快照有变化时置 `self.dirty = true`。
     - `bind_changes`：重置 `active_parent_turn_id = None` 与 `bound_changes_parent_name = None`。
  5. 在 `crates/tandrio/src/tui/app/subagent_transcript.rs`：在子会话提交命令处先检查 `parse_tui_changes_command(&submission.command_text)`，命中 `Open` 时清空输入并返回 `Some(InputEvent::OpenChanges)`（命中 `InvalidUsage` 时显示用法 toast，保留子会话焦点）。
  6. 在 `crates/tandrio/src/session_ui/{event_loop.rs,overlay_build.rs,commands.rs,runtime.rs}` 中：
     - 新增 `resolve_parent_session_name(items: &[ConversationItem]) -> Option<String>`：按「最新有效显式重命名 (`SessionMeta` with `manual: true` & non-empty `title`) > 首个有效用户回合摘要（跳过环境上下文与空文本/图片独占，复用 `chat::SESSION_PREVIEW_TITLE_CHARS` 截断规则） > `None`」计算。
     - 在初始绑定、会话切换/fork、`/rename`（含 `--reset`）以及首个用户回合开始后同步调用 `view.set_changes_parent_name(...)`。
     - 在 `commands.rs` 处理普通行输入前先检查 `parse_tui_changes_command`：`Open` 打开 `OverlayOpen::Changes`（对 `OverlayAck::Unhosted` 回退打印只读文本摘要），`InvalidUsage` 报告 `usage: /changes`；同时处理 `InputEvent::OpenChanges` 走同一打开函数。

- [ ] **Step 4: 验证**

  串行运行：
  - `cargo test -p tandrio --lib input::tests --message-format short`
  - `cargo test -p tandrio --lib slash::tests --message-format short`
  - `cargo test -p tandrio --lib changes_turn_id_tracking_parent_name_and_stale_rejection --message-format short`
  全部通过。

- [ ] **Step 5: 提交**

  只暂存 Task 1 所列文件，提交 `feat(changes): wire TUI /changes command, parent name, and turn snapshot state`。

### Task 2 — `Changes this turn` 只读面板、右栏点击入口与本轮观察边界验证

**Files:**
- Create: `crates/tandrio/src/tui/overlays/changes.rs`
- Modify: `crates/tandrio/src/tui/overlays/mod.rs`
- Modify: `crates/tandrio/src/tui/rail.rs`
- Modify: `crates/tandrio/src/tui/app/activity_rail.rs`
- Modify: `crates/tandrio/src/tui/app/frame.rs`
- Modify: `crates/tandrio/src/tui/app/frame_commit.rs`
- Modify: `crates/tandrio/src/tui/app/input.rs`
- Modify: `crates/tandrio/src/tui/app/mouse.rs`
- Modify: `crates/tandrio/src/tui/app/overlay_commands.rs`
- Modify: `crates/tandrio/src/tui/app/completion.rs`
- Test: `crates/shell/src/session/changes.rs`、`crates/tandrio/src/tui/rail.rs`、`crates/tandrio/src/tui/app/tests/rail.rs`、`crates/tandrio/src/tui/app/tests/modals.rs`、`crates/tandrio/src/tui/app/tests/subagents.rs`

**Interfaces:**
- Consumes: Task 1 的 `OverlayKind::Changes`、`OverlayOpen::Changes`、`InputEvent::OpenChanges`、`TuiView::changes_turn_scope()`、`TuiView::changes_loading_for_new_turn()` 与 `TuiView.bound_changes_parent_name`。
- Produces:
  - `crate::tui::rail::RailControl::OpenChanges` 与 `RailFrame.changes_area: Rect`。
  - 更新 `TuiView::activate_rail_control(&mut self, control: RailControl) -> Option<InputEvent>` 与 `TuiView::handle_rail_control_release(&mut self, position: Position) -> Option<InputEvent>`：命中 `RailControl::OpenChanges` 时返回 `Some(InputEvent::OpenChanges)`，其余控件仍返回 `None`。
  - `crate::tui::overlays::changes::ChangesState { pub scroll: usize }`、`pub(crate) fn render(f: &mut Frame<'_>, chrome: &mut ModalWindowState, state: &mut ChangesState, ctx: ChangesRenderContext<'_>)`、`pub(crate) fn handle_key(state: &mut ChangesState, key: KeyEvent, page_step: i32, total_rows: usize) -> ChangesKeyAction`。
  - `ChangesRenderContext<'a>`: `{ snapshot: &'a TurnDiffSnapshot, loading_new_turn: bool, turn_scope: ChangesTurnScope, parent_session_id: &'a str, parent_session_name: Option<&'a str>, in_subagent: bool }`。

- [ ] **Step 1: 写失败测试**

  在 `crates/shell/src/session/changes.rs` 与 `crates/tandrio/src/tui/app/tests/{rail,modals,subagents}.rs` 编写失败测试：

```rust
// crates/shell/src/session/changes.rs — changes_panel_shows_only_observed_turn_files
// Run in both a Git repo (with pre-existing dirty file `dirty.txt`) and a non-Git temp directory:
// - Observe two writes/edits to `src/a.rs` in the same turn -> TurnDiffSnapshot lists ONE row for `src/a.rs`.
// - Write `shell_out.txt` directly on disk (simulating arbitrary bash write outside write_file/edit_file observer)
//   -> `shell_out.txt` and pre-existing `dirty.txt` NEVER appear in TurnDiffSnapshot.

// crates/tandrio/src/tui/app/tests/rail.rs — clicking_rail_changes_summary_opens_changes_panel
// Click & release on the rendered rail changes badge returns Some(InputEvent::OpenChanges);
// dispatching it opens OverlayKind::Changes with title "Changes this turn".
// Press inside rail changes and release outside cancels arm and returns None.

// crates/tandrio/src/tui/app/tests/modals.rs — changes_panel_formats_sorted_rows_states_scroll_and_esc
// 1. Files are sorted lexicographically by path; status labels map Added/Modified/Deleted/Unknown;
//    lines show "+12 −3" (Unicode minus \u{2212}) when Some and omit counts when None or Unknown.
// 2. Scope notice explains coverage is write and edit tool changes in this turn.
// 3. Loading, empty ("No recorded changes this turn"), and unavailable ("Turn changes unavailable" / incomplete)
//    render distinct messages.
// 4. Narrow screen (width 52, rail hidden) opens via OverlayOpen::Changes, scrolls with Down/PageDown/wheel,
//    and Esc closes while restoring composer text and cursor position.
// 5. Out-of-order snapshot update does not overwrite newer revision while panel is open.

// crates/tandrio/src/tui/app/tests/subagents.rs — changes_panel_in_subagent_shows_parent_name_or_id_and_turn_scope
// 1. Inside subagent view, header subtitle shows "Parent session · Release prep" when named,
//    "Parent session · Fix login bug" when falling back to first user prompt summary,
//    and "Parent session · <parent_session_id>" when neither is available.
// 2. Subtitle shows "Current turn" while active, loading while awaiting new turn snapshot,
//    and "Last completed turn" after TurnEnded.
// 3. Esc returns to subagent composer with draft intact.
```

- [ ] **Step 2: 确认失败**

  串行运行：`cargo test -p shell --lib changes_panel_shows_only_observed_turn_files --message-format short` 与 `cargo test -p tandrio --lib clicking_rail_changes_summary_opens_changes_panel --message-format short`。确认编译失败或测试红灯。

- [ ] **Step 3: 实现 `changes.rs` 模态面板与右栏点击返回 `InputEvent::OpenChanges`**

  1. 在 `crates/tandrio/src/tui/rail.rs`：
     - 新增 `RailControl::OpenChanges`。
     - 在 `RailFrame` 增加 `pub changes_area: Rect`，在 `plan_rail` 放置 `RailBlock::Changes` 时记录其相对矩形（不改变高度计算或紧凑降级策略）。
  2. 在 `crates/tandrio/src/tui/app/frame.rs`、`activity_rail.rs` 与 `mouse.rs`：
     - `rail_content_lines` 在绘制 `RailPiece::Changes` 时将 `placed(frame.changes_area, rail_content_rect(rail))` 注册为 `(RailControl::OpenChanges, rect)` 到 `paint.controls`。
     - 修改 `activate_rail_control` 与 `handle_rail_control_release` 返回 `Option<InputEvent>`：命中 `RailControl::OpenChanges` 时返回 `Some(InputEvent::OpenChanges)`；`mouse.rs` 在 `MouseEventKind::Up(MouseButton::Left)` 的 `if self.rail_press` 分支返回该 `Option<InputEvent>`（其余控件仍返回 `None`）。
  3. 创建 `crates/tandrio/src/tui/overlays/changes.rs`：
     - 使用 `ModalWindowConfig` / `render_modal_window` 渲染模态窗口，标题为 `"Changes this turn"`，底部快捷键提示 `"↑/↓ scroll"`、`"Esc close"`。
     - 标题下元数据行：
       - 子会话模式：`Parent session · <name>`（`<name>` 取 `parent_session_name`，为空时取 `parent_session_id`）。
       - 轮次行：依据 `turn_scope` 显示 `Current turn` 或 `Last completed turn`（`ChangesTurnScope::None` 时省略）。
       - 说明行：`Observed write and edit tool changes for this turn.`
     - 主体区：
       - 若 `loading_new_turn || snapshot.availability == ChangesAvailability::Loading`：显示 `Loading turn changes…`。
       - 否则若 `snapshot.availability == ChangesAvailability::Unavailable`：显示 `Turn changes unavailable`（若 `snapshot.turn_id.is_some()` 显示 `Turn changes incomplete`，不伪装为空列表）。
       - 否则若 `snapshot.files.is_empty()`：显示 `No recorded changes this turn`。
       - 否则将 `snapshot.files` 按 `path` 升序拷贝排序，每行渲染状态标记（`Added` / `Modified` / `Deleted` / `Unknown`）、路径（超宽时合理截断）以及当 `additions.zip(deletions)` 为 `Some((a, d))` 且 `status != Unknown` 时的 `+{a} −{d}`（`\u{2212}`）。
       - 支持 `Up` / `Down` / `PageUp` / `PageDown` / 鼠标滚轮滚动并绘制滚动条，`Esc` 与右上角关闭按钮关闭面板并保留原输入区焦点与草稿。
  4. 在 `crates/tandrio/src/tui/overlays/mod.rs`、`app/frame.rs`、`app/input.rs`、`app/mouse.rs`、`app/overlay_commands.rs`、`app/completion.rs`、`app/session_view.rs` 接入 `OverlayHost.changes: Option<ChangesState>`（含 `modal_is_open()`、`dismiss_peers()`、`dismiss_rewind_delete_card_peers()`、`set_permission_ask/preview`、`slash_card_open()` 及 `close_modal()`）。

- [ ] **Step 4: 验证**

  串行运行：
  - `cargo test -p shell --lib changes_panel_shows_only_observed_turn_files --message-format short`
  - `cargo test -p tandrio --lib rail::tests --message-format short`
  - `cargo test -p tandrio --lib clicking_rail_changes_summary_opens_changes_panel --message-format short`
  - `cargo test -p tandrio --lib changes_panel_formats_sorted_rows_states_scroll_and_esc --message-format short`
  - `cargo test -p tandrio --lib changes_panel_in_subagent_shows_parent_name_or_id_and_turn_scope --message-format short`
  - `cargo clippy -p shell -p tandrio --all-targets --message-format short -- -D warnings`
  - `cargo fmt --check`
  确认全部测试与 lint 通过。

- [ ] **Step 5: 提交**

  只暂存 Task 2 所列文件，提交 `feat(tui): add Changes this turn panel and rail click entry`。
