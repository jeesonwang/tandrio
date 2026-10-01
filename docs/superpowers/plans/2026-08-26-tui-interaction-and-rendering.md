# TUI Interaction and Rendering Enhancements Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 在现有 nanobuild 全屏 TUI 上交付完整操作状态生命周期、独立权限/斜杠卡片、可折叠并可复制的 Tool/Thought、正确的 Markdown 混合样式，以及离底提示和长会话导航。

**Architecture:** 保持 shell actor、`session_ui` 编排、`TranscriptModel` 内容状态、`TuiView` 终端状态四层分离。shell 只发布真实 operation 事件；`session_ui` 用显式 future 状态机替换会话；渲染缓存以 `EntryId + source byte offset` 建立语义锚点；卡片和剪贴板通过小型独立模块接入现有 TUI，不移植 Grok Build 的完整 pager。rewind 确认框继续作为独立 overlay，不并入权限卡或斜杠卡。

**Tech Stack:** Rust 2021、Tokio、ratatui 0.29、crossterm 0.28、unicode-width 0.2、unicode-segmentation、现有 `TestBackend` 与 workspace Cargo 测试。

**Spec:** `docs/superpowers/specs/2026-08-26-tui-interaction-and-rendering-design.md`

## Global Constraints

- 所有行为按 TDD 推进：先新增一个边界明确的失败测试，确认失败原因，再写最小实现并让该测试通过。
- 不改变 `-p` headless 输出协议，不增加全屏查看器、图片、表格、语法高亮、链接点击或完整 pager。
- `OperationFinished` 只收口展示状态；现有 oneshot 与 System 文案继续传递业务结果。
- rewind 仍不可取消。rewind 进行中禁止向 actor 发送会延迟生效的 `SessionCommand::Cancel`，覆盖 Ctrl-C、`/exit`、EOF、输入错误、`/clear`、`/resume`。Ctrl-C 只显示约 2 秒 `rewind cannot be stopped`。
- `NothingToCompact` 不得发射 `OperationStarted`/`OperationFinished`，避免自动 compact 误判闪一帧 `Compacting…`。
- Tool/Thought 复制范围止于 TUI 已缓存的 16 KiB 有界预览，不把完整工具结果放进 UI 事件。
- `EntryId` 在一个 `TuiView` 生命周期内不复用；`replace_items`/clear/resume/rewind 可重建条目，但不得把 ID 计数器归零。
- content revision 只因正文或条目变化递增；滚动、选择、折叠、resize、spinner tick 和纯样式重建不递增。
- 所有进入语义锚点的折行（Assistant Markdown、User、Thought、Tool output）必须按 extended grapheme cluster 切片；禁止 Markdown 走 grapheme、Tool 走 `char`。
- 完整垂直布局的唯一负责人是 Task 8。顺序固定为 header → transcript → card → confirmation → cue → toast → status → input → footer。高度不足时按 toast → cue → card body → status 的顺序降级；所有 `Constraint` 长度之和不得超过 terminal area。Task 2/6 只在现有 overlay 布局上叠加 toast/cue，不实现 `20x6` tiny mode。
- 无卡片时 PageUp/PageDown 与滚轮一样始终滚动 transcript（Input 与 Scrollback 焦点均可翻页）。Input 焦点下 Home/End 只移动输入光标；Scrollback 焦点下 Home/`g` 到顶、End/`G` 到底并恢复 follow。
- header 现有 `12K / 256K` token 保留。status 行额外显示 `⇣{fmt_tokens}`，两者并存。
- 终端布局全部使用 saturating arithmetic；`20x6` 的 permission/slash/no-card 三种模式必须不 panic 且保留规定的操作行。
- toast 从 Task 2 起就必须绘制并在 `tick` 到期清除；后续 Task 只复用这条通道，不得把 toast 推迟到复制功能才第一次上屏。
- 每次提交前运行 `git status --short` 和 `git diff --cached --check`，只暂存当前 Task 的文件；不得带入用户无关修改。
- 每个 Rust 提交至少运行当前 Task 的定向测试与 `cargo check --workspace --all-targets`，避免漏暂存导致提交本身无法构建。
- 凡 `tokio::spawn` / `timeout` / 异步 clipboard 的 TUI 测试必须用 `#[tokio::test]`，禁止在普通 `#[test]` 的 `headless_for_test` 里 spawn。

---

## File Structure

| 文件 | 责任 | 动作 |
| --- | --- | --- |
| `Cargo.toml` | workspace 增加 `unicode-segmentation`（版本由 `cargo add` 写入，不手写死） | 修改 |
| `Cargo.lock` | nanobuild crate 的直接 grapheme 依赖锁定（crate 已由 ratatui 间接存在） | 修改 |
| `crates/nanobuild/Cargo.toml` | 引用 workspace grapheme 依赖 | 修改 |
| `crates/nanobuild-shell/src/session/events.rs` | `SessionOperation` 与 operation lifecycle 事件 | 修改 |
| `crates/nanobuild-shell/src/session/{mod,compact,actor,turn}.rs` | 导出 operation 类型；compact 在确认会 compact 之后发事件；rewind 事件在 actor 调用 `run_rewind` 处发射 | 修改 |
| `crates/nanobuild-shell/src/session/rewind_cmd.rs` | **不改。** rewind 事务仍在此文件；lifecycle guard 包在 `actor.rs` 对 `run_rewind` 的调用外 | 不改 |
| `crates/nanobuild-shell/src/lib.rs` | 对 CLI/TUI 重新导出 `SessionOperation` | 修改 |
| `crates/nanobuild-shell/tests/{session_tui_events,turn_loop,rewind}.rs` | operation 顺序、失败、取消、NothingToCompact 无事件 | 修改 |
| `crates/nanobuild/src/session_ui.rs` | `UiOperation`、非阻塞 replacement phase、未安装 handle guard、rewind 期间所有路径不发 Cancel | 修改 |
| `crates/nanobuild/tests/session_ui.rs` | replacement 排序、失败保活、事件循环推进与不可取消 rewind | 修改 |
| `crates/nanobuild/src/tui/mod.rs` | 新模块导出及 `SessionView` 的 operation/toast/submit-block 合同 | 修改 |
| `crates/nanobuild/src/tui/turn_status.rs` | 分层状态 reducer、优先级、operation-or-turn 耗时、stop/token 右侧信息 | 修改 |
| `crates/nanobuild/src/tui/transcript.rs` | `EntryId`、Thought 正文、折叠、revision、Tool output 绝对 offset、copy payload | 修改 |
| `crates/nanobuild/src/tui/markdown.rs` | 带 role/modifier/source range 的浅 Markdown span 解析 | 修改 |
| `crates/nanobuild/src/tui/wrap.rs` | grapheme-safe `wrap_spans`；现有 `wrap_display` 改为对其委托 | 修改 |
| `crates/nanobuild/src/tui/render.rs` | rich spans、折叠块、内容 region/source offset、列表符号与工具前缀 `source_range = None` | 修改 |
| `crates/nanobuild/src/tui/scrollback.rs` | 焦点、选择、累计行缓存、语义 anchor 与块/回合导航；**迁走并替换** `app.rs` 里现有 `CachedEntry`，禁止两套 cache 并存 | 新建 |
| `crates/nanobuild/src/tui/clipboard.rs` | 可注入异步 clipboard、平台命令、1 秒超时 | 新建 |
| `crates/nanobuild/src/tui/card.rs` | card 几何、固定 header/footer、滚动 body、tiny 降级和 hit rect | 新建 |
| `crates/nanobuild/src/tui/input_box.rs` | 斜杠卡选择/补全接口与 submission block 协作 | 修改 |
| `crates/nanobuild/src/tui/app.rs` | 事件路由、卡片、rewind confirmation overlay、焦点/鼠标、toast/cue、动态布局和绘制 | 修改 |

