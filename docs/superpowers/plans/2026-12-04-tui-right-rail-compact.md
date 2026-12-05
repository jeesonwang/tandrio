# Compact TUI Right Rail Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 右栏采用单行图标和名称；Subagents、Background Tasks 默认展开活动项，支持原地 See all/See less、独立折叠和长列表滚动。

**Architecture:** 将活动行投影、过滤/折叠状态与视口规划提取为纯逻辑。TUI 统一消费结构化布局来绘制和生成命中区域；后台任务元数据在 session_ui 内异步查询并按会话绑定代次隔离，复用现有 SessionHandle 查询，不增加执行或停止入口。

**Tech Stack:** Rust 1.88.0、Ratatui 0.29、Crossterm 0.28、Tokio，现有 tools::AgentSnapshot / TaskRecordSnapshot。

**Spec:** `docs/superpowers/specs/2026-12-04-tui-right-rail-compact-design.md`（用户已确认）。实施前同时阅读该稿，不使用浏览器前两版已被替换的行为。

## Global Constraints

- 总宽 30 列、内容 27 列；保留主栏最小 44 列、Tiny 降级与阅读锚点。
- 产品文案保持英文：`Subagents`、`Background Tasks`、`See all`、`See less`。
- 标题数字是总条目数；默认过滤活动项不改变总数。Subagents 排除根，按规范路径去重，一个代理多轮仍算一个身份。
- 默认只显示活动项；See all 包含终态和卸载记录；无活动时保留折叠标题。显式 See all、手动折叠不能被周期性刷新覆盖。
- 后台任务范围是当前绑定会话自身，不改 `/tasks` 的树级 owner 路由；元数据查询不读日志、不发信号。
- 不改父 scrollback、等待行、`/agents`、子记录、权限卡或执行生命周期；Todo/Changes 不做视觉改造。
- 不新增依赖，不运行 release 构建、不清空 target、不新设 CARGO_TARGET_DIR；Cargo 前台串行，TUI 和会话回归测试使用 `--lib`。
- 当前工作区在 main 且有用户未跟踪文档。执行时先使用 worktree 技能隔离；仅将本 spec/plan 作为明确输入，不搬动其他未跟踪文件。未经用户要求不提交、推送或清理文件。

## Review Focus

1. 根会话 A→B→A 或同一绑定内刷新失效时的迟到元数据，不能写回新绑定或覆盖更晚终态（Task 2）。
2. 收尾中的后台任务、任务查询超时/失败，不能伪造 completed、零总数或阻塞输入（Task 2）。
3. 鼠标按下后缩放、弹层出现、行移动或绘制失败，含下一成功帧之前释放的窗口，不能触发另一控件、选择父正文或回答权限卡（Task 4）。
4. 23 个历史代理、32 个活动任务及多字节名称在矮窗口中，全部列表仍可滚动且标题、切换入口可达（Task 3/4）。
5. 所有条目为终态、分组折叠或右栏不可见时不能持续动画/快速重试；隐藏期间保留元数据失效标记，再次可见时合并刷新，活动元数据变动仍能更新 UI（Task 2/3）。

---

## 文件与职责

| 文件 | 动作与职责 |
| --- | --- |
| `crates/tandrio/src/tui/rail/activity.rs` | 新建：行投影、双视图状态及分组视口纯逻辑，自带单测 |
| `crates/tandrio/src/tui/rail.rs` | 接入结构化活动分组，保留 Todo/Changes 规划，替换旧三行格式 |
| `crates/tandrio/src/tui/app/activity_rail.rs` | 新建：活动分组的绘制/命中、滚动与点击辅助方法 |
| `crates/tandrio/src/tui/app.rs` | 注册模块；持有分组状态、任务元数据及控件几何/按压状态 |
| `crates/tandrio/src/tui/app/{frame,frame_commit,mouse,terminal_event,session_view}.rs` | 接入布局、成功帧命中提交、事件分发、缩放时手势失效、重置与可见图标动画 |
| `crates/tandrio/src/ui/session_view.rs` | 默认 no-op 任务元数据回调，其他 UI 不被迫实现侧栏 |
| `crates/tandrio/src/session_ui/rail_tasks.rs` | 新建：当前会话任务历史查询、缓存、失效与迟到响应隔离 |
| `crates/tandrio/src/session_ui/{mod,runtime,event_loop,session_ops}.rs` | 注册/持有刷新器，接入绑定、生命周期和异步响应 |
| `crates/tandrio/src/tui/app/tests/rail_compact.rs` | 新建：固定缓冲区、交互、长列表和缩放回归 |
| `crates/tandrio/src/tui/app/tests/rail.rs` | 注册 compact 子模块；更新被新合同替代的旧断言，保留其余回归 |
| `crates/tandrio/src/session_ui_tests.rs` | 元数据与会话切换集成覆盖 |

