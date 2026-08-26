# TUI Interaction and Rendering Enhancements Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 在现有 nanobuild 全屏 TUI 上交付完整操作状态生命周期、独立权限/斜杠卡片、可折叠并可复制的 Tool/Thought、正确的 Markdown 混合样式，以及离底提示和长会话导航。

**Architecture:** 保持 shell actor、`session_ui` 编排、`TranscriptModel` 内容状态、`TuiView` 终端状态四层分离。shell 只发布真实 operation 事件；`session_ui` 用显式 future 状态机替换会话；渲染缓存以 `EntryId + source byte offset` 建立语义锚点；卡片和剪贴板通过小型独立模块接入现有 TUI，不移植 Grok Build 的完整 pager。

**Tech Stack:** Rust 2021、Tokio、ratatui 0.29、crossterm 0.28、unicode-width 0.2、unicode-segmentation、现有 `TestBackend` 与 workspace Cargo 测试。

**Spec:** `docs/superpowers/specs/2026-08-26-tui-interaction-and-rendering-design.md`

## Global Constraints

- 所有行为按 TDD 推进：先新增一个边界明确的失败测试，确认失败原因，再写最小实现并让该测试通过。
- 不改变 `-p` headless 输出协议，不增加全屏查看器、图片、表格、语法高亮、链接点击或完整 pager。
- `OperationFinished` 只收口展示状态；现有 oneshot 与 System 文案继续传递业务结果。
- rewind 仍不可取消；Ctrl-C 只显示 `rewind cannot be stopped`，绝不向 actor 发送延迟生效的 Cancel。
- Tool/Thought 复制范围止于 TUI 已缓存的 16 KiB 有界预览，不把完整工具结果放进 UI 事件。
- `EntryId` 在一个 `TuiView` 生命周期内不复用；`replace_items`/clear/resume/rewind 可重建条目，但不得把 ID 计数器归零。
- content revision 只因正文或条目变化递增；滚动、选择、折叠、resize、spinner tick 和纯样式重建不递增。
- 终端布局全部使用 saturating arithmetic；`20x6` 的 permission/slash/no-card 三种模式必须不 panic 且保留规定的操作行。
- 每次提交前运行 `git status --short` 和 `git diff --cached --check`，只暂存当前 Task 的文件；不得带入用户无关修改。
- 每个 Rust 提交至少运行当前 Task 的定向测试与 `cargo check --workspace --all-targets`，避免漏暂存导致提交本身无法构建。

---

## File Structure

| 文件 | 责任 | 动作 |
| --- | --- | --- |
| `Cargo.toml` | workspace 增加 `unicode-segmentation` | 修改 |
| `Cargo.lock` | nanobuild crate 的直接 grapheme 依赖锁定（crate 已由 ratatui 间接存在） | 修改 |
| `crates/nanobuild/Cargo.toml` | 引用 workspace grapheme 依赖 | 修改 |
| `crates/nanobuild-shell/src/session/events.rs` | `SessionOperation` 与 operation lifecycle 事件 | 修改 |
| `crates/nanobuild-shell/src/session/{mod,compact,actor,turn}.rs` | 导出 operation 类型并在 manual/auto compact、rewind 的真实起止路径发事件 | 修改 |
| `crates/nanobuild-shell/src/lib.rs` | 对 CLI/TUI 重新导出 `SessionOperation` | 修改 |
| `crates/nanobuild-shell/tests/{session_tui_events,turn_loop,rewind}.rs` | operation 顺序、失败和取消回归 | 修改 |
| `crates/nanobuild/src/session_ui.rs` | `UiOperation`、非阻塞 replacement phase、rewind Ctrl-C 合同 | 修改 |
| `crates/nanobuild/tests/session_ui.rs` | replacement 排序、失败保活、事件循环推进与不可取消 rewind | 修改 |
| `crates/nanobuild/src/tui/mod.rs` | 新模块导出及 `SessionView` 的 operation/toast/submit-block 合同 | 修改 |
| `crates/nanobuild/src/tui/turn_status.rs` | 分层状态 reducer、优先级、总回合耗时、stop/token 右侧信息 | 修改 |
| `crates/nanobuild/src/tui/transcript.rs` | `EntryId`、Thought 正文、折叠、revision、Tool output 绝对 offset | 修改 |
| `crates/nanobuild/src/tui/markdown.rs` | 带 role/modifier/source range 的浅 Markdown span 解析 | 修改 |
| `crates/nanobuild/src/tui/wrap.rs` | grapheme-safe `wrap_spans` | 修改 |
| `crates/nanobuild/src/tui/render.rs` | rich spans、折叠块、内容 region/source offset、复制文本 | 修改 |
| `crates/nanobuild/src/tui/scrollback.rs` | 焦点、选择、累计行缓存、语义 anchor 与块/回合导航 | 新建 |
| `crates/nanobuild/src/tui/clipboard.rs` | 可注入异步 clipboard、平台命令、1 秒超时 | 新建 |
| `crates/nanobuild/src/tui/card.rs` | card 几何、固定 header/footer、滚动 body、tiny 降级和 hit rect | 新建 |
| `crates/nanobuild/src/tui/input_box.rs` | 斜杠卡选择/补全接口与 submission block 协作 | 修改 |
| `crates/nanobuild/src/tui/app.rs` | 事件路由、卡片、焦点/鼠标、toast/cue、动态布局和绘制 | 修改 |