## Interface Dependency Order

```text
SessionOperation events
        │
        ├── TurnStatus reducer ── UiOperation/view contract + toast rendering
        │                              │
        │                              └── SessionReplacePhase future
        │
EntryId + content revision + fold state
        │
        ├── Markdown spans + grapheme wrapping + source ranges
        │                              │
        │                              └── semantic render cache/anchor
        │                                           │
        │                                           └── focus/navigation/mouse
        └── copy payload ── async clipboard worker ── existing toast channel

CardLayout ── permission/slash state ── confirmation overlay ── global event routing
                                                              └── full layout stack (Task 8)
```

---

### Task 1: 发布 shell operation 的真实生命周期

**Files:**
- Modify: `crates/nanobuild-shell/src/session/events.rs`（`SessionEvent` 枚举与 `tool_output_cost` 的 `_` 臂）
- Modify: `crates/nanobuild-shell/src/session/mod.rs`（re-export `SessionOperation`）
- Modify: `crates/nanobuild-shell/src/lib.rs`（对外 re-export）
- Modify: `crates/nanobuild-shell/src/session/compact.rs`（在 `NothingToCompact` 提前返回之后启动 guard）
- Modify: `crates/nanobuild-shell/src/session/actor.rs`（`run_manual_compact` 仍调用 `compact_chat`；Rewind 分支在 `run_rewind` 外包 guard）
- Modify: `crates/nanobuild-shell/src/session/turn.rs`（两处 auto compact 仍调用 `compact_chat`）
- Modify: `crates/nanobuild/src/tui/transcript.rs`（穷尽 match 增加新事件空臂）
- Modify: `crates/nanobuild/src/tui/turn_status.rs`（穷尽 match 增加新事件空臂）
- Test: `crates/nanobuild-shell/tests/session_tui_events.rs`
- Test: `crates/nanobuild-shell/tests/turn_loop.rs`
- Test: `crates/nanobuild-shell/tests/rewind.rs`

不修改 `rewind_cmd.rs`。`headless.rs` 已有 `_ => {}`，忽略新事件即可。

**Interfaces:**

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionOperation {
    Compacting,
    Rewinding,
}

pub enum SessionEvent {
    // existing variants
    OperationStarted { operation: SessionOperation },
    OperationFinished { operation: SessionOperation },
}
```

`compact_chat` 仍是三处调用点共用的业务函数，不要再包一层会在 `NothingToCompact` 前发事件的 wrapper。guard 放在确认会 compact 之后：

```rust
pub(crate) struct SessionOperationGuard {
    events: SessionEventSender,
    operation: SessionOperation,
}

impl SessionOperationGuard {
    pub(crate) fn start(events: SessionEventSender, operation: SessionOperation) -> Self {
        let _ = events.send(SessionEvent::OperationStarted { operation });
        Self { events, operation }
    }
}

impl Drop for SessionOperationGuard {
    fn drop(&mut self) {
        let _ = self.events.send(SessionEvent::OperationFinished {
            operation: self.operation,
        });
    }
}

pub async fn compact_chat(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
) -> Result<CompactOutcome, ChatError> {
    let items = ctx.chat.items().await?;
    let split = match split_for_compact(&items, COMPACT_KEEP_USER_TURNS) {
        Some(split) => split,
        None => return Ok(CompactOutcome::NothingToCompact),
    };
    let guard = SessionOperationGuard::start(ctx.events.clone(), SessionOperation::Compacting);
    let result = compact_after_split(ctx, cancel, split).await;
    drop(guard);
    result
}
```

把现有 `compact_chat` 在 split 成功之后的采样/`replace_items` 抽到 `compact_after_split`（或等价的内联块）。`Drop` 兜住 abort/future drop；正常路径显式 `drop(guard)`，保证 finish 早于 actor 的 compact oneshot。

rewind 只在 actor 真正执行的分支创建 guard：

```rust
Some(SessionCommand::Rewind { target, respond_to }) => {
    if self.running.is_some() || !self.queued.is_empty() {
        let _ = respond_to.send(RewindReport::error(
            "a turn or queued prompt is already pending",
        ));
        continue;
    }
    let guard = SessionOperationGuard::start(
        self.turn_ctx.events.clone(),
        SessionOperation::Rewinding,
    );
    let report = run_rewind(&self.turn_ctx, target).await;
    if report.message == "rewound" {
        self.turn_ctx.emit_usage().await;
    }
    drop(guard);
    let _ = respond_to.send(report);
}
```

无 rewind point 等失败路径也恰好一对 started/finished。busy 拒绝分支不创建 guard。

- [ ] **Step 1: 写 compact 生命周期失败测试。** 在 `session_tui_events.rs` 复用现有 session helper：manual compact 成功断言子序列 `OperationStarted(Compacting)` → 业务事件（如 `Usage`）→ `OperationFinished(Compacting)`；取消也恰好一对；`NothingToCompact`（历史不够 compact）断言全程没有 operation 事件。
- [ ] **Step 2: 运行失败测试。** `cargo test -p nanobuild-shell --test session_tui_events operation_ -- --nocapture`；预期因缺少新 enum/variant 或事件而无法编译/失败。
- [ ] **Step 3: 增加 operation 类型和 re-export。** 修改 `events.rs`、`session/mod.rs`、`lib.rs`，并在 `transcript.rs`/`turn_status.rs` 穷尽 match 上补新事件空臂，使 workspace 在 Task 2 实现 reducer 前保持编译。`tool_output_cost` 继续走 `_ => 0`。
- [ ] **Step 4: 在 compact 确认会工作之后启动 guard。** 保留 `compact_chat` 名字与三处调用点；`NothingToCompact` 在 guard 之前返回。
- [ ] **Step 5: 运行 compact 定向测试。** `cargo test -p nanobuild-shell --test session_tui_events operation_ -- --nocapture` 和 `cargo test -p nanobuild-shell --test turn_loop compact -- --nocapture`；预期成功且原 compact 行为不变。
- [ ] **Step 6: 写 rewind 成功/失败生命周期测试。** 在 `rewind.rs` 覆盖成功事务；在 `session_tui_events.rs` 用无 rewind point 的 session 覆盖错误 report，二者都断言 started/finished 恰好一次。
- [ ] **Step 7: 在 actor 的 Rewind 执行分支使用同一 guard。** 紧邻 `run_rewind`；`emit_usage` 可发生在 drop 之前，因此允许 `Started → Usage → Finished`；oneshot reply 必须在 drop 之后。
- [ ] **Step 8: 运行 shell 回归。** `cargo test -p nanobuild-shell --test session_tui_events --test turn_loop --test rewind` 与 `cargo check --workspace --all-targets`。
- [ ] **Step 9: 提交。** `git add crates/nanobuild-shell/src/session/events.rs crates/nanobuild-shell/src/session/mod.rs crates/nanobuild-shell/src/lib.rs crates/nanobuild-shell/src/session/compact.rs crates/nanobuild-shell/src/session/actor.rs crates/nanobuild-shell/src/session/turn.rs crates/nanobuild-shell/tests/session_tui_events.rs crates/nanobuild-shell/tests/turn_loop.rs crates/nanobuild-shell/tests/rewind.rs crates/nanobuild/src/tui/transcript.rs crates/nanobuild/src/tui/turn_status.rs && git diff --cached --check && git commit -m "feat: expose session operation lifecycle"`

---

### Task 2: 将 operation 纳入分层 TurnStatus reducer，并真正画出 toast

**Files:**
- Modify: `crates/nanobuild/src/session_ui.rs`（在 `PromptQueueView` 附近新增 `UiOperation`，不要改 `InputEvent`）
- Modify: `crates/nanobuild/src/tui/mod.rs`（`SessionView` 新方法；`NullView` no-op）
- Modify: `crates/nanobuild/src/tui/turn_status.rs`（整个 reducer；当前文件没有 `mod tests`，在此新增）
- Modify: `crates/nanobuild/src/tui/app.rs`（`TurnStatus::line` 新签名、toast 字段与绘制、`SessionView` impl）
- Test: `crates/nanobuild/src/tui/turn_status.rs`
- Test: `crates/nanobuild/src/tui/app.rs`

**Consumes:** Task 1 的 `SessionOperation` / `OperationStarted` / `OperationFinished`。

**Produces:**

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiOperation {
    LoadingSession,
    ClearingSession,
}

pub trait SessionView: Send {
    // existing methods
    fn set_ui_operation(&mut self, operation: Option<UiOperation>);
    fn set_session_replace_pending(&mut self, pending: bool);
    fn toast(&mut self, text: &str, duration: Duration);
}

struct OperationState<T> {
    kind: T,
    started_at: Instant,
}

pub(crate) struct TurnStatus {
    turn_started_at: Option<Instant>,
    activity: Option<ActivityState>,
    running_tools: Vec<RunningToolState>,
    shell_operation: Option<OperationState<SessionOperation>>,
    ui_operation: Option<OperationState<UiOperation>>,
    // permission/cancelling/animation fields remain separate
}

impl TurnStatus {
    pub(crate) fn line(
        &self,
        now: Instant,
        width: usize,
        used_tokens: Option<u64>,
    ) -> Option<Line<'static>>;
}
```