说明：目前 `rail.rs` 返回 `Vec<String>`，`mouse.rs` 将右栏手势全部吞掉，frame 中绘制、区块高度与命中之间没有活动分组语义；不能只替换显示字符串。后台 `RunningTaskSnapshot` 只有 ID 和 command，不能表示全部任务总数。

## Task 1: 活动行模型与独立分组状态

**Files:** Create `crates/tandrio/src/tui/rail/activity.rs`; Modify `crates/tandrio/src/tui/rail.rs`（注册子模块）。

**Interfaces:**
- `RailGroupKind::{Subagents, BackgroundTasks}`，`RailFilter::{Active, All}`。
- `RailItemState::{Pending, Running, Draining, Completed, Errored, Interrupted, Shutdown, Unknown}`。
- `RailActivityRow { key: String, label: String, state: RailItemState }`，`is_active(&self) -> bool`。
- `RailGroupState { filter: RailFilter, expanded_override: Option<bool>, scroll: usize }`；`Default` 为 Active/None/0。
- `expanded(&self, has_active: bool) -> bool`、`toggle_expanded(&mut self, has_active: bool)`、`toggle_filter(&mut self, has_active: bool)`、`scroll_by(&mut self, delta: i32, rows: usize, viewport: usize)`。
- `subagent_rows(snaps: &[tools::AgentSnapshot]) -> Vec<RailActivityRow>`、`background_task_rows(tasks: &[tools::TaskRecordSnapshot]) -> Vec<RailActivityRow>`。

- [x] **Step 1: 在 activity.rs 写失败单测。** 测试名以 `rail_activity_` 开头；每条测试只固定一组行为：
  - 三个代理中一个 Running、一个 Completed、一个 unloaded Interrupted：投影总数 3、活动数 1；根不计入；多轮同身份不增加计数。
  - Pending/Running 是活动，其他四态不是；任务 Starting/Running/Draining 是活动，Terminal 不是；Exited(0) 成功、非零/超时/WaitError 错误、停止/重启中断、SessionClosed 关闭、未知原因保持 Unknown。
  - `expanded(true)` 默认 true、`expanded(false)` 默认 false；All 模式无活动仍展开；手动折叠在状态刷新后仍生效；See less 清除临时展开并在无活动时折叠。
  - 两个 RailGroupState 相互独立；切过滤重置 scroll，滚动上下界正确。
  - 名称 task_line→task_name→规范路径；只取第一行、清理控制字符。条目去重与路径排序稳定。

  核心状态测试直接使用生产接口，不做整套 UI mock：
  ```rust
  #[test]
  fn rail_activity_all_and_manual_collapse_are_independent() {
      let mut agents = RailGroupState::default();
      let tasks = RailGroupState::default();
      assert!(agents.expanded(true));
      assert!(!agents.expanded(false));
      agents.toggle_filter(true);
      assert_eq!(agents.filter, RailFilter::All);
      assert!(agents.expanded(false));
      assert_eq!(tasks.filter, RailFilter::Active);
      agents.toggle_expanded(false);
      assert!(!agents.expanded(true));
      agents.toggle_filter(false);
      assert_eq!(agents.filter, RailFilter::Active);
      assert!(!agents.expanded(false));
  }
  ```

- [x] **Step 2: 运行失败测试。
  Run: `cargo +1.88.0 test -p tandrio --lib rail_activity_ -- --nocapture`
  Expected: 新类型/行为尚未实现导致失败，不能用零匹配作为红灯。