## Interface Dependency Order

```text
SessionOperation events
        │
        ├── TurnStatus reducer ── UiOperation/view contract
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
        └── copy payload ── async clipboard worker

CardLayout ── permission/slash state ── global event routing/layout priority
```

---

### Task 1: 发布 shell operation 的真实生命周期

**Files:**
- Modify: `crates/nanobuild-shell/src/session/events.rs:14-65`
- Modify: `crates/nanobuild-shell/src/session/mod.rs:1-24`
- Modify: `crates/nanobuild-shell/src/lib.rs:1-11`
- Modify: `crates/nanobuild-shell/src/session/compact.rs:21-89`
- Modify: `crates/nanobuild-shell/src/session/actor.rs:169-318`
- Modify: `crates/nanobuild-shell/src/session/turn.rs:140-201`
- Modify: `crates/nanobuild/src/tui/transcript.rs:88-137`（新事件的无内容分支）
- Modify: `crates/nanobuild/src/tui/turn_status.rs:70-134`（Task 2 前先保持编译）
- Test: `crates/nanobuild-shell/tests/session_tui_events.rs`
- Test: `crates/nanobuild-shell/tests/turn_loop.rs`
- Test: `crates/nanobuild-shell/tests/rewind.rs`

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

`compact_chat` 外增加唯一的 lifecycle wrapper；manual compact 与 `process_conversation_turn` 的 threshold/overflow 两条自动 compact 路径都调用 wrapper。guard 的 `Drop` 兜住 supervisor abort/future drop，正常路径显式 drop 保证 finish 早于业务 oneshot：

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

pub(crate) async fn compact_with_events(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
) -> Result<CompactOutcome, ChatError> {
    let operation = SessionOperation::Compacting;
    let guard = SessionOperationGuard::start(ctx.events.clone(), operation);
    let result = compact_chat(ctx, cancel).await;
    drop(guard);
    result
}
```

- [ ] **Step 1: 写 manual compact 成功与取消的失败测试。** 在 `session_tui_events.rs` 复用现有 session helper，断言事件子序列严格为 `OperationStarted(Compacting)` → 业务事件 → `OperationFinished(Compacting)`，取消也恰好一对。
- [ ] **Step 2: 运行失败测试。** `cargo test -p nanobuild-shell --test session_tui_events operation_ -- --nocapture`；预期因缺少新 enum/variant 或事件而失败。
- [ ] **Step 3: 增加 operation 类型和 re-export。** 修改 `events.rs`、`session/mod.rs`、`lib.rs`，并在 `transcript.rs`/`turn_status.rs` 补齐新事件的临时无内容分支，使 workspace 在 Task 2 实现 reducer 前保持编译。
- [ ] **Step 4: 包装 compact 生命周期。** 在 `compact.rs` 保留纯业务 inner function并新增 `compact_with_events`；把 `actor.rs::run_manual_compact` 与 `turn.rs::process_conversation_turn` 的三处调用全部改为 wrapper。
- [ ] **Step 5: 运行 compact 定向测试。** `cargo test -p nanobuild-shell --test session_tui_events operation_ -- --nocapture` 和 `cargo test -p nanobuild-shell --test turn_loop compact -- --nocapture`；预期成功且原 compact 行为不变。
- [ ] **Step 6: 写 rewind 成功/失败生命周期测试。** 在 `rewind.rs` 覆盖成功事务；在 `session_tui_events.rs` 用无 rewind point 的 session 覆盖错误 report，二者都断言 started/finished 恰好一次。
- [ ] **Step 7: 在 actor 真正执行 rewind 的分支使用同一 guard。** guard 紧邻 `run_rewind` 前创建，await 后显式 drop 且早于 oneshot reply；拒绝 busy 的分支不创建 guard、不发 started。
- [ ] **Step 8: 运行 shell 回归。** `cargo test -p nanobuild-shell --test session_tui_events --test turn_loop --test rewind` 与 `cargo check --workspace --all-targets`。
- [ ] **Step 9: 提交。** `git add crates/nanobuild-shell/src/session/events.rs crates/nanobuild-shell/src/session/mod.rs crates/nanobuild-shell/src/lib.rs crates/nanobuild-shell/src/session/compact.rs crates/nanobuild-shell/src/session/actor.rs crates/nanobuild-shell/src/session/turn.rs crates/nanobuild-shell/tests/session_tui_events.rs crates/nanobuild-shell/tests/turn_loop.rs crates/nanobuild-shell/tests/rewind.rs crates/nanobuild/src/tui/transcript.rs crates/nanobuild/src/tui/turn_status.rs && git diff --cached --check && git commit -m "feat: expose session operation lifecycle"`

---

### Task 2: 将 operation 纳入分层 TurnStatus reducer

**Files:**
- Modify: `crates/nanobuild/src/session_ui.rs:38-46`
- Modify: `crates/nanobuild/src/tui/mod.rs:20-132`
- Modify: `crates/nanobuild/src/tui/turn_status.rs:15-334`
- Modify: `crates/nanobuild/src/tui/app.rs:611-745`
- Test: `crates/nanobuild/src/tui/turn_status.rs`
- Test: `crates/nanobuild/src/tui/app.rs`

**Interfaces:**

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
```