状态优先级（高 → 低）：permission → cancelling → UI/shell operation → running tool → activity。高优先级只遮盖，不删除底层字段。现有代码是 cancelling → permission，必须改过来以符合 spec。

右侧 elapsed 按 spec §3.3，**不是**“有 turn 就一律用 turn 时钟”：

1. 当前可见状态是 UI/shell operation → 用该 operation 的 `started_at`
2. 否则若 `turn_started_at` 存在 → 用 turn 总耗时（不要用 tool/activity 自己的时钟）
3. 否则才用 permission/cancelling 自己的起点

因此自动 compact 期间必须显示 compact 自己的秒数，而不是整个 turn。

stop 提示：turn 与 compact 显示 `Ctrl+C stop`；rewind、load、clear、permission、cancelling 不显示。

token：status 用 `⇣{fmt_tokens(used)}`；header 的 `12K / 256K` 保持不动。

toast 合同（本 Task 必须上屏，不能只存字段）：

```rust
struct Toast {
    text: String,
    until: Instant,
}

// TuiView
toast: Option<Toast>,
replace_pending: bool,
```

- `toast(text, duration)` 以 `Instant::now() + duration` 写入
- `tick` 到期清除并 `dirty`
- 绘制时 toast 占用 status 上方独立 1 行；有 toast 时即使 idle 也保留该行
- 空闲且无 toast 时 status 区高度为 0（cue/card 尚未存在）
- `NullView::toast` 仍是 no-op；集成测试的可观察 toast 放到 Task 3 的 recording view

- [ ] **Step 1: 写 reducer 失败测试。** 在 `turn_status.rs` 增加 `operation_temporarily_masks_and_then_restores_activity`、`mismatched_or_duplicate_finish_is_noop`、`turn_end_keeps_ui_operation`、`permission_precedes_cancelling`、`visible_operation_elapsed_ignores_turn_clock`（begin_turn 在 t0，compact start 在 t0+10s，断言可见 elapsed 按 operation 起算）。
- [ ] **Step 2: 运行 reducer 测试。** `cargo test -p nanobuild tui::turn_status::tests -- --nocapture`；预期新断言失败。
- [ ] **Step 3: 实现 shell/UI operation 分层字段。** `OperationStarted` 设置带 `started_at` 的 shell state；只有匹配 finish 才清除；`TurnEnded` 清 `turn_started_at`/activity/tools/permission/cancelling/shell，保留 UI operation。`begin_turn` 设置 `turn_started_at`。`set_cancelling` 不再删除 `permission_started_at`（遮盖即可）；Ctrl-C 拒权仍由 `permission_resolved` / `set_permission_ask(None)` 清权限展示。
- [ ] **Step 4: 固定状态优先级、颜色与计时。** 优先级见上。Loading/Compacting 复用 `BRANCH`，Clearing 复用 `WRITING`，Rewinding 复用 `RETRYING`。elapsed 按三条规则取值。
- [ ] **Step 5: 实现 cancellability 与窄屏降级。** `line(now, width, used_tokens)` 按 stop → token → elapsed 的次序删右侧片段；左侧 spinner/脉冲菱形始终保留。
- [ ] **Step 6: 接入 view contract 并绘制 toast。** `NullView` 新增方法 no-op；`TuiView` 把 `set_ui_operation` 交给 reducer，把 `replace_pending` 存字段，把 toast 存字段并在 `draw_at` 画出来。更新所有 `turn_status.line(now)` 调用点。
- [ ] **Step 7: 写画面失败测试。** `compacting_status_keeps_context_and_stop_hint`、`rewind_status_omits_stop`、`narrow_status_drops_right_metadata_in_order`、`toast_renders_when_idle_and_expires_on_tick`（断言 `rewind cannot be stopped` 出现在 buffer，到期后消失）。同时保证现有 `active_turn_shows_status_above_input_and_idle_hides_it` 仍然通过。
- [ ] **Step 8: 运行 TUI 状态回归。** `cargo test -p nanobuild tui::turn_status -- --nocapture`、`cargo test -p nanobuild tui::app::tests::active_turn_shows_status_above_input_and_idle_hides_it -- --nocapture`、`cargo test -p nanobuild tui::app::tests::toast_renders_when_idle_and_expires_on_tick -- --nocapture` 和 `cargo check --workspace --all-targets`。
- [ ] **Step 9: 提交。** `git add crates/nanobuild/src/session_ui.rs crates/nanobuild/src/tui/mod.rs crates/nanobuild/src/tui/turn_status.rs crates/nanobuild/src/tui/app.rs && git diff --cached --check && git commit -m "feat: model layered TUI operation status"`

---

### Task 3: 用 future 状态机非阻塞替换 session

**Files:**
- Modify: `crates/nanobuild/src/session_ui.rs`
  - 生产入口 `run_session_ui_with_input_options`（约 154–274 行）与公开 `run_session_loop`（约 278–326 行）：注入 `SessionFactory`
  - 主循环 `run_session_loop_with_max_turns`（约 328–559 行）：增加 Creating future 分支
  - `handle_clear`（约 561–577 行）：拆成“创建候选”与“安装/Shutdown 旧 handle”
  - `AfterCancel` / `apply_after_cancel` / `replace_session`（约 677–817 行）：Clear/Resume 不再同步 `replace_session().await`
  - `dispatch_input` / `handle_ctrl_c` / `handle_line` / `handle_exit`（约 857–1195 行）
  - 单元测试 `replace_session_keeps_empty_config_policy`（约 1336 行）必须改写，不得再调用同步 `replace_session`
- Modify: `crates/nanobuild/src/tui/app.rs`
  - `handle_crossterm`（约 193–246 行）或 `handle_key`（约 463–540 行）：`replace_pending` 时拦截 Enter，不调用 `InputBox::submit`