- [x] **Step 3: 实现以上接口。** `expanded_override` 仅保存用户明确操作；默认展开由活动数或 All 模式推导，不在每个快照重建状态。投影不包含截断后的显示行，显示宽度由最终布局处理；key 保留稳定身份。复用既有 sanitize_display_text。

- [x] **Step 4: 重跑测试并检查每个命名用例实际运行且通过。** 不改父 transcript 或模型工具状态词。

- [x] **Step 5: 检查本任务 diff，记录验证结果。** 不自动提交。

## Task 2: 当前会话全部后台任务元数据

**Files:** Create `crates/tandrio/src/session_ui/rail_tasks.rs`; Modify `session_ui/{mod,runtime,event_loop,session_ops}.rs`, `ui/{mod,session_view}.rs`, `tui/app/session_view.rs`, `tui/app.rs`; Test 新模块单测和 `session_ui_tests.rs`。

**Interfaces:**
- 在 UI 边界定义 `RailTaskLoadState::{Loading, Ready, Failed}` 与 `RailTaskSnapshot { session_id: String, binding_generation: u64, refresh_version: u64, state: RailTaskLoadState, records: Option<Vec<tools::TaskRecordSnapshot>> }`。
- UI 边界类型放在 `ui/session_view.rs` 并由 `ui/mod.rs` re-export。`SessionView::bind_rail_tasks(&mut self, session_id: &str, binding_generation: u64)`、`set_rail_task_snapshot(&mut self, snapshot: &RailTaskSnapshot)` 默认空实现；前者先建立绑定，后者只接受当前绑定的代次。
- `SessionView::take_rail_task_refresh_request(&mut self) -> bool` 默认 false；TuiView 在用户打开后台任务全部视图时置位，event_loop 消费一次并合并刷新，不改 InputEvent 或 `/tasks` 路由。
- `SessionView::rail_task_metadata_demand(&self) -> bool` 默认 false；TuiView 仅在成功帧中 Background Tasks 分组展开且实际可见、未被覆盖层遮挡时返回 true；未知总数的加载/错误分组同样参与判定，不能依赖已有 records。尺寸/覆盖层变化后、下一成功帧前保守返回 false。此信号只控制定时失败重试与恢复可见后的补刷，不控制初次绑定或生命周期触发的一次性查询，也不以 `needs_running_task_poll()` 代替。
- 新建默认可构造的 `RailTaskRefresh`：`bind(&mut self, session_id: &str) -> u64`（返回新绑定代次）、`set_demand(&mut self, demanded: bool)`、`invalidate(&mut self)`、`request(&mut self, handle: &shell::SessionHandle)`、`async fn recv(&mut self) -> Option<RailTaskReceipt>`、`accept(&mut self, receipt: RailTaskReceipt) -> Option<RailTaskSnapshot>`。
- `RailTaskReceipt { session_id: String, binding_generation: u64, refresh_version: u64, result: Result<Vec<tools::TaskRecordSnapshot>, String> }`。刷新器拥有单一在途任务与容量 1 的有界结果通道；等待 recv 必须取消安全。
- 刷新器自己的查询上限固定 5 秒（包住 list_tasks；handle 若更早返回则直接处理）。初次绑定、生命周期/轻量集合变化或用户请求各触发一次性刷新，在途时合并；只有 demand=true 且仍有活动任务时才允许定时失败重试，间隔至少 1 秒。纯历史失败不自动循环重试；隐藏/折叠时暂停定时重试并保留缓存、失效标记和重试截止时间，已有在途查询可完成但不得自续。demand 从 false→true 且缓存失效/失败时合并补刷一次，遵守失败重试间隔；成功且未失效的数据不因可见性变化重查。测试构造器允许注入更短超时和重试截止时钟。