- [ ] **Step 1: 写 reducer 失败测试。** 在 `turn_status.rs` 增加 `operation_temporarily_masks_and_then_restores_activity`、`mismatched_or_duplicate_finish_is_noop`、`turn_end_keeps_ui_operation`、`permission_precedes_cancelling`。
- [ ] **Step 2: 运行 reducer 测试。** `cargo test -p nanobuild tui::turn_status::tests -- --nocapture`；预期新断言失败。
- [ ] **Step 3: 实现 shell/UI operation 分层字段。** `OperationStarted` 设置带 `started_at` 的 shell state；只有匹配 finish 才清除；`TurnEnded` 清 turn/activity/tools/permission/cancelling/shell，保留 UI operation。
- [ ] **Step 4: 固定状态优先级、颜色与计时。** 顺序改为 permission → cancelling → UI/shell operation → running tool → activity；Loading/Compacting 复用 `BRANCH`，Clearing 复用 `WRITING`，Rewinding 复用 `RETRYING`；右侧 elapsed 优先使用 `turn_started_at`，无 turn 才使用 operation/permission/cancelling 自身时间。
- [ ] **Step 5: 实现 cancellability 与窄屏降级。** `TurnStatus::line(now, width, used_tokens)` 用 `⇣{fmt_tokens}` 显示当前 context token，按 stop → token → elapsed 的次序删右侧片段；rewind/load/clear 不显示 `Ctrl+C stop`，turn 与 compact 显示，左侧 spinner 始终保留。
- [ ] **Step 6: 接入 view contract。** `NullView` 对新增方法做 no-op；`TuiView` 把 `set_ui_operation` 交给 reducer，把 toast/pending 暂存为字段，空闲且无 toast/cue/card 时保持状态区 0 高。
- [ ] **Step 7: 写画面失败测试。** 在 `app.rs` 增加 `compacting_status_keeps_context_and_stop_hint`、`rewind_status_omits_stop`、`narrow_status_drops_right_metadata_in_order`。
- [ ] **Step 8: 运行 TUI 状态回归。** `cargo test -p nanobuild tui::turn_status -- --nocapture`、`cargo test -p nanobuild tui::app::tests::active_turn_shows_status_above_input_and_idle_hides_it -- --nocapture` 和 `cargo check --workspace --all-targets`。
- [ ] **Step 9: 提交。** `git add crates/nanobuild/src/session_ui.rs crates/nanobuild/src/tui/mod.rs crates/nanobuild/src/tui/turn_status.rs crates/nanobuild/src/tui/app.rs && git diff --cached --check && git commit -m "feat: model layered TUI operation status"`

---

### Task 3: 用 future 状态机非阻塞替换 session

**Files:**
- Modify: `crates/nanobuild/src/session_ui.rs:328-817,857-1195`
- Modify: `crates/nanobuild/src/tui/app.rs:92-246,611-745`
- Test: `crates/nanobuild/src/session_ui.rs`
- Test: `crates/nanobuild/tests/session_ui.rs:447-578,855-1235`