- Test: `crates/nanobuild/src/session_ui.rs`
- Test: `crates/nanobuild/tests/session_ui.rs`

**Consumes:** Task 2 的 `UiOperation`、`SessionView::{set_ui_operation,set_session_replace_pending,toast}`。

**Produces:**

```rust
struct SessionReplaceRequest {
    operation: UiOperation,
    resume_path: Option<PathBuf>,
}

enum SessionReplacePhase {
    WaitingForOperation(SessionReplaceRequest),
    Cancelling(SessionReplaceRequest),
    Creating {
        request: SessionReplaceRequest,
        future: Pin<Box<dyn Future<Output = Result<PreparedSession, String>> + Send>>,
    },
}

type SessionCreateFuture =
    Pin<Box<dyn Future<Output = Result<PreparedSession, String>> + Send>>;
type SessionFactory =
    Arc<dyn Fn(Option<PathBuf>) -> SessionCreateFuture + Send + Sync>;

struct UninstalledHandleGuard {
    handle: Option<SessionHandle>,
}

impl UninstalledHandleGuard {
    fn capture(handle: SessionHandle) -> Self {
        Self { handle: Some(handle) }
    }
    fn take(&mut self) -> Option<SessionHandle> {
        self.handle.take()
    }
}

impl Drop for UninstalledHandleGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.send(SessionCommand::Shutdown);
        }
    }
}

struct PreparedSession {
    guard: UninstalledHandleGuard,
    events: SessionEventReceiver,
    items: Vec<ConversationItem>,
}
```

`UninstalledHandleGuard` 必须从 `new_session` **成功返回那一刻**就包住 handle，不能等到 `PreparedSession` 整个构造成功。future 内部顺序：

1. `factory(path).await` 得到 handle
2. 立刻 `UninstalledHandleGuard::capture(handle)`
3. subscribe / `items()`
4. 任一步失败：drop guard → Shutdown，返回 `Err`
5. 成功：把 guard 放进 `PreparedSession`
6. `install()` 用 `guard.take()` 取走 handle 后再 Shutdown 旧 session 并交换；take 之后 Drop 不再 Shutdown 新 session
7. Creating future 被 `select!` 提前 drop（input/terminal/actor exit）：future 内的 guard Drop 关闭未安装 actor

busy 分流（`session_busy` 已含 queue）：

| 当前状态 | `/clear` 或 `/resume <id>` |
| --- | --- |
| idle | 直接 `Creating` |
| turn **或 queue** 或 compact | 只发一次 Cancel，进入 `Cancelling`，显示 `Cancelling…`，此时不得创建新 session |
| rewind | **不发 Cancel**，进入 `WaitingForOperation`，继续显示 `Rewinding…`，等 `rewind_rx` 收口再 `Creating` |

`Cancelling` 收到 cancel ack **或** 匹配的 `TurnEnded` 只转换一次。重复 ack/TurnEnded 不得二次创建。进入 `Creating` 时才 `set_ui_operation(Loading/Clearing)` 并启动 future。

`AfterCancel::Exit` 保留，但 **rewind 期间不得走 `request_cancel`**。退出合同：

| 场景 | 行为 |
| --- | --- |
| Ctrl-C + rewind | `toast("rewind cannot be stopped", 2s)`，不发 Cancel，不退出 |
| `/clear`/`/resume` + rewind | `WaitingForOperation`，不发 Cancel |
| `/exit` / EOF / 输入错误 + rewind（无 replacement） | 等 `rewind_rx` 收口，再 Shutdown 旧 handle；不发 Cancel |
| 任一 `SessionReplacePhase` 期间的 `InputEvent::Line`（含第二个 `/resume`/`/clear`、`/exit`、普通 prompt） | toast `session operation in progress` 约 2s，不覆盖首个请求，不 `submit` |
| Creating（load/clear）+ Ctrl-C | 不发 Cancel，不显示 stop |
| Cancelling 期间第二次 Ctrl-C | 保持现有 `cancel_ack.is_some() → 退出码 1`，不再额外发 Cancel |

TUI Enter 拦截：`replace_pending == true` 时在 `handle_crossterm` 消费 Enter，调用 `toast("session operation in progress", 2s)`，不调用 `InputBox::submit`。普通编辑键仍更新 draft/cursor。

集成测试必须能看见 toast。给 `tests/session_ui.rs`（或 `session_ui` 单元测试）加 recording view：

```rust
struct RecordingView {
    inner: NullView,
    toasts: Vec<String>,
}

impl SessionView for RecordingView {
    fn toast(&mut self, text: &str, _duration: Duration) {
        self.toasts.push(text.to_string());
    }
    // 其余委托 inner / NullView
}
impl TerminalEvents for RecordingView {}
```

`run_session_loop` 保持对现有测试的 `NullView` 路径；需要断言 toast 或 factory latch 的测试走 `run_session_loop_with_factory`。

必须改写的现有测试：

- `replace_session_keeps_empty_config_policy`：改为通过 factory/phase 安装，不再 `replace_session().await`
- rewind latch：增加 `cancel_count`；`/exit`、Ctrl-C 期间 `cancel_count == 0`
- compact latch：Ctrl-C/EOF 仍必须发 Cancel（可取消合同不变）

- [ ] **Step 1: 写 phase 纯状态测试。** 覆盖 idle → Creating、turn/queue/compact → Cancelling、rewind → WaitingForOperation、重复 cancel ack/TurnEnded 不创建两次。
- [ ] **Step 2: 运行 phase 测试。** `cargo test -p nanobuild session_ui::tests::session_replace -- --nocapture`；预期缺少状态机而失败。
- [ ] **Step 3: 引入 request/phase/guard/factory。** 生产入口与 `run_session_loop` 都构造/转发 `SessionFactory`（默认闭包调用 `AgentHost::new_session_with_max_turns`）。删除 Clear/Resume 对同步 `replace_session(...).await` 的依赖。
- [ ] **Step 4: 增加 Creating future select branch。** 主 `tokio::select!` 继续处理 ask、session event、cancel ack、compact/rewind oneshot、input、terminal 和 tick。
- [ ] **Step 5: 实现成功/失败安装与 drop 收口。** 成功：`guard.take()`，Shutdown 旧 handle 一次，交换 handle/events，清 queue/ask/rx，回放 items，reset usage/header，清 operation/pending/cue。失败：保留旧 handle/events，清 operation/pending，`view.system` 现有错误。actor exit、input/terminal 源退出和所有提前 return 都 drop Creating future（从而 Shutdown 未安装 handle）并清 UI operation/pending。
- [ ] **Step 6: 实现输入保护。** 三个 phase 都 `set_session_replace_pending(true)`；TUI Enter 与注入 `InputEvent::Line` 均 toast 且不覆盖请求。
- [ ] **Step 7: 实现 rewind 不可取消的全部路径。** Ctrl-C toast；`/clear`/`/resume` 进 WaitingForOperation；`/exit`/EOF/输入错误等待 `rewind_rx` 再 Shutdown。Creating 时 Ctrl-C 不发 cancel。
- [ ] **Step 8: 写集成失败测试。** `busy_resume_waits_for_cancel_ack_before_factory`、`queued_prompt_resume_enters_cancelling_not_creating`、`resume_waits_for_rewind_without_cancel`、`ctrl_c_during_rewind_toasts_and_does_not_cancel`、`eof_during_rewind_waits_without_cancel`、`replacement_future_keeps_terminal_and_tick_progressing`、`replacement_failure_keeps_old_session_alive`、`uninstalled_candidate_is_shutdown_on_input_exit`。
- [ ] **Step 9: 更新既有 latch 与单元测试。** `RewindLatch.cancel_count`；改写 `replace_session_keeps_empty_config_policy`；保留 compact 可取消断言。
- [ ] **Step 10: 运行 session UI 回归。** `cargo test -p nanobuild --test session_ui -- --nocapture`、`cargo test -p nanobuild session_ui::tests -- --nocapture` 与 `cargo check --workspace --all-targets`。
- [ ] **Step 11: 提交。** `git add crates/nanobuild/src/session_ui.rs crates/nanobuild/src/tui/app.rs crates/nanobuild/tests/session_ui.rs && git diff --cached --check && git commit -m "feat: make TUI session replacement nonblocking"`