- [x] **Step 1: 写失败单测 `rail_task_history_` 和集成测试。**
  - 查询恢复后有三个保留任务、仅一个活动，snapshot 返回 3 条；后台任务属于根会话自身，不调用 list_tree_tasks 或查询日志。
  - 慢查询期间根输入/取消事件可正常处理；普通查询超时变 Failed，不伪造 Ready([])。加载时有活动轻量快照，仍可显示活动摘要，总数未知时不冒充活动数。
  - A→B→A：旧 A 结果被 binding_generation 拒绝；当前绑定内发生 TaskCompleted 后，较早请求的结果被 refresh_version 拒绝并合并触发一次新查询。
  - 在途查询期间多次失效只合并一次后续刷新；查询失败不忙循环，已知数据可保留并标记异常；停止/关闭中止在途查询。
  - Draining 保持活动，直到权威终态；根模型空闲时 TaskCompleted 仍更新侧栏数据。
  - 用可控时钟覆盖“仍有活动 + 查询持续失败”：展开可见时重试至少间隔 1 秒；变窄隐藏、折叠及覆盖层遮挡分别跨过多个重试周期，除已有在途查询外不新增定时查询，缓存和失效标记保留。再次可见时多次需求通知只合并补刷一次；未失效的成功缓存不补刷；纯历史失败无自动重试。以上用例均验证根输入仍可处理。

  绑定代次的纯状态回归（fixture 不发真实模型请求）：
  ```rust
  #[test]
  fn rail_task_history_rejects_old_a_after_a_b_a() {
      let mut refresh = RailTaskRefresh::default();
      let old_a = refresh.bind("A");
      refresh.bind("B");
      let new_a = refresh.bind("A");
      assert_ne!(old_a, new_a);
      let reply = RailTaskReceipt {
          session_id: "A".into(),
          binding_generation: old_a,
          refresh_version: 0,
          result: Ok(vec![]),
      };
      assert!(refresh.accept(reply).is_none());
  }
  ```

- [x] **Step 2: 运行新增测试确认红灯。**
  Run: `cargo +1.88.0 test -p tandrio --lib rail_task_history_ -- --nocapture`
  Expected: 新刷新器/回调尚未实现而失败。

- [x] **Step 3: 实现刷新器和绑定回调。** 在受控 Tokio 任务中调用既有 `pub async fn SessionHandle::list_tasks(&self) -> Result<Vec<tools::TaskRecordSnapshot>, String>` 并包住上述查询 deadline，不在输入处理/绘制路径直接 await。
  - `event_loop.rs` 初始绑定后的 publish_running_tasks（当前约 365–370 行）以及 `session_ops.rs::install_prepared_session`（约 404–470 行）：先 bind 刷新器和 view，再请求一次完整快照；`apply_replaced_session_to_view` 同时清空旧数据。
  - 仅直接属于当前根会话的 TaskStarted/TaskCompleted、轻量活动集合变化、take_rail_task_refresh_request 返回 true 才使本缓存失效；需求恢复只消费已有失效/失败状态，不增加 refresh_version。不要照搬 apply_task_lifecycle_event 中包含子代理镜像的树级判定；既有树 `/tasks` 刷新路径保留。
  - 在 event_loop 现有 ticks 分支（约 994–997 行）检测轻量集合变化/消费请求，并增加独立结果分支；终端事件及 tick 更新 view 后读取 rail_task_metadata_demand 并传给 set_demand，保证展开、缩放和覆盖层变化及时生效。有在途查询或符合需求条件的到期重试时也必须能调度，不依赖根模型推进；demand=false 时不能仅因待重试而保持快速 ticks。空闲且无待办时不周期请求完整历史。
  - 先比较 session_id + binding_generation + refresh_version，再发布结果；多次失效合并为一次后续请求。原有 set_running_tasks 保留为加载/失败降级输入，不将活动数冒充总数。
  - 参考 `session_ui_tests.rs:9220-9381` 的 fake SessionCommand::ListTasks 回执构造；保留 `:10054-10151` 的子代理事件仍刷新树 overlay 的原回归语义。

- [x] **Step 4: 接入加载/错误和重置。** `records=None` 表示总数未知：标题不写假数字，显示 `Loading tasks…` / `Tasks unavailable`；有上次成功记录可带异常状态保留。TuiView reset_for_session 清除旧元数据、分组状态及需求信号；离开旧运行时时取消在途刷新。确保无关/子会话事件不能覆盖根会话历史。