**Interfaces:**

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

struct PreparedSession {
    handle: Option<SessionHandle>,
    events: Option<SessionEventReceiver>,
    items: Vec<ConversationItem>,
}
```

`PreparedSession`/future 内部使用未安装 handle guard；任何 drop/错误/提前返回都会向候选 handle 发送一次 `Shutdown`，`install()` 取走 handle 后 guard 失效。

- [ ] **Step 1: 写 phase 纯状态测试。** 覆盖 idle 直接 Creating、turn/compact 进入 Cancelling、rewind 进入 WaitingForOperation、重复 cancel ack/TurnEnded 不会创建两次。
- [ ] **Step 2: 运行 phase 测试。** `cargo test -p nanobuild session_ui::tests::session_replace -- --nocapture`；预期缺少状态机而失败。
- [ ] **Step 3: 引入 request/phase/guard。** 移除 Clear/Resume 对同步 `replace_session(...).await` 的依赖；保留 `AfterCancel::Exit`，replacement 使用独立 `Option<SessionReplacePhase>`。生产入口构造调用 `AgentHost::new_session_with_max_turns` 的 `SessionFactory`，私有 `run_session_loop_with_factory` 允许单元测试注入 latch factory。
- [ ] **Step 4: 增加 Creating future select branch。** future 内完成 `new_session_with_max_turns`、subscribe、`items()`；主 `tokio::select!` 继续处理 ask、session event、cancel ack、compact/rewind oneshot、input、terminal 和 tick。
- [ ] **Step 5: 实现成功/失败安装。** 成功先取得完整候选结果，再对旧 handle 发送一次 Shutdown、交换 handle/events、清 queue/ask/rx、回放 items、reset usage/header/cue；失败保留旧 handle/events 并清 operation/pending。actor exit、input/terminal source exit 与所有提前 return 也必须清 UI operation/pending；候选 guard 负责关闭未安装 actor。
- [ ] **Step 6: 实现输入保护。** replacement 三个 phase 都调用 `set_session_replace_pending(true)`；TUI 仍允许普通编辑键更新 draft/cursor，但 Enter 显示约 2 秒 `session operation in progress` 且不调用 `InputBox::submit`；注入的 `InputEvent::Line` 与第二个 `/resume`/`/clear` 也只提示且不能覆盖首个请求。
- [ ] **Step 7: 实现不可取消 rewind 的 Ctrl-C。** `rewind_rx.is_some()` 时调用 `view.toast("rewind cannot be stopped", Duration::from_secs(2))` 并返回，不创建 Cancel oneshot；load/clear Creating 时 Ctrl-C 同样不发送 cancel/stop 提示。
- [ ] **Step 8: 写集成失败测试。** 在 `crates/nanobuild/tests/session_ui.rs` 增加 `busy_resume_waits_for_cancel_ack_before_factory`、`resume_waits_for_rewind_without_cancel`、`replacement_future_keeps_terminal_and_tick_progressing`、`replacement_failure_keeps_old_session_alive`、`uninstalled_candidate_is_shutdown_on_input_exit`。
- [ ] **Step 9: 更新既有 latch。** 给 `RewindLatch` 增加 `cancel_count`，把旧 Ctrl-C/exit 断言改为不可取消合同；保留 compact 可取消断言。
- [ ] **Step 10: 运行 session UI 回归。** `cargo test -p nanobuild --test session_ui -- --nocapture`、`cargo test -p nanobuild session_ui::tests -- --nocapture` 与 `cargo check --workspace --all-targets`。
- [ ] **Step 11: 提交。** `git add crates/nanobuild/src/session_ui.rs crates/nanobuild/src/tui/app.rs crates/nanobuild/tests/session_ui.rs && git diff --cached --check && git commit -m "feat: make TUI session replacement nonblocking"`

---

### Task 4: 为 transcript 增加稳定 ID、Thought 正文和折叠状态

**Files:**
- Modify: `Cargo.toml:21-46`
- Modify: `Cargo.lock`（nanobuild package dependency list）
- Modify: `crates/nanobuild/Cargo.toml:12-36`
- Modify: `crates/nanobuild/src/tui/transcript.rs:1-430`
- Modify: `crates/nanobuild/src/tui/render.rs:95-214`
- Modify: `crates/nanobuild/src/tui/app.rs:40-51,386-461`
- Test: `crates/nanobuild/src/tui/transcript.rs:455-1192`
- Test: `crates/nanobuild/src/tui/render.rs:386-560`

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

- [ ] **Step 1: 写 Thought 失败测试。** 将现有 `reasoning_delta_inserts_live_thought_then_text_closes_it` 扩展为正文累加、live/completed 默认折叠、完成 header 精确 `◆ Thought: 3.2s`；增加回放 `ReasoningItem.text = Some/None/empty` 三种断言。
- [ ] **Step 2: 写 Tool/ID/revision 失败测试。** 覆盖 running/replay 默认展开、finish 保留用户折叠状态、并发同名 call ID 更新、replace 后 ID 不复用、fold/resize 等非内容操作不 bump revision。
- [ ] **Step 3: 运行 transcript 测试。** `cargo test -p nanobuild tui::transcript::tests -- --nocapture`；预期新字段和行为未实现而失败。
- [ ] **Step 4: 集中创建条目。** 增加 `alloc_id`/`push_entry`/`bump_revision` helper，所有 echo/system/replay/event 路径通过 helper；`replace_items` 构造新列表且只保证 revision 单调，不重置 `next_entry_id`。
- [ ] **Step 5: 保存 reasoning 正文。** `ReasoningDelta { text }` 追加到同一个 live Thought；`finish_thought` 只更新 live/duration，不覆盖用户已选的 `collapsed`。
- [ ] **Step 6: 增加 grapheme 依赖并维护 Tool output 绝对 offset。** 根 workspace 增加 `unicode-segmentation = "1.13"`，nanobuild crate 使用 workspace 依赖并更新 lock 中 nanobuild 的直接依赖列表；`append_capped_output` 返回淘汰的规范化 UTF-8 字节数，并在 grapheme 边界推进 `output_base_offset`；`ToolFinished` 仍严格按 call ID，找不到条目继续 no-op。
- [ ] **Step 7: 增加交互查询 API。** 实现 `entry(id)`、`entry_index(id)`、`interactive_ids()`、`set_collapsed(id, bool)`、`toggle_collapsed(id)`；这些方法不 bump revision。
- [ ] **Step 8: 做最小渲染迁移。** 更新 enum pattern，collapsed 只画 header；Thought 展开后显示正文或暗色 `Thought details unavailable`；Tool running 仍最多显示最近 8 个可视行。
- [ ] **Step 9: 运行 transcript/render 回归。** `cargo test -p nanobuild tui::transcript::tests -- --nocapture`、`cargo test -p nanobuild tui::render::tests -- --nocapture` 与 `cargo check --workspace --all-targets`。
- [ ] **Step 10: 提交。** `git add Cargo.toml Cargo.lock crates/nanobuild/Cargo.toml crates/nanobuild/src/tui/transcript.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/app.rs && git diff --cached --check && git commit -m "feat: make transcript blocks interactive"`

---

### Task 5: 保留 Markdown 混合样式并按 grapheme 折行

**Files:**
- Modify: `crates/nanobuild/src/tui/markdown.rs:1-211`
- Modify: `crates/nanobuild/src/tui/wrap.rs:1-142`
- Modify: `crates/nanobuild/src/tui/render.rs:1-340`
- Modify: `crates/nanobuild/src/tui/app.rs:830-982`
- Test: `crates/nanobuild/src/tui/{markdown,wrap,render,app}.rs`

**Interfaces:**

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
```