---

### Task 4: 为 transcript 增加稳定 ID、Thought 正文和折叠状态

**Files:**
- Modify: `Cargo.toml`（`[workspace.dependencies]` 增加 `unicode-segmentation`，版本以 `cargo add --workspace` 为准）
- Modify: `Cargo.lock`
- Modify: `crates/nanobuild/Cargo.toml`
- Modify: `crates/nanobuild/src/tui/transcript.rs`
- Modify: `crates/nanobuild/src/tui/render.rs`（enum pattern、折叠 header、`◆ Thought for 3.2s`）
- Modify: `crates/nanobuild/src/tui/app.rs`（现有 `CachedEntry` 因 `TranscriptEntry` 形状变化而跟改，仍留在 app.rs，迁走是 Task 6）
- Test: `crates/nanobuild/src/tui/transcript.rs`
- Test: `crates/nanobuild/src/tui/render.rs`

**Interfaces:**

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EntryId(u64);

pub enum TranscriptEntry {
    User { id: EntryId, text: String, time: Option<String> },
    Assistant { id: EntryId, text: String, time: Option<String> },
    Thought {
        id: EntryId,
        text: Option<String>,
        duration: Option<Duration>,
        live: bool,
        collapsed: bool,
    },
    Tool {
        id: EntryId,
        call_id: Option<String>,
        name: String,
        summary: String,
        output: String,
        output_base_offset: u64,
        output_truncated: bool,
        collapsed: bool,
        status: ToolStatus,
    },
    // Worked/System also receive id
}

pub struct TranscriptModel {
    entries: Vec<TranscriptEntry>,
    next_entry_id: u64,
    content_revision: u64,
    // existing clocks
}
```

完成 Thought header 精确为 `◆ Thought for 3.2s`。无时长为 `◆ Thought`。

`ToolFinished` 按 call ID 更新，找不到条目 no-op，**不得重置** `output_base_offset`，不得改写用户已经选择的 `collapsed`。并发同名工具继续按 call ID 区分。状态行仍显示 `running_tools.last()`（最近启动且仍运行）。

- [ ] **Step 1: 写 Thought 失败测试。** 将现有 `reasoning_delta_inserts_live_thought_then_text_closes_it` 扩展为正文累加、live/completed 默认折叠、完成 header 精确 `◆ Thought for 3.2s`；增加回放 `ReasoningItem.text = Some/None/empty` 三种断言。回放时长来自 `ReasoningItem.duration_ms`。
- [ ] **Step 2: 写 Tool/ID/revision 失败测试。** 覆盖 running/replay 默认展开、finish 保留用户折叠状态、finish 不重置 `output_base_offset`、并发同名 call ID 更新、replace 后 ID 不复用、fold/resize 等非内容操作不 bump revision。
- [ ] **Step 3: 运行 transcript 测试。** `cargo test -p nanobuild tui::transcript::tests -- --nocapture`；预期新字段和行为未实现而失败。
- [ ] **Step 4: 集中创建条目。** 增加 `alloc_id`/`push_entry`/`bump_revision` helper，所有 echo/system/replay/event 路径通过 helper；`replace_items` 构造新列表且只保证 revision 单调，不重置 `next_entry_id`。
- [ ] **Step 5: 保存 reasoning 正文。** `ReasoningDelta { text }` 追加到同一个 live Thought；`finish_thought` 只更新 live/duration，不覆盖用户已选的 `collapsed`。
- [ ] **Step 6: 增加 grapheme 依赖并维护 Tool output 绝对 offset。** workspace 依赖由 `cargo add` 写入；`append_capped_output` 返回淘汰的规范化 UTF-8 字节数，并在 grapheme 边界推进 `output_base_offset`。
- [ ] **Step 7: 增加交互查询 API。** 实现 `entry(id)`、`entry_index(id)`、`interactive_ids()`、`set_collapsed(id, bool)`、`toggle_collapsed(id)`；这些方法不 bump revision。
- [ ] **Step 8: 做最小渲染迁移。** 更新 enum pattern，collapsed 只画 header；Thought 展开后显示正文或暗色 `Thought details unavailable`；Tool running 仍最多显示最近 8 个可视行。
- [ ] **Step 9: 运行 transcript/render 回归。** `cargo test -p nanobuild tui::transcript::tests -- --nocapture`、`cargo test -p nanobuild tui::render::tests -- --nocapture` 与 `cargo check --workspace --all-targets`。
- [ ] **Step 10: 提交。** `git add Cargo.toml Cargo.lock crates/nanobuild/Cargo.toml crates/nanobuild/src/tui/transcript.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/app.rs && git diff --cached --check && git commit -m "feat: make transcript blocks interactive"`

---

### Task 5: 保留 Markdown 混合样式并按 grapheme 折行

**Files:**
- Modify: `crates/nanobuild/src/tui/markdown.rs`
- Modify: `crates/nanobuild/src/tui/wrap.rs`
- Modify: `crates/nanobuild/src/tui/render.rs`
- Modify: `crates/nanobuild/src/tui/app.rs`（`paint_entry_line` 等 span 合成）
- Test: `crates/nanobuild/src/tui/{markdown,wrap,render,app}.rs`

**Consumes:** Task 4 的 `unicode-segmentation`。

**Produces:**

```rust
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SpanRole { #[default] Plain, InlineCode, CodeBlock, Link }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpanStyle {
    pub role: SpanRole,
    pub bold: bool,
    pub italic: bool,
    pub dim: bool,
}

pub struct MdSpan {
    pub text: String,
    pub style: SpanStyle,
    pub source_range: Option<Range<u64>>,
}

pub struct PaintedSpan {
    pub text: String,
    pub style: SpanStyle,
    pub source_range: Option<Range<u64>>,
}

pub enum LineStyle {
    Plain,
    User,
    Heading,
    ToolHeader(ToolStatus),
    ToolOutput,
    System(SystemKind),
}

pub struct PaintedLine {
    pub spans: Vec<PaintedSpan>,
    pub timestamp: Option<String>,
    pub style: LineStyle,
}