- [x] **Step 5: 重跑新测试与现有生命周期测试。**
  Run: `cargo +1.88.0 test -p tandrio --lib rail_task_history_ -- --nocapture`
  Run: `cargo +1.88.0 test -p tandrio --lib apply_task_lifecycle_event -- --nocapture`
  Expected: 命名测试均运行并通过；原 `/tasks` owner 路由不变。检查 diff 并记录结果，不自动提交。

## Task 3: 单行布局、分组视口、绘制与动画

**Files:** Create `crates/tandrio/src/tui/app/activity_rail.rs`, `tui/app/tests/rail_compact.rs`; Modify `tui/rail.rs`, `tui/app.rs`, `tui/app/{frame,frame_commit,session_view}.rs`, `tui/app/tests/rail.rs`。

**Interfaces:**
- Task 1 的行和分组状态 + Task 2 的任务数据是唯一输入；TuiView 持有两个独立 RailGroupState。
- 在 activity.rs 增加 `RailActivityGroupPlan`：kind、total（未知可为空）、filter、expanded、逻辑行、可见范围、标题/列表/链接布局，不在 frame.rs 再算一遍行高。
- `RailControl::{ToggleGroup(RailGroupKind), ToggleFilter(RailGroupKind)}`，与 RailGroupKind 一起派生 Clone/Copy/PartialEq/Eq。
- `RailActivityPaint { lines: Vec<ratatui::text::Line<'static>>, controls: Vec<(RailControl, ratatui::layout::Rect)>, lists: Vec<(RailGroupKind, ratatui::layout::Rect)>, running_cells: Vec<ratatui::layout::Position> }`；FrameGeometry 对应新增 `rail_controls`、`rail_lists` 和几何代次。
- `paint_activity_group(plan: &RailActivityGroupPlan, area: Rect, tick: u64, theme: ThemePreference) -> RailActivityPaint`。规划时固定最终区域，再由同一份结果产生绘制和命中。

- [x] **Step 1: 写失败渲染测试 `rail_compact_`。** 在 rail.rs 注册 `#[path = "rail_compact.rs"] mod compact;`。
  - 3 个代理仅 1 个活动：标题 `Subagents 3`，默认只有该名称和 See all；初始化/运行图标不同。Ready 的后台任务同样测试，不再出现 `Running 1` 或 Run 前缀。
  - 每行图标+名称，任务完成后默认视图移除；全部视图保留并更新图标；终态集合默认只有折叠标题。两个分组空历史才隐藏。
  - See all 规划 23 个历史代理和 32 个活动任务，逻辑条目不被截断；视口有界且标题/切换链接都在区域内。
  - 在宽度 76/77/78/80/120，高度 4/8/16/24/40 及 Tiny 模式下：满足显示条件时 30/27 列、主栏至少 44 列；条件不满足走原降级，不越界。历史数量本身不能导致关闭整个分组。
  - Unicode、空名和控制字符不溢出；计数和箭头占预算；Todo/Changes 和页脚布局不变。

- [x] **Step 2: 运行新用例确认红灯。**
  Run: `cargo +1.88.0 test -p tandrio --lib rail_compact_ -- --nocapture`
  Expected: 当前三行/活动计数/无历史折叠的行为不能满足新断言。

- [x] **Step 3: 实现结构化分组及有界布局。** 保持 Subagents、Todo、Changes、Background Tasks 的既有顺序。分组分别预留标题与切换行，再分配列表视口；长历史不作为无限期望高度。在正常模式可容纳的范围内优先收缩活动列表视口，不沿用“任务行太多直接 drop 整个 Running”来处理 See all；极端尺寸仍保留 Tiny/全宽降级。滚动位置按最终视口夹紧，Todo 的区域由同一布局产物导出。

- [x] **Step 4: 接入成功帧几何与动画。** 将 controls/lists/running_cells 及元数据需求可见性纳入 FrameCommit，draw 成功后才替换可点击区域与可见性；失败帧保留上次有效几何，但立即取消 control arm，并使元数据需求在下一成功帧前为 false。保留几何不等于保留激活资格，rail_press 仍吞掉该手势直到释放。移除只服务于旧耗时行的 live_subagent_rail_clock/subagent_elapsed_signature；改为最终可见 running_cells 驱动现有 TOOL_ANIMATION_INTERVAL/tick，包括后台任务图标。折叠、滚出视口、Tiny/全宽或被全屏模态层遮挡时不因不可见图标持续绘制。

