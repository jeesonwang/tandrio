# 审批卡片与工作区信任 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 在审批卡片上说明当前调用及授权范围，并让会话安全地处理单次批准、会话批准、拒绝和带指引的拒绝。

**Architecture:** `shell` 在实际执行会话中判定信任、绑定应答、处理批次结果及派发下一轮。TUI 只展示能力和请求详情，并通过现有会话路由回传应答。沿用 `PermissionGrant`、一次性收据及 ACP 的独立权限协议。

**Tech Stack:** Rust 1.88.0、Tokio、Serde/TOML、ratatui、crossterm、现有 mock provider 和 `ExecutionOwner`。

**Spec:** [第一批 §2](../specs/2026-12-10-session-ux-and-reliability-design.md#2-审批卡片写清授权范围)。本计划可独立实施。

## Global Constraints

- 固定文案为 `y` **Allow once**、`a` **Allow for this session**、`n` **Deny**、`c` **Deny and tell it what to do differently**。`a` 的授权对象由卡片显示。旧 `w` 保持请求待处理。bypass 仍由模式、设置、`/always-approve` 或 `--bypass` 开启。
- `a` 只在实际会话内存中有效。文件匹配工具与规范路径，shell 匹配完整命令，MCP 匹配 `server`、`tool` 和 `config_fingerprint`。`a` 需要可复用请求及真实 grant。信任缺失时须有效单次确认，硬性拒绝优先。
- `n` 和 `c` 都拒绝调用并以 `PermissionDenied` 结束旧轮次。`c` 在同一会话作为下一条普通用户消息派发，排在现有队列和后台唤醒前。旧轮次最多接受一条指引。
- 卡片使用 `Session approval: …` 补充尚未显示清楚的授权对象，MCP 使用 `Current arguments: …`。保留展开展示及省略标记，左右键不调整授权范围。
- ACP wire ID、记忆作用域与一次性确认收据按现有协议。新增测试名称、夹具正文和断言消息优先使用英文。串行运行 Cargo，仅暂存各任务文件。

## Review Focus

- 同一并行批次共享首次判定所用的信任结果。已进入执行锁等待的自动批准在信任撤销后降级，执行和模式显示都采用最新结果。见 Task 1。
- `--bypass -p` 在不受信任目录没有确认入口，需审批的调用被拒绝，mock 工具未执行。见 Task 1。
- 普通和一次性卡片的指引都经过实际会话权限代理。用户返回父会话后，子会话的指引仍由原子会话调度。过期应答留不下任何消息或 grant。见 Task 2。
- 批次中两个审批应答接连到达时，一条指引消费一次，旧轮次先完成收尾，原队列顺序保持。收尾等待期间已到达的取消、关闭或删除先于指引派发。见 Task 2。
- 窄屏选择 `c` 后取消输入，按住 Esc 不会拒绝卡片。点击标签续行和点击首行进入同一选项。迟到点击仍绑定原卡片 ID。见 Task 3。

---

## 文件分工

| 文件 | 职责 |
| --- | --- |
| `crates/tandrio/src/{config/workspace_trust.rs,lib.rs}`、`crates/shell/src/{host.rs,session/mod.rs,session/tool_calls.rs}` | 装配可信来源，在异步边界读取并复核，再交给同步准入判定 |
| `crates/shell/src/session/events.rs`、`crates/tandrio/src/session_ui/{commands,event_loop,runtime,session_ops}.rs` | 按实际执行会话发布生效模式并刷新状态栏 |
| `crates/tools/src/permission.rs`、`crates/tandrio/src/permission_ui.rs`、`crates/shell/src/subagents/permission.rs`、`crates/shell/src/session/{tool_calls,actor}.rs` | 在真实权限代理中透传应答，绑定原调用并仲裁下一轮派发 |
| `crates/tandrio/src/{session_ui/commands.rs,session_ui/input.rs,session_ui/session_ops.rs,ui/input_event.rs,ui/session_view.rs,tui/app/session_view.rs,tui/card.rs,tui/overlays/permission.rs}` | 传递可见请求快照，统一键盘、点击、行输入和指引编辑 |
| `crates/tools/src/{preview,presentation}.rs`、TUI 卡片详情 | 原样消费有上限的 MCP 参数及截断状态 |

### Task 1 — 按执行会话判定信任与有效权限

**Files:** 新建 `crates/tandrio/src/config/workspace_trust.rs`，修改 `crates/tandrio/src/{config/mod.rs,lib.rs,permission_ui.rs,headless.rs,session_ui/commands.rs,session_ui/event_loop.rs,session_ui/runtime.rs,session_ui/session_ops.rs}`、`crates/shell/src/{lib.rs,host.rs,session/mod.rs,session/events.rs,session/tool_calls.rs}`、`crates/tools/src/permission.rs`。测试放在 `workspace_trust.rs`、`tool_calls.rs`、`crates/shell/tests/{tool_lifecycle,auto_mode_transition}.rs`、`crates/tandrio/src/session_ui_tests.rs` 和 `crates/tandrio/tests/small_model_and_auto_cli.rs`。复用 `crates/tandrio/src/permission_headless.rs` 中无交互确认入口的行为。

**Interfaces:** 在 `shell::host` 定义 `pub enum WorkspaceTrust { Trusted, Untrusted, Unknown }` 与 `#[async_trait] pub trait WorkspaceTrustSource: Send + Sync { async fn resolve(&self, workspace: &protocol::WorkspaceIdentity) -> WorkspaceTrust; }`。`SessionWiring::with_workspace_trust_source(self, source: Arc<dyn WorkspaceTrustSource>) -> Self` 把来源传给本地 TUI 和 `-p` 的父子会话。来源未装配的其他宿主沿用原权限边界。已装配的会话用 `async fn TurnCtx::effective_workspace_trust(&self) -> WorkspaceTrust` 在指定的异步边界复核实际工作区身份。`CallAdmission::automatic`、`check_live_auto_or_explicit_permission` 和 `check_live_post_lock_permission` 仍做同步判定，显式接收该阶段的信任结果。实际请求的能力经 `PermissionPreview.requirement` 和 grant 返回。通过本地会话事件发布生效权限模式，携带执行会话 ID 和工作区绑定身份。TUI 将结果存入对应会话状态并经 `SessionView::set_permission_mode` 渲染。暴露本地装配所需的公共类型。沿用 `OnceApprovalBinding`，增加 `OnceApprovalReason::UntrustedWorkspace` 供因信任降级发起的绑定确认。

- [ ] **写失败测试。** 用可撤销的信任来源、可控的执行锁与现有 mock 工具夹具。分别覆盖静态 `Allow`、记忆允许、现有 grant、AUTO、accept-edits、bypass、工作区切换、硬性拒绝和原生不需审批的只读路径。CLI 夹具设置用户级信任或制造未知目录，确认 `--bypass -p` 无法用无交互的批准路径执行需确认的工具。用带调用次数的来源断言同批首次判定只读取一次。用屏障在初判后、执行锁前撤销信任，从真实 TUI 视图检查状态栏与一次性卡片都降级。切换父子会话并模拟迟到的旧模式更新，验证状态按绑定归属刷新。

```rust
// revoked_trust_requires_bound_confirmation_after_execution_lock
assert_eq!(prompt_count_before_revocation, 0);
assert_eq!(prompt_count_after_revocation, 1);
assert_eq!(executions_before_answer, 0);
assert!(!untrusted_preview.requirement.allows_reusable());
// untrusted_workspaces_ask_again_after_valid_once_approval
assert_eq!(once_prompt_count, 2);
assert_eq!(grant_count, 0);
assert_eq!(hard_denied_executions, 0);
// headless_bypass_cannot_approve_an_untrusted_workspace
assert!(!protected_write.exists());
assert_eq!(observed_invocations, 0);
```

- [ ] **确认失败。** 串行运行 `cargo test -p shell --lib revoked_trust`、`cargo test -p shell --test tool_lifecycle untrusted_workspace`、`cargo test -p tandrio --test small_model_and_auto_cli headless_bypass_cannot_approve`。另跑 `cargo test -p tandrio --lib effective_permission_mode`。确认用例能观察到旧实现沿用自动许可、执行前漏复核或状态栏显示配置模式。
- [ ] **实现可信来源。** 采用用户级 `~/.tandrio/config.toml` 的 `[workspace] trusted_roots = ["/absolute/project"]`，按规范化根精确匹配。只在本地启动装配时传入这个用户配置路径。绑定或切换工作区时异步读取，随后在约定的审批边界复核，避免重载的目录配置授予信任。Codex 的 `config/src/loader/mod.rs` 提供可信配置来源的参考。此处的执行前刷新由 Tandrio 自己实现。工作区配置、hook、skill、模式和 CLI 参数都不提供可信来源，并为这些来源分别覆盖拒绝提权的夹具。缺失条目为 `Untrusted`，来源读取失败、路径无法规范化或身份无法确认返回 `Unknown`。宿主也可用绑定到确切工作区身份的实现。保持现有配置加载诊断。为已有 `--bypass` 行为夹具显式添加可信根。
- [ ] **接入初判和执行前复核。** 在 `tool_calls.rs` 启动工具批次或单次调用的异步入口先取得信任结果。同一执行会话、同一工作区绑定和同一阶段的并行子任务共享本批首次判定结果，由调用方传给同步 `CallAdmission` 和普通审批路径。提前许可只用于该阶段。异步等待用户应答或等待执行锁后，在每个实际执行的异步入口以当前绑定重新读取，再传给锁后同步判定。一次执行前检查内共享同一结果，后续调用、不同绑定或新的等待阶段重新读取。覆盖 Bash、MCP、编辑和提前执行路径。检查结果还须归属于当前会话及工作区绑定，避免切换途中发布旧结果。

  硬性拒绝先求值，信任降级在静态或自动批准之前生效。降级分支跳过 `AutoFastPath` 的提升回退，执行锁内不可用旧自动许可继续执行。需要询问时复用现有释放锁、发起绑定确认、重新取得锁与核对收据的路径。只有当前会话、轮次、调用和指纹完全匹配的一次性批准才有效；无确认入口时拒绝，卡片省略 `a`。
- [ ] **发布生效模式。** 用事件及绑定时的初始值更新对应会话的生效模式。在 `session_ui/event_loop.rs` 的启动和会话替换、`session_ops.rs` 的父子视图切换以及 `commands.rs` 的模式切换中，统一通过当前会话的生效值刷新 `SessionView::set_permission_mode`。`Untrusted` 或 `Unknown` 按「每次都问」显示。只更新与当前工作区绑定匹配的会话状态。配置模式单独保留，供可信绑定使用。
- [ ] **验证。** 重跑首次验收的四条过滤命令。再串行运行 `cargo test -p shell --test auto_mode_transition`、`cargo test -p tandrio --lib workspace_trust` 和 `cargo test -p tandrio --test small_model_and_auto_cli`，确认可信目录的模式与不受信任目录两次单次确认同时通过。
- [ ] **提交。** 只暂存 Task 1 文件，提交 `fix(approval): require bound confirmation in untrusted workspaces`。

### Task 2 — 拒绝后在原会话优先派发指引

**Files:** `crates/tools/src/permission.rs`、`crates/tandrio/src/permission_ui.rs`、`crates/tandrio/src/session_ui_tests.rs`、`crates/shell/src/subagents/permission.rs`、`crates/shell/src/session/{mod,tool_calls,actor}.rs`、`crates/shell/tests/{tool_lifecycle,multiagent_acceptance}.rs`。若 `TurnCtx` 需要新字段，同步更新其现有构造点。

**Interfaces:** `tools::permission::ApprovalReply<T> { Decision(T), DenyWithGuidance(String) }`。在 `PermissionHandle` 增加 async `request_preview_reply(&self, name: &str, preview: &PermissionPreview, grant: Option<PermissionGrant>) -> ApprovalReply<PermissionDecision>` 与 `request_once_reply(&self, request: &OnceApprovalRequest) -> ApprovalReply<OnceApprovalReply>`，默认用旧方法包装，供仅支持旧应答的宿主沿用。`InteractivePermission`、`SessionScopedPermission` 和 `ChildPermissionHandle` 显式实现两个新方法。`PermissionAsk::respond_with_guidance(self, text: String) -> bool` 消费对应 oneshot。执行会话每轮共享的 `PendingApprovalGuidance::record(&self, owner: &ExecutionOwner, text: String) -> bool` 只接受该轮首次非空指引，actor 在旧轮完成与下一轮认领之间 `take(&self, owner: &ExecutionOwner) -> Option<String>`。

- [ ] **写失败测试。** 在 `tool_lifecycle.rs` 复用现有批次拒绝、工具结果和 mock provider 夹具。让同一批工具一项已发起、一项待审批且后续项尚未开始。用现有阻塞点把队列和后台唤醒积到收尾期间。对重复应答、仅单次确认、父子会话、普通追问 steer 开关、收尾时取消、关闭、删除及错误分别建夹具。用真实 `InteractivePermission` 加会话代理和已发布子会话代理的组合，各验证普通、一次性 `c` 后原会话收到原文。另覆盖子会话尚未发布、等待取消、正常 `a` 以及过期 `a`。确认 grant 只写到实际子会话且有效应答只写一次。

  在 `actor.rs` 新增 `approval_guidance_obeys_controls_during_turn_settlement`，复用用量收尾暂停点和配置提交的可控等待，令 `running.take()` 和旧 `pending` 快照已发生。暂停期间分别发送取消、关闭和删除，再放行收尾。断言旧轮只结束一次，模型没有采样指引、没有持久化指引，且现有队列及控制命令应答按各自的取消或退出语义处理。另用不丢队列的取消检查队列未被优先指引误消费，用过期的按轮次取消验证它不会拦住有效指引。

```rust
// deny_with_guidance_starts_the_next_turn
assert_eq!(old_outcome, TurnOutcome::PermissionDenied);
assert_eq!(next_user_text, "Inspect the file in read-only mode first.");
assert_eq!(guidance_user_messages, 1);
assert_eq!(next_session_id, originating_session_id);
assert_eq!(queued_user_texts, ["Queued first", "Queued second"]);
assert_eq!(denied_or_not_started_executions, 0);
// deny_without_guidance_ends_the_turn / cancel_during_denied_turn_cleanup_discards_guidance
assert_eq!(plain_denial_guidance_count, 0);
assert_eq!(cancelled_guidance_count, 0);
assert_eq!(late_or_wrong_owner_guidance_count, 0);
```

- [ ] **确认失败。** 串行运行 `cargo test -p shell --test tool_lifecycle guidance`、`cargo test -p shell --lib subagents::permission`、`cargo test -p shell --lib approval_guidance` 和 `cargo test -p tandrio --lib guidance`。为默认包装、拒绝语义及空指引断言接通最小声明后，确认旧行为没有下一轮优先派发。
- [ ] **透传并裁决应答。** 普通及一次性 TUI oneshot 统一承载 typed reply，旧方法及 ACP 继续消费原判定类型。会话代理通过 `InteractivePermission` 共用请求发送逻辑。子会话代理等待子会话发布，保留等待计数及源会话标记，再调用 `inner.request_preview_reply` 或 `inner.request_once_reply`。`DenyWithGuidance` 逐层原样返回。普通 typed `AllowSession` 交给执行方现有的 grant 提交点，核对活动轮次、请求、取消状态和 grant 后才写入当前会话。子会话的旧兼容接口保留现有授权作用域及返回行为。

  `await_preview_permission` 与一次性 `request_once_reply` 分支在消费活动请求时校验执行方、轮次、原调用、取消状态及非空文本，写入该轮唯一待派发槽，再返回拒绝。保留批次拒绝、已启动结果归集及 ACP 一次性批准凭据的现有行为。
- [ ] **在 actor 轮次边界仲裁。** 在 `complete_running_turn` 完成用量、配置及结束事件，且后台认领、队列消费和指引派发均未发生时，从 `deferred` 及当下已入 mailbox 的有限批次处理适用于旧轮或会话的控制意图。识别 `Cancel`、匹配旧轮的 `CancelTurn`、`Shutdown` 及其确认变体、`Delete`，沿用各命令现有的 ack、队列和关闭语义。这里根据最新控制意图决定丢弃指引，旧轮的 `PermissionDenied` 仍只发布一次。其他待处理命令保留相对顺序。

  无阻止派发的意图且终态是 `PermissionDenied` 时，在同一段无 `await` 的 actor 仲裁中取出指引并保留下一轮启动位置。通知 `on_turn_finished_and_claim_next` 旧轮终态时禁止认领后台任务。由普通用户消息的持久化和启动入口开启新轮，现有队列和队列编辑状态照常保留。之后到达的命令按新轮的正常控制路径处理。其他终态销毁槽。
- [ ] **验证。** 重跑上述过滤命令，再运行 `cargo test -p shell --test tool_lifecycle`、`cargo test -p shell --test background_tasks`、`cargo test -p shell --test multiagent_acceptance`、`cargo test -p acp --lib permission` 和 `cargo test -p tandrio --lib permission_ui`。确认指引记录不走 steer/interjection 且收尾中断不派发。
- [ ] **提交。** 只暂存 Task 2 文件，提交 `feat(approval): dispatch denial guidance as the next turn`。

### Task 3 — 四选项卡片、授权范围和指引编辑

**Files:** `crates/tandrio/src/{permission_ui.rs,ui/input_event.rs,ui/session_view.rs,session_ui/commands.rs,session_ui/input.rs,session_ui/session_ops.rs,tui/app/session_view.rs,tui/card.rs,tui/overlays/permission.rs,tui/app/tests/permission.rs,session_ui_tests.rs}`，参数展示依赖 `crates/tools/src/{preview,presentation}.rs` 的现有 `McpDisplay`。视图及快照签名有变化时同步更新现有实现和构造点。

**Interfaces:** 在 `ui/input_event.rs` 定义 `PermissionAction::{AllowOnce, AllowSession, Deny, EditGuidance, CancelGuidance, SubmitGuidance(String)}` 与 `InputEvent::PermissionAction { prompt_id: uuid::Uuid, action: PermissionAction }`。`SessionRuntime::answer_permission_action(&mut self, prompt_id: uuid::Uuid, action: PermissionAction, view: &mut dyn SessionView)` 与 `answer_permission_line` 共用可见请求校验、能力和 typed action。用 `SessionView::set_permission_guidance(&mut self, prompt_id: uuid::Uuid, active: bool)` 切换独立编辑器。`PermissionAsk::allows_reusable(&self) -> bool` 同时检查 requirement 与实际 grant。`PermissionCardSnapshot { prompt_id, name, summary, preview, can_allow_session, can_guide, grant_label }` 在 `show_queued_permission` 从当前 `PermissionAsk` 及其执行会话能力生成，`SessionView::set_permission_card(&mut self, card: Option<&PermissionCardSnapshot>)` 将其绑定到卡片及独立编辑器。`grant_label` 只含显示所需的工具、路径、命令或 MCP 服务器与工具名。完整 grant、配置指纹和收据留在请求运行时。指引提交消费 Task 2 的 `respond_with_guidance`。

- [ ] **写失败测试。** 复用现有卡片布局、鼠标输入、`FakeSessionView` 和 `scoped_for_session` 夹具。用 `notes / search_notes`、`notes / create_note`、长参数及不同配置指纹验证显示与授权。对写 `a.rs` 后写 `b.rs`、`edit_file`、不同 Bash 命令、子会话、fork、结束后重开和重复或迟到应答分别断言精确作用域。

```rust
// wrapped_approval_options_have_full_labels_and_shared_hit_targets
assert_eq!(allow_session_label, "Allow for this session");
assert_eq!(guidance_label, "Deny and tell it what to do differently");
assert_eq!(continuation_click, first_line_click);
assert!(selected_option_is_visible);
// mcp_approval_distinguishes_current_arguments_from_the_grant
assert!(card_text.contains("notes") && card_text.contains("search_notes"));
assert!(card_text.contains("Current arguments:"));
assert!(expanded_text.contains("…"));
assert_eq!(same_tool_other_arguments_prompt_count, 0);
assert_eq!(different_tool_or_fingerprint_prompt_count, 1);
// guidance_input_does_not_repeat_keys_across_state_transitions
assert_eq!(editor_text, "yanc12jk");
assert!(blank_enter_keeps_editor && repeats_leave_next_request_pending);
assert_eq!(copied_text, "read-only");
assert!(w_leaves_request_pending && !bypass_enabled);
```

  给 `y/a/n/c` 各测试键盘、鼠标及绑定 ID 的行输入。用 `stale_permission_click_keeps_replacement_card_pending` 保存卡片 A 的点击事件，换成卡片 B 后送达。断言 B 保持待处理，旧 `a` 不写 grant，旧 `c` 不打开 B 的指引编辑器。覆盖关闭、重新展示和切换父子会话。仅单次卡片在活动模型轮次用 `[y, n, c]`，没有模型轮次时省略 `c`，没有 grant 时省略 `a`。断言 `Esc back` 返回选项、`Esc deny` 需要新按下；展开、←/→ 和滚动均保留原 grant。
- [ ] **确认失败。** 串行运行 `cargo test -p tandrio --lib permission` 与 `cargo test -p tools --lib permission_preview`，确认固定文案、输入状态及窄屏点击断言能观察到旧行为。
- [ ] **实现输入和显示。** 让 `show_queued_permission` 成对设置或清空当前卡片快照和可见 ID。渲染、滚动、点击命中、键盘和行输入从同一可见请求取 ID；事件入队后保持其原 ID。处理前对照当前可见请求、接收方存活状态与实际授权能力。`answer_permission_line` 将旧热键映射到同一 typed action。指引编辑中行输入作为文本按同一 `prompt_id` 提交，键鼠不会把普通字符当选项。复用 TUI 选区复制并消费 Esc 和 Enter 的 Repeat。在卡片中把可用选项、渲染行、滚动和点击命中统一从同一个布局生成，`a/c` 保留完整可换行文案。每个续行共享键盘高亮与命中。按快照里的 `grant_label` 补充尚不明确的目标。从 `McpDisplay.arguments_preview` 与 `arguments_truncated` 生成当前参数，折叠和展开都遵守各自的显示上限。若卡片已展示明确目标，省去重复说明。
- [ ] **验证。** 重跑两条过滤命令，再运行 `cargo test -p tandrio --lib permission_ui`、`cargo test -p shell --test tool_lifecycle` 和 `cargo fmt --all --check`。确认测试实际覆盖每个入口和两种授权形态。
- [ ] **提交。** 只暂存 Task 3 文件，提交 `feat(tui): clarify approval scope and capture denial guidance`。