- [ ] **Step 1: 写 parser 失败测试。** 覆盖 `plain **bold** and \`code\``、`[label](url)`、heading link、`**[label](url)**`、未闭合 inline/fence；断言只有 Link role，且 delimiter/URL 不显示但正文 source range 指向原始 UTF-8 byte。
- [ ] **Step 2: 运行 parser 测试。** `cargo test -p nanobuild tui::markdown::tests -- --nocapture`；预期旧互斥 `Mark` 无法保留组合样式。
- [ ] **Step 3: 实现带 inherited modifiers 的浅 parser。** heading 传入 bold base；bold/italic 递归解析内部内容；link 把 Link role 应用于每个可见 label span并保留其中的 bold/italic；inline code/fence 不继续解析。link URL 保持隐藏但 label 保留原始 source range；未闭合 inline/fence 连同 marker 退化为 Plain，fenced code line 保留全部内部空格和缩进。
- [ ] **Step 4: 写 grapheme wrap 失败测试。** 覆盖 CJK、`👨‍👩‍👧‍👦`、旗帜、肤色修饰符、组合字符、跨 span 空格断行以及单 grapheme 宽于 width 的终止性。
- [ ] **Step 5: 实现 `wrap_spans`。** 使用 Task 4 已引入的 `unicode-segmentation`、`UnicodeSegmentation::grapheme_indices(true)` 与 `UnicodeWidthStr`，每次循环至少消费一个完整 grapheme，切片同步调整 source range。
- [ ] **Step 6: 把 renderer 改为 rich spans。** `painted_assistant` 不再 join span；line style 和 span style 按“行 base → role color → modifiers”合成；只有 `SpanRole::Link` 添加 underline，InlineCode/CodeBlock 无 underline。
- [ ] **Step 7: 保留时间戳隔离。** timestamp 只在第一条可视行追加为独立 ratatui span，不能继承前一个 Markdown span 的 bold/italic/underline。
- [ ] **Step 8: 写 TestBackend 画面测试。** 更新 `assistant_markdown_marks_are_visible`，新增 `mixed_markdown_preserves_styles_on_one_row`、`only_links_are_underlined`、`styled_spans_survive_wrapping`。
- [ ] **Step 9: 运行 Markdown 回归。** `cargo test -p nanobuild tui::markdown::tests -- --nocapture`、`cargo test -p nanobuild tui::wrap::tests -- --nocapture`、`cargo test -p nanobuild tui::render::tests -- --nocapture`、`cargo test -p nanobuild tui::app::tests::mixed_markdown_preserves_styles_on_one_row -- --nocapture` 与 `cargo check --workspace --all-targets`。
- [ ] **Step 10: 提交。** `git add crates/nanobuild/src/tui/markdown.rs crates/nanobuild/src/tui/wrap.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/app.rs && git diff --cached --check && git commit -m "fix: preserve mixed Markdown styles in TUI"`