- [x] **Step 5: 重跑并迁移受新合同影响的旧断言。**
  Run: `cargo +1.88.0 test -p tandrio --lib rail_compact_ -- --nocapture`
  Run: `cargo +1.88.0 test -p tandrio --lib tui::rail -- --nocapture`
  Run: `cargo +1.88.0 test -p tandrio --lib tui::app::tests::rail -- --nocapture`
  Expected: 新旧有效要求均通过。旧“结束后整个栏消失/三行/标题仅活动数”断言改为新合同，不 skip、不删除 Unicode/锚点/留白/所有权测试。补充折叠后 tick 不增长 draw_count、展开可见运行图标才动画的测试。检查 diff，不自动提交。

## Task 4: 点击、滚轮与跨帧手势安全

**Files:** Modify `tui/app/activity_rail.rs`, `tui/app/{mouse,terminal_event,frame_commit,session_view}.rs`, `tui/app.rs` 及现有覆盖层所有权切换入口；Test `tui/app/tests/rail_compact.rs`, `tui/app/tests/rail.rs`。

**Interfaces:**
- 消费 Task 3 的 controls/lists 几何，不用文本搜索推算命中。
- `TuiView::handle_rail_control_release(&mut self, position: Position) -> bool`、`scroll_activity_group_at(&mut self, position: Position, delta: i32) -> bool`。
- 保留 rail_press 对整个手势的隔离；另存 `RailControlArm { control: RailControl, rect: Rect, geometry_generation: u64, session_epoch: u64 }`，相同控件的有效按下/抬起才生效。几何代次仅在命中布局变化时更新，不能让纯图标动画取消点击。
- 另设统一的 `cancel_rail_control_arm(&mut self)`：Resize（即使未提交新布局）、过滤/折叠变化、绑定更换、覆盖层取得手势所有权、draw 失败和拖出控件时立即清空 arm；行移动由命中布局代次变化失效。取消后仍保留 rail_press 直到释放，不能将这次释放交给正文/权限卡；纯图标动画既不改几何代次，也不取消 arm。释放时还必须重新核验当前覆盖层所有权，不能只比较旧矩形。
- 滚轮顺序固定为：先判断覆盖层/弹出卡对当前位置或整个滚轮事件的所有权并交给其原有处理；未占用时检查已成功绘制且当前可交互的活动列表视口；最后沿用队列/Todo/正文分发。不得在 handle_wheel 的权限、补全和模态处理之前无条件消费背景 rail_lists。

- [x] **Step 1: 写失败交互测试 `rail_compact_mouse_`。**
  - 默认仅活动→See all→终态可见→See less→终态隐藏；两组状态互不影响，总数不变。
  - 点击箭头折叠，期间快照刷新仍折叠；无活动自动收起不影响已选择 All；展开无活动组仍可通过 See all 查看历史。
  - 在长列表视口滚到最后一项，正文/父子记录锚点和 Todo scroll 不变；标题/链接区域不误改列表偏移，正文滚轮仍沿用原规则。
  - 按下后拖出/在别处释放、缩放、过滤/折叠变动、绑定更换、覆盖弹层出现、draw 失败均不误激活，也不在父记录生成选择/复制/打开行为。分别覆盖“失效事件→下一成功帧之前释放”以及重绘后释放；拖出再移回也不恢复已取消的 arm。纯图标动画后正常释放仍可激活原控件。
  - 队列、补全、模态层及权限卡先处理覆盖单元；鼠标停在原右栏列表坐标，分别打开权限卡、全屏模态层及覆盖该单元的补全卡后滚轮，由覆盖层按原规则处理且右栏 scroll 不变；覆盖消失后列表恢复正常滚动。右栏点击不回答权限、不切输入焦点，键盘提交/Tab/Ctrl+C 行为不变。

- [x] **Step 2: 运行新用例确认红灯。**
  Run: `cargo +1.88.0 test -p tandrio --lib rail_compact_mouse_ -- --nocapture`
  Expected: 旧 ignore_rail_press 只吞掉点击，不能切过滤，测试失败。