pub fn wrap_spans(spans: &[MdSpan], width: usize) -> Vec<Vec<MdSpan>>;
pub fn wrap_display(text: &str, width: usize) -> Vec<String>; // 委托 wrap_spans，保持旧签名
```

`wrap_display` 不得继续按 `char` 折行。实现为单 span 的 `wrap_spans` 再 join。User/Thought/Tool output 与 Assistant Markdown 共用同一 grapheme 原语，这样 Task 6 的 `Body`/`ToolOutput` 锚点才和折行一致。

`source_range` 规则：

- 真实正文 span：指向原始条目 UTF-8 byte range
- 列表符号（`- ` / `1. `）、工具输出前缀 `  │ `、截断提示等合成文本：`None`
- Markdown delimiter 与隐藏的 link URL 不进入可见 span，但相邻可见 span 的 range 仍指向原始 label/正文，不能把 URL 字节算进 label

必须改写的现有测试：

- `markdown.rs::fence_is_preformatted_plain_without_markers`：fence 行改为 `SpanRole::CodeBlock`，不再断言 `Mark::Plain`
- `markdown.rs::bold_and_list_and_fence`：去掉 `Mark::Code`
- `render.rs` 中 `painted[2].mark == Mark::Code` 一类断言改为 `SpanRole` / `LineStyle`
- `app.rs::assistant_markdown_marks_are_visible`、`fenced_code_block_is_not_underlined` 继续通过

- [ ] **Step 1: 写 parser 失败测试。** 覆盖 `plain **bold** and \`code\``、`[label](url)`、heading link、`**[label](url)**`、未闭合 inline/fence；断言只有 Link role 带 underline 资格，delimiter/URL 不显示，正文 source range 指向原始 UTF-8 byte。
- [ ] **Step 2: 运行 parser 测试。** `cargo test -p nanobuild tui::markdown::tests -- --nocapture`；预期旧互斥 `Mark` 无法保留组合样式。
- [ ] **Step 3: 实现带 inherited modifiers 的浅 parser。** heading 传入 bold base；bold/italic 递归解析内部内容；link 把 Link role 应用于每个可见 label span 并保留其中的 bold/italic；inline code/fence 不继续解析。未闭合 inline/fence 连同 marker 退化为 Plain；fenced code line 保留全部内部空格和缩进。
- [ ] **Step 4: 写 grapheme wrap 失败测试。** 覆盖 CJK、`👨‍👩‍👧‍👦`、旗帜、肤色修饰符、组合字符、跨 span 空格断行、单 grapheme 宽于 width 的终止性，以及 `wrap_display` 对同一 emoji 不从 cluster 中间切开。
- [ ] **Step 5: 实现 `wrap_spans` 并让 `wrap_display` 委托它。** `UnicodeSegmentation::grapheme_indices(true)` + `UnicodeWidthStr`；每次循环至少消费一个完整 grapheme，切片同步调整 source range。
- [ ] **Step 6: 把 renderer 改为 rich spans。** `painted_assistant` 不再 join span；合成顺序为行 base → role color → modifiers；只有 `SpanRole::Link` 添加 underline。Tool 前缀 span 的 `source_range = None`，output 正文 span 带绝对 `output_base_offset + local`。
- [ ] **Step 7: 保留时间戳隔离。** timestamp 只在第一条可视行追加为独立 ratatui span，不能继承前一个 Markdown span 的 bold/italic/underline。
- [ ] **Step 8: 写 TestBackend 画面测试并改写旧 Mark 断言。** 更新 `assistant_markdown_marks_are_visible`，新增 `mixed_markdown_preserves_styles_on_one_row`、`only_links_are_underlined`、`styled_spans_survive_wrapping`；改写 markdown/render 中所有 `Mark::` 断言。
- [ ] **Step 9: 运行 Markdown 回归。** `cargo test -p nanobuild tui::markdown::tests -- --nocapture`、`cargo test -p nanobuild tui::wrap::tests -- --nocapture`、`cargo test -p nanobuild tui::render::tests -- --nocapture`、`cargo test -p nanobuild tui::app::tests::mixed_markdown_preserves_styles_on_one_row -- --nocapture` 与 `cargo check --workspace --all-targets`。
- [ ] **Step 10: 提交。** `git add crates/nanobuild/src/tui/markdown.rs crates/nanobuild/src/tui/wrap.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/app.rs && git diff --cached --check && git commit -m "fix: preserve mixed Markdown styles in TUI"`

---

### Task 6: 建立语义 scrollback 缓存、离底提示和长会话导航

**Files:**
- Create: `crates/nanobuild/src/tui/scrollback.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs`
- Modify: `crates/nanobuild/src/tui/render.rs`（`PaintedLine` 增加 `anchor`）
- Modify: `crates/nanobuild/src/tui/app.rs`（删除本地 `CachedEntry`，改用 scrollback 模块；焦点/导航/cue；**不要**实现 permission/slash tiny mode）
- Test: `crates/nanobuild/src/tui/scrollback.rs`
- Test: `crates/nanobuild/src/tui/app.rs`

**Consumes:** Task 4 `EntryId`/`content_revision`/`output_base_offset`；Task 5 `PaintedLine` spans 与 grapheme wrap。

**Produces:**

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus { Input, Scrollback }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentRegion { Body, ToolOutput }

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnchorPoint {
    Header,
    Content { region: ContentRegion, source_offset: u64 },
}

pub struct ScrollAnchor {
    pub entry_id: EntryId,
    pub point: AnchorPoint,
}

struct CachedEntry {
    id: EntryId,
    entry_index: usize,
    start_line: usize,
    lines: Vec<CachedLine>,
}
```

`app.rs` 现有 `struct CachedEntry { entry, lines }` 必须删除，由 `scrollback.rs` 的累计行缓存取代。禁止两套 cache。

本 Task 在现有 overlay 布局上插入 cue 行：header、transcript、overlay（permission/slash/confirmation）、cue、toast、status、input、footer。`20x6` 三模式与 constraint 总和校验留给 Task 8。cue 打开卡片时的隐藏在 Task 8 接好；本 Task 的 cue 测试可以先不依赖卡片。

键盘合同：

- Input Esc：若 slash overlay 打开则关闭它；否则进入 Scrollback，选 viewport 内最靠下的 Tool/Thought；没有可交互块则无选择
- Input Home/End：只移动光标，不改变 transcript（现有行为，禁止改掉）
- 无卡片时 PageUp/PageDown：Input 与 Scrollback 都滚动 transcript（现有 `page_up_and_mouse_scroll_return_none` 继续通过）
- Scrollback：`j`/`k`/Up/Down 在 Tool/Thought 间移动；Enter/Right 展开，Left 折叠，Enter 在已展开块上再按则折叠；`g`/Home 顶部；`G`/End 底部并 follow；`[`/`]` 跳到上/下一个 User 首行；Esc 回 Input 且 draft/cursor 不变

- [ ] **Step 1: 写缓存/anchor 失败测试。** offset→anchor→offset roundtrip、resize 重排保持 source position、Thought 折叠回 Header、Tool 前缀淘汰回 `output_base_offset`、删除条目选择最近存活项。
- [ ] **Step 2: 运行 scrollback 测试。** `cargo test -p nanobuild tui::scrollback::tests -- --nocapture`；预期模块尚不存在。
- [ ] **Step 3: 实现累计行缓存并迁走 `CachedEntry`。** 给 `PaintedLine` 增加 `anchor: AnchorPoint`；`visible_lines` 用 `partition_point` 找首 entry，禁止再 `flat_map(...).skip(offset)` 扫描全表。
- [ ] **Step 4: 在 app 中维护语义 anchor。** `follow == false` 时保存 viewport 第一行 anchor；content/fold/resize 后刷新并 resolve/clamp；session replace/clear/rewind 回到底部并清 anchor/selection。
- [ ] **Step 5: 写 cue revision 失败测试。** 离底后 Assistant/Thought/Tool delta 设置 cue；resize/fold 不设置；End/G/echo user/replace 清除。
- [ ] **Step 6: 实现 new-output 状态。** 离底记录 `seen_revision`；`content_revision() > seen_revision` 时 `new_output = true`；正常高度独立一行 `↓ New output · End to follow`，与 active status、toast 同时存在。
- [ ] **Step 7: 实现键盘焦点与导航。** 按上面的键盘合同；不要让 Input 焦点的 Home/End 跳 transcript。
- [ ] **Step 8: 实现鼠标命中。** 每帧重建可见 Tool/Thought header rect；header 左键选择并 toggle 且切到 Scrollback；正文行只选择。无卡片时滚轮始终滚 transcript 并关闭 follow。本 Task 权限 overlay 仍可像现在一样把 PageUp 传给 transcript；卡片抢滚轮是 Task 8。
- [ ] **Step 9: 限制 animation 扫描。** `tool_animation_active` 只用 cached `start_line` 判断 viewport；offscreen running tool 不触发工具 header 动画。status spinner 仍由 reducer 驱动。
- [ ] **Step 10: 运行导航回归。** `cargo test -p nanobuild tui::scrollback::tests -- --nocapture`、`cargo test -p nanobuild tui::app::tests -- --nocapture` 与 `cargo check --workspace --all-targets`。现有 `page_up_and_mouse_scroll_return_none` 必须仍通过。
- [ ] **Step 11: 提交。** `git add crates/nanobuild/src/tui/scrollback.rs crates/nanobuild/src/tui/mod.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/app.rs && git diff --cached --check && git commit -m "feat: add semantic TUI scrollback navigation"`

---

### Task 7: 异步复制 Tool/Thought

**Files:**
- Create: `crates/nanobuild/src/tui/clipboard.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs`
- Modify: `crates/nanobuild/src/tui/transcript.rs`（copy payload API）
- Modify: `crates/nanobuild/src/tui/render.rs`（`pub(crate) fn tool_label` 若尚未导出）
- Modify: `crates/nanobuild/src/tui/app.rs`（Scrollback `y`、worker channel、`tick` 收口）
- Test: `crates/nanobuild/src/tui/clipboard.rs`
- Test: `crates/nanobuild/src/tui/app.rs`
- Test: `crates/nanobuild/src/tui/transcript.rs`

**Consumes:** Task 2 已绘制的 toast 通道；Task 4/6 的选择与 payload 边界。本 Task **不再实现 toast 绘制或过期**。

**Produces:**

```rust
#[async_trait::async_trait]
pub(crate) trait Clipboard: Send + Sync {
    async fn set_text(&self, text: String) -> Result<(), ClipboardError>;
}