---

### Task 6: 建立语义 scrollback 缓存、离底提示和长会话导航

**Files:**
- Create: `crates/nanobuild/src/tui/scrollback.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs:1-20`
- Modify: `crates/nanobuild/src/tui/render.rs:10-14,95-278`
- Modify: `crates/nanobuild/src/tui/app.rs:40-51,92-119,193-562,611-745`
- Test: `crates/nanobuild/src/tui/scrollback.rs`
- Test: `crates/nanobuild/src/tui/app.rs`

**Interfaces:**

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

- [ ] **Step 1: 写缓存/anchor 失败测试。** 覆盖 offset→anchor→offset roundtrip、resize 重排保持 source position、Thought 折叠回 Header、Tool 前缀淘汰回 `output_base_offset`、删除条目选择最近存活项。
- [ ] **Step 2: 运行 scrollback 测试。** `cargo test -p nanobuild tui::scrollback::tests -- --nocapture`；预期模块尚不存在。
- [ ] **Step 3: 实现累计行缓存。** 给 `PaintedLine` 增加 `anchor: AnchorPoint`；每个 cached entry 保存 `start_line` 和每行 anchor；`visible_lines` 用 `partition_point` 找首 entry 后只遍历 viewport，块/回合跳转直接查累计起始行。
- [ ] **Step 4: 在 app 中维护语义 anchor。** `follow == false` 时保存 viewport 第一行 anchor；content/fold/resize 后刷新缓存并 resolve/clamp；session replace/clear/rewind 明确回到底部并清 anchor/selection。
- [ ] **Step 5: 写 cue revision 失败测试。** 覆盖离底后 Assistant/Thought/Tool delta 设置 cue，resize/fold 不设置，End/G/echo user/replace 清除，card 隐藏 cue 但不清状态。
- [ ] **Step 6: 实现 new-output 状态。** 离底记录 `seen_revision`；`transcript.content_revision() > seen_revision` 时设置 `new_output`；正常高度用独立一行画 `↓ New output · End to follow`，与 active status 同时存在。
- [ ] **Step 7: 实现键盘焦点与导航。** Input Esc 先关 slash，否则进入 Scrollback 并选 viewport 最靠下的 Tool/Thought；Scrollback 的 j/k/Up/Down、Enter/Left/Right、PageUp/PageDown、Home/g、End/G、`[`/`]` 按 spec 分派，Esc 返回 Input 且 draft/cursor 不变。
- [ ] **Step 8: 实现鼠标命中。** 每帧重建可见 Tool/Thought header rect；header 左键选择并 toggle，正文行通过 cache 映射只选择；无 card 时滚轮始终滚 transcript 并关闭 follow。
- [ ] **Step 9: 限制 animation 扫描。** `tool_animation_active` 只检查 viewport 对应 cached entries，offscreen running tool 不触发工具 header 动画帧；status spinner 仍按自身 reducer 驱动。
- [ ] **Step 10: 运行导航回归。** `cargo test -p nanobuild tui::scrollback::tests -- --nocapture`、`cargo test -p nanobuild tui::app::tests -- --nocapture` 与 `cargo check --workspace --all-targets`。
- [ ] **Step 11: 提交。** `git add crates/nanobuild/src/tui/scrollback.rs crates/nanobuild/src/tui/mod.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/app.rs && git diff --cached --check && git commit -m "feat: add semantic TUI scrollback navigation"`