- [x] **Step 3: 接入手势。** 在原有弹层所有权判断之后处理右栏控件，按下只捕获，抬起重新检查所有权与 arm 后再操作；保留从右栏发起的空白/条目手势吞到释放。将统一取消方法接入 Resize、过滤/折叠变动、绑定更换、覆盖层取得所有权和失败帧路径，不等待下一成功帧才失效。滚轮保留队列和 Todo 既有的区域命中及模态检查，随后依次交给覆盖层、活动列表和正文。任何状态变化设置 dirty，并用最终布局重排保持主正文锚点。

- [x] **Step 4: 完整回归和资源检查。** 执行前核对是否有同工作区 Cargo/watch，保持单一前台 Cargo；沿用现有 target 配置。
  Run: `cargo +1.88.0 test -p tandrio --lib`
  Run: `cargo +1.88.0 check -p tandrio --all-targets --message-format short`
  Run: `cargo +1.88.0 clippy -p tandrio --all-targets --message-format short -- -D warnings`
  Run: `cargo +1.88.0 fmt --all -- --check`
  Expected: 测试非零且全部通过；check/clippy/fmt 退出码 0。若有环境/既存失败，原样报告，不重排无关文件或放宽断言。

- [x] **Step 5: 真实 PTY 冒烟验证。** 在全部编辑和自动化检查完成后，通过 PTY 驱动实际 TUI，使用隔离会话及可控本地 fixture 提供活动/终态代理和后台任务，不发送真实模型请求或操作用户现有任务；固定缓冲区测试不能替代此项。沿用现有 debug 产物/启动方式；若缺少可运行产物，仅构建所需 `tandrio` debug binary，仍遵守单一前台 Cargo 与现有 target 配置。
  - 在能显示右栏的尺寸下切换 See all/See less、折叠两组并滚到长列表末项；观察单行文本、独立滚动及输入/页脚没有覆盖。
  - 经实际终端鼠标输入链路执行按下→PTY 缩放→释放、按下→弹层取得所有权→释放，并观察无误激活、正文选择或权限回答；精确的下一帧前释放窗口仍由上面的确定性回归保证。
  - 在原列表坐标打开权限卡、全屏模态和覆盖单元的补全卡后滚轮，观察覆盖层按原规则响应、背景列表不动；关闭覆盖层后验证列表恢复滚动。检查键盘提交、Tab、Ctrl+C 仍走既有路径。
  - 记录实际运行命令、PTY 尺寸、执行场景与观察结果；无法驱动的终端能力明确列为未验证，不以固定缓冲区通过冒充真实终端验证。

- [x] **Step 6: 收尾审核。** 对照 spec 第 8 节逐条确认；查看最终 diff 保证不涉及命令含义或 shell 执行/归属。记录通过测试、真实 PTY 观察与未执行项目；在用户要求前不自动提交或合并。只在实际实现验证后更新 spec 为“已实施”，不能因计划写完就更新状态。

## 依赖与执行方式

推荐顺序：Task 1 → Task 2 → Task 3 → Task 4。四项共享 TuiView/frame/runtime 接口，适合在当前会话逐项实现；中途每项跑针对性测试，最后再统一独立审核。若用户选择子代理驱动，也按相同顺序交接接口，不并发编辑共享文件。

## 计划自查

- 设计的活动/全部、总数、折叠、状态图标、名称回退、背景数据归属、有界滚动及可见动画均有任务与测试。
- Runtime 与 UI 双侧校验绑定代次；Task 2 的回调结构、Task 3 的消费接口保持一致。
- 几何提交与手势激活资格分开：失效事件立即取消 arm、rail_press 持续到释放；滚轮先判断覆盖层所有权；失败帧与下一成功帧前的输入窗口有独立回归。
- 元数据定时重试由默认关闭的需求信号约束，隐藏/折叠保留失效状态、恢复可见合并补刷；真实 PTY 验证独立于固定缓冲区测试。
- 五项 Review Focus 已分别落到 Task 2/3/4 的具体失败测试；不把已有测试当成本次已经运行。
- 本文仅为实施计划：编写计划时未改应用代码，未运行 Cargo，也未提交。