enum CopyKind { Thought, Tool }

struct CopyResult {
    kind: CopyKind,
    result: Result<(), ClipboardError>,
}
```

生产 clipboard 使用 `tokio::process::Command`，`kill_on_drop(true)`。macOS 只试 `pbcopy`；Linux 依次 `wl-copy`、`xclip -selection clipboard`、`xsel --clipboard --input`。worker：

```rust
tokio::spawn(async move {
    let result = tokio::time::timeout(Duration::from_secs(1), clipboard.set_text(text)).await;
    let _ = tx.send(CopyResult { kind, result: match result {
        Ok(inner) => inner,
        Err(_) => Err(ClipboardError::Timeout),
    }});
});
```

`handle_crossterm` 只 `spawn` 并立即返回。`tick` 或主循环 drain channel：成功/失败只更新 toast，不恢复旧 selection。

文案（走 Task 2 toast）：success 1.5s `Copied thought` / `Copied tool output`；failure 2s `Clipboard unavailable`；`text = None` 的 Thought 2s `Thought details unavailable` 且不调用 clipboard。

- [ ] **Step 1: 写复制 payload 失败测试。** Thought 只返回原始 reasoning；Tool 返回友好 label/summary 加完整有界 preview；`output_truncated` 末尾追加 `[output truncated]`；Thought `text=None` 返回 unavailable 而不生成请求。
- [ ] **Step 2: 运行 payload 测试。** `cargo test -p nanobuild tui::transcript::tests::copy_ -- --nocapture`；预期复制 API 不存在。
- [ ] **Step 3: 实现 production clipboard。** 见上；错误文本不进入 transcript。
- [ ] **Step 4: 写 worker 失败测试并统一超时。** 使用 `#[tokio::test]`。注入 memory clipboard、立即失败 clipboard、延迟超过 1 秒的 fake；断言 terminal handler 立即返回，超时 future 被 drop 后按失败结束。
- [ ] **Step 5: 接入 `y`。** 仅 Scrollback 焦点 + 选中 Tool/Thought。
- [ ] **Step 6: 接到现有 toast。** 不重新实现绘制；只选对文案和 duration。
- [ ] **Step 7: 运行复制回归。** `cargo test -p nanobuild tui::clipboard::tests -- --nocapture`、`cargo test -p nanobuild tui::app::tests::copy_ -- --nocapture`、`cargo test -p nanobuild tui::transcript::tests::copy_ -- --nocapture` 与 `cargo check --workspace --all-targets`。
- [ ] **Step 8: 提交。** `git add crates/nanobuild/src/tui/clipboard.rs crates/nanobuild/src/tui/mod.rs crates/nanobuild/src/tui/transcript.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/app.rs && git diff --cached --check && git commit -m "feat: copy TUI tool and thought blocks"`

---

### Task 8: 将权限与斜杠界面改为独立卡片，并接管完整布局栈

本 Task 是垂直布局的唯一负责人。Task 2/6 插入的 toast/cue 必须在这里纳入完整约束分配。

**Files:**
- Create: `crates/nanobuild/src/tui/card.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs`
- Modify: `crates/nanobuild/src/tui/input_box.rs`
- Modify: `crates/nanobuild/src/tui/render.rs`（`pub(crate) fn tool_label`）
- Modify: `crates/nanobuild/src/tui/app.rs`（删除 `overlay_lines` 对 permission/slash 的绘制；**保留 rewind confirmation overlay**；重写 `draw_at` 约束）
- Test: `crates/nanobuild/src/tui/card.rs`
- Test: `crates/nanobuild/src/tui/input_box.rs`
- Test: `crates/nanobuild/src/tui/app.rs`

**Produces:**

```rust
pub(crate) struct PermissionCardState {
    tool_name: String,
    summary: String,
    body_scroll: usize,
}

pub(crate) struct CardLayout {
    pub outer: Rect,
    pub body: Rect,
    pub footer: Rect,
    pub visible_body: Range<usize>,
    pub row_hits: Vec<(usize, Rect)>,
}

pub(crate) enum LayoutMode {
    Normal,
    PermissionTiny,
    SlashTiny,
}
```

最终垂直顺序：

```text
header
transcript
card            // permission 或 slash，不同时出现
confirmation    // rewind y/n overlay，独立层，不是 CardLayout 业务状态
cue
toast
status
input
footer
```

高度不足时隐藏顺序：toast → cue → card body →（再按各 tiny mode 裁 header/transcript/status）。任意分支 `Constraint` 长度之和 ≤ `area.height`。

rewind confirmation：

- 继续用 `set_confirmation` / 现有 y/n 合同（只接受 y/n，不接受 a，Enter 不提交）
- 独立 overlay 区域，两行文案即可，不必做成权限卡
- 与 permission/slash 同时出现时 confirmation 画在 card 下方；实际产品路径里 `/rewind` 确认时没有权限卡

事件路由（每个事件只被一层消费）：

```text
Ctrl-C / Ctrl-D
  → permission card
  → rewind confirmation
  → slash card
  → active Focus
```

卡片打开时其滚轮、PageUp/PageDown、点击不得落到 transcript/input。无卡片时滚轮与 PageUp/PageDown 归 transcript。

必须改写的现有测试：