---

### Task 7: 异步复制 Tool/Thought

**Files:**
- Create: `crates/nanobuild/src/tui/clipboard.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs:1-20`
- Modify: `crates/nanobuild/src/tui/transcript.rs`
- Modify: `crates/nanobuild/src/tui/render.rs`
- Modify: `crates/nanobuild/src/tui/app.rs:92-246,463-540,611-745`
- Test: `crates/nanobuild/src/tui/clipboard.rs`
- Test: `crates/nanobuild/src/tui/app.rs`

**Interfaces:**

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

- [ ] **Step 1: 写复制 payload 失败测试。** Thought 只返回原始 reasoning；Tool 返回友好 label/summary 加完整有界 preview；`output_truncated` 末尾追加 `[output truncated]`；Thought `text=None` 返回 unavailable 而不生成请求。
- [ ] **Step 2: 运行 payload 测试。** `cargo test -p nanobuild tui::transcript::tests::copy_ -- --nocapture`；预期复制 API 不存在。
- [ ] **Step 3: 实现 production clipboard。** macOS 只尝试 `pbcopy`；Linux 依次 `wl-copy`、`xclip -selection clipboard`、`xsel --clipboard --input`。子进程 stdin 写文本并启用 kill-on-drop；错误文本不进入 transcript。
- [ ] **Step 4: 写 worker 失败测试并统一超时。** TUI worker 用 `tokio::time::timeout(Duration::from_secs(1), clipboard.set_text(...))` 包住所有 backend；注入 memory clipboard、立即失败 clipboard、延迟超过 1 秒的 fake，断言 terminal handler 立即返回，结果仅由 channel/tick 收口，超时 future 被 drop 后按失败结束。
- [ ] **Step 5: 接入 `y`。** Scrollback focus 下对 selected Tool/Thought 生成 payload并 `tokio::spawn`；禁止在 `handle_crossterm` 内 await。worker result channel 晚到时只更新 toast，不恢复旧 selection。
- [ ] **Step 6: 实现 toast 时长。** success：约 1.5 秒 `Copied thought`/`Copied tool output`；failure：约 2 秒 `Clipboard unavailable`；无明文 Thought：约 2 秒 `Thought details unavailable` 且 fake clipboard 调用计数保持 0。
- [ ] **Step 7: 运行复制回归。** `cargo test -p nanobuild tui::clipboard::tests -- --nocapture`、`cargo test -p nanobuild tui::app::tests::copy_ -- --nocapture` 与 `cargo check --workspace --all-targets`。
- [ ] **Step 8: 提交。** `git add crates/nanobuild/src/tui/clipboard.rs crates/nanobuild/src/tui/mod.rs crates/nanobuild/src/tui/transcript.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/app.rs && git diff --cached --check && git commit -m "feat: copy TUI tool and thought blocks"`

---

### Task 8: 将权限与斜杠界面改为独立卡片

**Files:**
- Create: `crates/nanobuild/src/tui/card.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs:1-20`
- Modify: `crates/nanobuild/src/tui/input_box.rs`
- Modify: `crates/nanobuild/src/tui/render.rs:152-180`
- Modify: `crates/nanobuild/src/tui/app.rs:92-384,463-611,648-675,813-829`
- Test: `crates/nanobuild/src/tui/card.rs`
- Test: `crates/nanobuild/src/tui/input_box.rs`
- Test: `crates/nanobuild/src/tui/app.rs`

**Interfaces:**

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