- `slash_overlay_tab_and_enter`：行为保留，断言改为卡片而不是旧 overlay 行
- `page_up_scrolls_during_permission_overlay`：改为 **权限卡 body 滚动**，且 `follow` 不被关掉（事件不得落到 transcript）
- `paste_ignored_during_permission_overlay`：继续通过
- `permission_keys_and_enter_ignored`、`confirmation_accepts_only_yes_or_no`：继续通过
- `apply_replaced_session_to_view_clears_permission_overlay`：继续通过

- [ ] **Step 1: 写 card 几何失败测试。** body 最多 8 行、header/footer 固定、PageUp/PageDown clamp、窄 footer 三档、所有 constraint 总高不超过 area。
- [ ] **Step 2: 运行 card 测试。** `cargo test -p nanobuild tui::card::tests -- --nocapture`；预期模块尚不存在。
- [ ] **Step 3: 实现共用几何，不合并业务状态。** `CardLayout` 只计算/渲染边框、wrap、body viewport、footer 和 hit rect。permission scroll、slash selection、confirmation 文案分属三份状态，独立清理。
- [ ] **Step 4: 接入权限卡。** `set_permission_ask` 保存原始 tool name + 完整 summary；画面用 `tool_label` 转友好 label；summary 仍写入 Tool transcript 审计条目。title 正常 `Permission required`，tiny 宽度 `Permission`。body 0..8 行，footer 常驻。打开权限卡时隐藏 slash。y/a/n 直接提交；Enter/普通字符/paste 被消费。
- [ ] **Step 5: 接入斜杠卡。** 继续 `slash_matches` 与现有命令集合；最多 8 行；Up/Down 选择、Tab 补全、Enter 提交、Esc 保留 buffer；窄屏先隐藏说明；滚轮移动选择，点击只选择不执行。
- [ ] **Step 6: 固定事件路由并保留 confirmation。** 见上表。confirmation 的 PageUp 不滚权限卡、不滚 transcript。
- [ ] **Step 7: 实现完整布局栈与 tiny modes。** `20x6` permission 独占 terminal，保留 title/tool/一行 summary/不超过两行 action，隐藏 header/transcript/status/input/footer/cue/toast。`20x6` slash 保留一条 selected command + 3 行 input。无 card 保留 3 行 input + 1 行 transcript。更低 permission 高度按 body → tool label 降级，title/action 最后保留。正常高度 status 与 cue 同时可见；toast 最先被裁。
- [ ] **Step 8: 写 TestBackend 画面测试。** `permission_card_keeps_footer_while_body_scrolls`、`slash_card_click_selects_without_executing`、`event_is_consumed_by_highest_priority_layer`、`confirmation_overlay_survives_card_refactor`、`cue_hidden_while_card_open_but_state_kept`，以及 `20x6` 三模式、`40x10`、`80x24` 布局断言。
- [ ] **Step 9: 运行卡片回归。** `cargo test -p nanobuild tui::card::tests -- --nocapture`、`cargo test -p nanobuild tui::input_box::tests -- --nocapture`、`cargo test -p nanobuild tui::app::tests -- --nocapture` 与 `cargo check --workspace --all-targets`。
- [ ] **Step 10: 提交。** `git add crates/nanobuild/src/tui/card.rs crates/nanobuild/src/tui/mod.rs crates/nanobuild/src/tui/input_box.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/app.rs && git diff --cached --check && git commit -m "feat: render TUI interactions as cards"`

---

### Task 9: 锁定五项能力的组合行为

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs`（测试模块）
- Modify: `crates/nanobuild/src/tui/turn_status.rs`（测试模块）
- Modify: `crates/nanobuild/tests/session_ui.rs`
- Modify: `crates/nanobuild-shell/tests/session_tui_events.rs`

本 Task **只加组合测试**。若测试失败，只允许修明显偏离已写合同的实现 bug，不得借“组合缺陷”改 spec 已冻结的 elapsed、Cancel、confirmation、grapheme wrap 或布局优先级。

- [ ] **Step 1: 写状态+cue+card+confirmation 组合画面测试。** `80x24` 同时制造 running turn、离底新输出与 slash/permission card；card 打开时 cue 暂时隐藏、关闭后 status 与 cue 分占两行。另测 rewind confirmation 与 status 同时可见、y 仍只确认 rewind。
- [ ] **Step 2: 写 replace+selection+clipboard 组合测试。** 选中旧 Tool、启动异步 copy、执行 `replace_items`；selection/hit rect/anchor 清理，晚到 copy result 只显示 toast。使用 `#[tokio::test]`。
- [ ] **Step 3: 写 operation+fold 组合测试。** 展开 live Thought、进入 compact、finish compact 后恢复 Thinking/Responding；compact 期间 elapsed 为 compact 时钟；Tool 完成不改变用户折叠；TurnEnded 不清 UI Creating operation。
- [ ] **Step 4: 写窄屏 rich Markdown 回归。** `40x10` 和 `20x6` 分别渲染 link/code/bold/CJK/emoji；无 panic、无横向溢出、code 无 underline、必要操作行可见。
- [ ] **Step 5: 运行所有定向组合测试。** `cargo test -p nanobuild tui::app::tests -- --nocapture`、`cargo test -p nanobuild --test session_ui -- --nocapture`、`cargo test -p nanobuild-shell --test session_tui_events -- --nocapture`。
- [ ] **Step 6: 提交。** `git add crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/turn_status.rs crates/nanobuild/tests/session_ui.rs crates/nanobuild-shell/tests/session_tui_events.rs && git diff --cached --check && git commit -m "test: cover integrated TUI interaction states"`

---

### Task 10: 完整验证与交付审查

**Files:**
- Verify only unless a failing check identifies an in-scope defect.

- [ ] **Step 1: 格式化并确认无漂移。** 运行 `cargo fmt --all`，随后 `cargo fmt --all -- --check`；若格式化产生修改，把文件归入对应最近 Task 的修复提交，不创建只有格式噪音的独立提交。
- [ ] **Step 2: 检查全部 target。** `cargo check --workspace --all-targets`。
- [ ] **Step 3: 严格 lint。** `cargo clippy --workspace --all-targets -- -D warnings`。
- [ ] **Step 4: 跑完整测试。** `cargo test --workspace`。
- [ ] **Step 5: 检查 diff 完整性。** `git diff --check`、`git status --short --branch`、`git log --oneline -12`；逐项对照 spec §11 的 shell/session、card、transcript、Markdown、scroll/layout 清单。
- [ ] **Step 6: 做残留扫描。** 运行

  ```bash
  rg -n "Thought for|overlay_lines|Mark::Code|Mark::Plain|flat_map\(\|entry\| entry\.lines|replace_session\(.*await|wrap_display\([^,]+, .*\)" crates/nanobuild crates/nanobuild-shell
  ```

  每个命中必须是测试夹具、`wrap_display` 对 `wrap_spans` 的委托、兼容 helper，或已确认不再位于旧执行路径。`overlay_lines` 若仍存在，只允许服务 rewind confirmation，不得再绘制 permission/slash。
- [ ] **Step 7: 审核提交边界。** 从 `git log --oneline -12` 取得本次新增提交，对每个 SHA 运行 `git show --stat --oneline SHA` 和 `git show --check SHA`，确认没有 spec/plan 外文件、调试输出、未跟踪产物或未声明依赖。
- [ ] **Step 8: 汇报。** 给出各提交 SHA、五项能力的验证证据、完整命令结果和仍明确排除的 fullscreen viewer；只有所有门槛通过才声明完成。特别确认：compact 耗时不是 turn 耗时、rewind 全路径无延迟 Cancel、confirmation overlay 仍可见、toast 在复制之外也能显示。