- [ ] **Step 1: 写 card 几何失败测试。** 在 `card.rs` 覆盖 body 最多 8 行、header/footer 固定、PageUp/PageDown clamp、窄 footer 三档、所有 constraint 总高不超过 area。
- [ ] **Step 2: 运行 card 测试。** `cargo test -p nanobuild tui::card::tests -- --nocapture`；预期模块尚不存在。
- [ ] **Step 3: 实现共用几何，不合并业务状态。** `CardLayout` 只计算/渲染边框、wrap、body viewport、footer 和 hit rect；permission scroll 与 slash selection 仍由各自 state 持有并独立清理。
- [ ] **Step 4: 接入权限卡。** `set_permission_ask` 保存原始 tool name + 完整 summary，画面用现有 `tool_label` 转成友好 label，同时继续把 summary 留在 Tool transcript 审计条目；title 正常为 `Permission required`，tiny 宽度为 `Permission`；body 可滚 0..8 行，footer 永远保留；打开权限卡时隐藏 slash card，权限结束时 body scroll 清零；y/a/n 直接提交，Enter/普通字符/paste 被消费。
- [ ] **Step 5: 接入斜杠卡。** 继续使用 `slash_matches` 与现有命令集合；最多 8 行，Up/Down 选择、Tab 补全、Enter 提交、Esc 保留 buffer；窄屏先隐藏说明；滚轮移动选择，点击只选择不执行。
- [ ] **Step 6: 固定事件路由。** 每个事件只允许一层消费：Ctrl-C/Ctrl-D → permission（现有 rewind confirmation 保持其当前 y/n 合同）→ slash → active Focus；卡片打开时其滚轮/Page/点击不得落到 transcript/input，无卡片滚轮归 transcript。
- [ ] **Step 7: 实现 tiny modes。** `20x6` permission 独占 terminal，保留 title/tool/一行 summary/不超过两行 action；`20x6` slash 保留一条 selected command + 3 行 input；无 card 保留 3 行 input + 1 行 transcript。更低 permission 高度按 body→tool label 降级，title/action 最后保留。
- [ ] **Step 8: 写 TestBackend 画面测试。** 增加 `permission_card_keeps_footer_while_body_scrolls`、`slash_card_click_selects_without_executing`、`event_is_consumed_by_highest_priority_layer`，以及 `20x6` 三模式、`40x10`、`80x24` 布局断言。
- [ ] **Step 9: 运行卡片回归。** `cargo test -p nanobuild tui::card::tests -- --nocapture`、`cargo test -p nanobuild tui::input_box::tests -- --nocapture`、`cargo test -p nanobuild tui::app::tests -- --nocapture` 与 `cargo check --workspace --all-targets`。
- [ ] **Step 10: 提交。** `git add crates/nanobuild/src/tui/card.rs crates/nanobuild/src/tui/mod.rs crates/nanobuild/src/tui/input_box.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/app.rs && git diff --cached --check && git commit -m "feat: render TUI interactions as cards"`

---

### Task 9: 锁定五项能力的组合行为

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs`（仅测试模块和组合缺陷）
- Modify: `crates/nanobuild/src/tui/turn_status.rs`（仅测试和组合缺陷）
- Modify: `crates/nanobuild/tests/session_ui.rs`（端到端编排回归）
- Modify: `crates/nanobuild-shell/tests/session_tui_events.rs`（生命周期组合回归）

- [ ] **Step 1: 写状态+cue+card 组合画面测试。** 在 `80x24` 同时制造 running turn、离底新输出与 slash/permission card；断言 card 打开时 cue 暂时隐藏、card 关闭后 status 与 cue 分占两行同时可见。
- [ ] **Step 2: 写 replace+selection+clipboard 组合测试。** 选中旧 Tool、启动异步 copy、执行 `replace_items`；断言 selection/hit rect/anchor 清理，晚到 copy result 只显示 toast。
- [ ] **Step 3: 写 operation+fold 组合测试。** 展开 live Thought、进入 compact、finish compact 后恢复 Thinking/Responding；Tool 完成不改变用户折叠选择，TurnEnded 不清 UI Creating operation。
- [ ] **Step 4: 写窄屏 rich Markdown 回归。** `40x10` 和 `20x6` 分别渲染 link/code/bold/CJK/emoji；断言无 panic、无横向溢出、code 无 underline、必要操作行可见。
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
- [ ] **Step 6: 做残留扫描。** 运行 `rg -n "Thought for|overlay_lines|Mark::Code|flat_map\(\|entry\| entry\.lines|replace_session\(.*await" crates/nanobuild crates/nanobuild-shell`；每个命中必须是测试夹具、兼容 helper 或已确认不再位于旧执行路径。
- [ ] **Step 7: 审核提交边界。** 从 `git log --oneline -12` 取得本次新增提交，对每个 SHA 运行 `git show --stat --oneline SHA` 和 `git show --check SHA`，确认没有 spec/plan 外文件、调试输出、未跟踪产物或未声明依赖。
- [ ] **Step 8: 汇报。** 给出各提交 SHA、五项能力的验证证据、完整命令结果和仍明确排除的 fullscreen viewer；只有所有门槛通过才声明完成。
