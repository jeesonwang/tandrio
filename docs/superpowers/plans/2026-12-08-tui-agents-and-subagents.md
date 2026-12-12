# TUI 子代理交互、`list_agents` 扩展与 `/agents` 角色目录实施计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 交付交互式 TUI 的 `/subagents` 实例列表与导航、子会话单一 `steer` 投递与 `Ctrl+C` 中断、回合归属与父代理通知规则、`list_agents` 已结束回合结果扩展、`/agents` 只读角色目录以及 ACP/非交互入口同步。

**Architecture:** 自底向上分五层推进：`agent` 为角色目录提供结构化来源分类；`tools` 与 `shell` 扩展 `SlashCommand::Subagents`、`list_agents` 32 KiB 保留尾部截断与 64 KiB 整包上限、actor 原子回合绑定取消及宿主子会话用户提交/回合归属路由；`acp` 同步拆分 `/subagents` 与 `/agents` 命令输出；`tandrio` 实现 `/subagents` 面板、回放原地升实时流、每会话草稿隔离、子会话斜杠/快捷键隔离、`Ctrl+C` 目标取消与 `/agents` 三区只读角色目录。

**Tech Stack:** Rust workspace (`agent`, `tools`, `shell`, `acp`, `tandrio`), Tokio, Ratatui, Crossterm, Serde / Schemars

**Spec:** [2026-12-07-tui-agents-and-subagents-design.md](../specs/2026-12-07-tui-agents-and-subagents-design.md)

## Global Constraints

- 子会话唯一投递方式为 `steer`：空闲按 `Enter`/`Ctrl+Enter`/`Ctrl+O` 直接开新人发起回合，运行中按上述键直接注入当前回合安全点（不取消当前回合、不经收件箱）；无消息队列、无队列列表、无队列行内编辑、无 `Send now`；不看根会话 `follow_up_behavior` 设置，输入区只标发送目标（窄终端可辨认）且不显示投递模式。
- 根会话的人发消息三档（Queue、Steer、Send now）及 `/queue`、`/steer` 不变；模型侧 `send_agent_message` 三档（`steer`、`queue`、`note`）及 `NodeInbox` “等本轮结束再自动开一轮”的 Tandrio 自有调度语义不变。
- 子会话仅允许：`/copy`（含 `/copy last`）、`/<skill>`、`/skills <name> [args]`、`/subagents`、`/agents`、`/tasks`、`/help`、无参 `/mcps`（含 `/mcp`）及无参 `/skills`（后两者子会话内只读，禁用重连/重载/启停）。禁止：`/queue`、`/steer`、`/compact`、`/model`、`/effort`、`/status`、`/reload`、`/settings`、`/exit`、`/quit`、权限切换（`/always-approve`、`/accept-edits`、`/auto`）、根生命周期命令（`/new`、`/clear`、`/delete`、`/resume`、`/fork`、`/rewind`、`/rename`）及 `/mcps reconnect`、`/skills reload`。补全仅列允许项，手敲禁令提示 `Only available in root session` 且不发往根或子代理。子会话禁用 `Shift+Tab`、`Ctrl+R`、`Ctrl+D`、`Ctrl+B`，保留 `Ctrl+.` 与 `?`。
- 回合归属与通知只看发起方：模型发起回合结束时自动向直接父代理发带回合身份、回合结束状态与前 8 KiB 开头有界摘要的完成通知（即便被用户 steer 或 `Ctrl+C`）；人按 `Enter` 在空闲（含收件箱已有待处理消息尚未拉起下一回合）时新开的回合记为人发起回合，结束不发父代理通知，仅更新快照、最新回合结果与子会话转录。
- `list_agents` 不新增参数（仅可选 `path_prefix`）；`completed`、`errored`、`interrupted`、`shutdown` 且有已结束回合时返回 `last_turn_id` 与最后一条助手消息正文（无助手消息时只返状态与 `last_turn_id`，不带消息和 `truncated` 字段，不返空串）；`running`/`pending_init` 只返状态；单条上限 `32 KiB`（32,768 UTF-8 字节），超限按 UTF-8 边界保留尾部并在开头加 `[已截断，仅保留最后 32 KiB]` 且 `truncated: true`（未截断 `false`）；整包上限 `64 KiB`（65,536 字节），超限报 `result_too_large`；只列驻留代理、严格只读幂等；`interrupted` 不是代理终态且与 `errored` 返回文本可能不完整。
- 固定 UI 文案：`/subagents` 空列表 `No subagents`，无可读转录 `No transcript`，取消进行中 `Stopping…`，`/agents` 无匹配 `No matching roles`、空目录 `No agent roles`，命令补全描述 `List subagents` 与 `Browse agent roles`。
- Cargo 验证约束：每次只运行一个 Cargo 进程（禁止后台/并行）；不用 `--release` 与新 `CARGO_TARGET_DIR`；始终带 `--message-format short`；每次跑测试须确认实跑测试数 `> 0`（不接受 0 匹配假通过）；收尾阶段统一对受影响 crate 跑 `cargo clippy` 与 `cargo fmt --check`。

## Review Focus

- `$HOME == cwd` 或符号链接重合导致同一目录既命中 `User` 又命中 `Project` 时，去重保留高优先级 `Project` 类别且分类计数不重复 → **Task 1**。
- `list_agents` 对包含多字节 UTF-8（中文/Emoji）且超过 `32 KiB` 的文本执行尾部截断时，字符边界向前对齐加上 `[已截断，仅保留最后 32 KiB]` 不破坏 UTF-8 也不超过总预算 → **Task 3**。
- 回合切换竞态下的延迟 `Ctrl+C`（旧 Turn 1 取消请求落到新 Turn 2 时必须判为 `StaleOrIdle` 不取消新回合）与他代理前景审批卡在场时子转录 `Ctrl+C` 锁定当前子代理 → **Task 4 & Task 6**。
- 子会话空闲但 `NodeInbox` 已有待处理消息尚未拉起下一回合时，人按 `Enter` 直接先开人发起回合，待该回合结束后再接续收件箱，不把人的消息注入收件箱回合 → **Task 4**。
- 异步提交或取消在途期间，用户继续修改当前草稿或切走视图/根会话，迟到回执不得覆盖较新草稿版本或串写到其他子代理视图 → **Task 5 & Task 6**。

---

## File Structure

- `crates/agent/src/roles.rs` — 结构化角色来源模型 `RoleSourceKind` / `RoleSource`、`RoleCatalog::source` 及 `PartialEq` 比较支持。
- `crates/agent/src/roles_md.rs` & `crates/tandrio/src/config.rs` — `discover_agent_role_dirs_tagged`、启动期与发现阶段来源归类、路径格式化。
- `crates/shell/src/session/reload.rs` — `commit_agents_and_roles` 比较包含 `RoleCatalog` 来源变化并汇报角色重载。
- `crates/shell/src/slash_commands.rs` — 新增 `SlashCommand::Subagents`、`"subagents"` 纳入 `BUILTIN_SLASH_NAMES`、支持无参校验与别名。
- `crates/acp/src/commands.rs` — 同步拆分 `/subagents`（实例列表）与 `/agents`（生效角色目录摘要）。
- `crates/tandrio/src/tui/slash.rs` — 更新 `/subagents` 与 `/agents` 补全条目（`/help` 通过 `help_modal_sections` 自动同步），提供作用域过滤接口 `slash_matches_for_scope`。
- `crates/tools/src/subagents.rs` — 扩展 `AgentListRow`、`AgentSnapshot.active_turn_id`（非序列化 live 字段并更新 `projection_bytes`）、`HostCancelOutcome`、`SubagentUserSubmitOutcome` 与 `AgentControl` 宿主方法。
- `crates/shell/src/subagents/tree.rs` & `crates/shell/src/subagents/store.rs` — 持久化与内存分离存储完整助手消息正文（供 `list_agents` `32 KiB` 尾截断）与 `8 KiB` 前部保留摘要；`list_resident_agents` 返回最新已结束回合信息；`TreeState` 记录人发起回合 `initiator_session_id: None`。
- `crates/shell/src/subagents/manager.rs`, `control_slot.rs`, `control_view.rs` — `EventTurnState` 按 `StreamStarted` 分段采集最后一条真实助手文本（剥离合成错误/取消文本并避开 8 KiB 显示截断）；`list_agents` `64 KiB` 编码上限；`cancel_agent_turn` / `submit_user_message` / `submit_user_skill` 按 `root_session_id` + `target_session_id` 校验归属、检验图片能力与工作目录并区分已确认/过期/超时与回合通知归属。
- `crates/shell/src/subagents/{boot.rs, live_metadata.rs}`、`crates/tandrio/src/{headless.rs, tui/rail.rs, tui/transcript.rs, tui/rail/activity.rs}` & 相关测试辅助 — 同步更新 `AgentSnapshot` 字面量构造。
- `crates/shell/src/session/commands.rs`, `actor.rs`, `handle.rs` — 新增 `SessionCommand::CancelTurn { expected_turn_id, respond_to }`（原子绑定回合取消并返回 `HostCancelOutcome`）；`SessionActor::admit_subagent_prompt` 支持绑定 `execution_permit` 与跳过 `flush_idle_agent_inbox` 抢先开人回合；`SessionHandle` 暴露 `submit_subagent_user_message`、`submit_subagent_user_skill`、`cancel_subagent_turn` 与 `role_catalog_snapshot`。
- `crates/tandrio/src/ui/overlay.rs`, `snapshots.rs`, `input_event.rs`, `session_view.rs` — `OverlayKind::Subagents` / `OverlayOpen::Subagents`、`RoleCatalogItem` & `OverlayOpen::Agents { roles }`、子会话输入/技能/取消/复制 `InputEvent` 变体与 `SessionView` 草稿/回执同步接口。
- `crates/tandrio/src/tui/overlays/subagents.rs` — `/subagents` 状态机（按 `session_id` 保选、移除清高亮需重选、记忆上次打开行）与面板按键。
- `crates/tandrio/src/tui/overlays/roles.rs` *(New)* — `/agents` 只读角色目录面板（左侧分类+计数、右侧列表+搜索、底部摘要、窄终端单列、Enter 只读详情页）。
- `crates/tandrio/src/tui/overlays/mcps.rs`, `skills.rs`, `mod.rs` — 接入 `SubagentsState` 与 `RolesOverlayState`；为 `McpsState` / `SkillsState` 增加只读模式 `read_only: bool`。
- `crates/tandrio/src/tui/app/{subagent_transcript.rs, chrome.rs, overlay_commands.rs, activity_rail.rs, mouse.rs, mouse_selection.rs, cards.rs, frame.rs, completion.rs, policy.rs, session_view.rs}` — 迁移 `overlays.agents` → `overlays.subagents`（含右栏 `See all`）；`PromptSteered` 镜像与去重；回放视图重载原地升实时流；每会话草稿表与版本号；子转录 `Esc` 与树祖先栈返回；输入区只标目标不显示投递模式。
- `crates/tandrio/src/tui/app/input.rs`, `composer_keys.rs`, `terminal_event.rs` — 子会话斜杠补全过滤与禁令拦截提示、等价快捷键屏蔽、列表面板 `Ctrl+C` 仅关面板、子转录 `Ctrl+C` 锁定当前子回合且不改他代理审批卡。
- `crates/tandrio/src/session_ui/{runtime.rs, input.rs, commands.rs, event_loop.rs, overlay_build.rs}` — 子会话异步提交/技能/取消任务派发与版本号防覆盖、根全局操作期间拒绝子提交、`/agents` 与 `/subagents` 数据构建及 `NullView` 只读文本回退。
- `crates/shell/tests/*`, `crates/acp/tests/{commands.rs, subagents.rs}`, `crates/tandrio/tests/{headless.rs, subagent_config_recovery.rs}`, `crates/tandrio/src/tui/app/tests/{subagents.rs, overlay_layout.rs, display_regressions.rs, rail.rs}`, `crates/tandrio/src/session_ui_tests.rs` — 单元、集成与端到端验收测试。

---

### Task 1: 结构化角色来源与 `/reload` 同内容换来源刷新

**Files:**
- Modify: `crates/agent/src/roles.rs`
- Modify: `crates/agent/src/roles_md.rs`
- Modify: `crates/tandrio/src/config.rs`（核对启动期通过 `discover_roles_with_precedence` 载入时同样写入结构化来源）
- Modify: `crates/shell/src/session/reload.rs`
- Test: `crates/agent/src/roles.rs`, `crates/agent/src/roles_md.rs`, `crates/shell/tests/reload_resources.rs`

**Interfaces:**
- Consumes: 现有 `DiscoveryRoots`、`discover_agent_role_dirs`、`RoleCatalog`。
- Produces:
  - `pub enum RoleSourceKind { Project, User, Config, BuiltIn, Other }`
  - `pub struct RoleSource { pub kind: RoleSourceKind, pub location: String }`
  - `RoleCatalog::source(&self, name: &str) -> Option<&RoleSource>` 与 `impl PartialEq for RoleCatalog`（同时比较 `roles` 与 `sources`）
  - `discover_agent_role_dirs_tagged(roots: &DiscoveryRoots, remote: bool) -> Vec<(RoleSourceKind, PathBuf)>`
  - `format_role_source_location(kind: RoleSourceKind, path: &Path, roots: &DiscoveryRoots) -> String`（Project 返回相对工作区/git 根路径，User 折叠 `$HOME` 为 `~/`）

- [ ] **Step 1: Write failing tests for tagged role sources and reload source-change detection**
  - 在 `crates/agent/src/roles_md.rs` 新增测试 `tagged_dirs_keep_highest_precedence_kind_when_home_equals_cwd`：构造 `home == cwd` 场景，验证去重后仅保留一条 `(RoleSourceKind::Project, ...)` 记录。
  - 在 `crates/agent/src/roles.rs` 新增测试 `role_catalog_equality_and_source_metadata_track_override_source`：验证 `upsert_custom` 标记 `Config`、内置标记 `BuiltIn`、`upsert_md_override_with_source` 记录 `Project`/`User` 与位置，且两份内容相同但 `RoleSource` 不同的 `RoleCatalog` 不相等（`!=`）。
  - 在 `crates/shell/tests/reload_resources.rs` 新增测试 `reload_resources_reports_roles_changed_when_only_source_changes`：将同一内容角色文件从用户目录迁至项目 `.tandrio/agents/`（删除旧文件），调用 `/reload` 链路验证报告 `roles_changed == true` 且新 `RoleCatalog::source` 为 `Project`。

- [ ] **Step 2: Run tests to verify failure**
  - Run: `cargo test -p agent --lib tagged_dirs_keep_highest_precedence -- --exact --message-format short`
  - Expected: FAIL with missing `RoleSourceKind` / `discover_agent_role_dirs_tagged`.

- [ ] **Step 3: Implement structured `RoleSource` and reload comparison**
  - 在 `crates/agent/src/roles.rs` 定义 `RoleSourceKind`、`RoleSource`；将 `RoleCatalog.sources` 改为 `BTreeMap<String, RoleSource>`，保留 `source_label(&self, name: &str) -> Option<&str>` 兼容旧调用点（返回 `&location`），新增 `source(&self, name: &str) -> Option<&RoleSource>` 与 `upsert_md_override_with_source(&mut self, role: AgentRole, source: RoleSource) -> Result<(), String>`；为 `RoleCatalog` 派生 `PartialEq, Eq`。
  - 在 `crates/agent/src/roles_md.rs` 实现 `discover_agent_role_dirs_tagged`，在展开与逆序去重时携带 `(RoleSourceKind::User | RoleSourceKind::Project, dir)`（保持高优先级胜出），并在 `ingest_role_bytes` 中调用 `format_role_source_location` 与 `upsert_md_override_with_source`；同步支持远程 `discover_custom_roles_with`，并核对 `discover_roles_with_precedence` 及 `crates/tandrio/src/config.rs` 启动加载链路未丢失结构化来源。
  - 在 `crates/shell/src/session/reload.rs:416-425` 修改 `commit_agents_and_roles` 的 `roles_changed` 判定：同时比较角色列表与 `*guard != candidate.new_roles`（含 `sources`），确保只换来源时更新 `ctx.role_catalog` 并返回 `roles_changed = true`。

- [ ] **Step 4: Run tests to verify pass**
  - Run: `cargo test -p agent --lib --message-format short && cargo test -p shell --test reload_resources reload_resources_reports_roles_changed_when_only_source_changes -- --exact --message-format short`
  - Expected: PASS

- [ ] **Step 5: Commit**
  - `git add crates/agent/src/roles.rs crates/agent/src/roles_md.rs crates/shell/src/session/reload.rs crates/shell/tests/reload_resources.rs && git commit -m "feat(agent): track structured RoleSourceKind and detect source-only role reloads"`

---

### Task 2: 共享 `SlashCommand::Subagents`、补全过滤接口与 ACP 同步拆分

**Files:**
- Modify: `crates/shell/src/slash_commands.rs`
- Modify: `crates/acp/src/commands.rs`
- Modify: `crates/tandrio/src/tui/slash.rs`
- Modify: `crates/tandrio/src/session_ui/commands.rs`（补充 `SlashCommand::Subagents` 临时路由分支，避免 `tandrio` 编译断裂）
- Test: `crates/shell/src/slash_commands.rs`, `crates/acp/tests/commands.rs`, `crates/tandrio/src/tui/slash.rs`

**Interfaces:**
- Consumes: `RoleCatalog`, `SessionCell::handle().role_catalog()`, `SkillInfo`.
- Produces:
  - `SlashCommand::Subagents`（仅无参 `/subagents`，带参数返回 `InvalidUsage { command: "/subagents", usage: "/subagents" }`）
  - `BUILTIN_SLASH_NAMES` 包含 `"subagents"`
  - `pub fn is_subagent_allowed_command(cmd: &SlashCommand) -> bool`（仅放行 `Help | Subagents | Agents | Tasks | Copy | McpList | SkillsList | SkillInvoke { .. }`，禁止 `Queue | Steer | Compact | ...` 及动作子命令）
  - `pub fn slash_matches_for_scope(query: &str, skills: &[SkillSlashEntry], subagent_active: bool) -> Vec<SlashEntryView>`（与现有 `slash_matches` 兼容，子会话隐藏禁令；补全帮助文案使用 `List subagents` 和 `Browse agent roles`）

- [ ] **Step 1: Write failing tests for `/subagents`, ACP split, and subagent slash scope**
  - 在 `crates/shell/src/slash_commands.rs` 新增测试 `parse_subagents_and_agents_reject_extra_args_and_filter_subagent_scope`：验证 `/subagents` 解析、`/subagents foo` 返回 `InvalidUsage`、`BUILTIN_SLASH_NAMES` 含 `"subagents"`，且 `is_subagent_allowed_command` 放行 `/copy`、`/skills foo bar`、`/subagents`、`/agents`、`/tasks`、`/help`、`/mcps`、`/skills` 并拒绝 `/queue`、`/steer`、`/mcps reconnect x`、`/skills reload`、`/compact`、`/new`、`/always-approve`。
  - 在 `crates/acp/tests/commands.rs` 更新或新增测试 `acp_subagents_lists_instances_and_agents_summarizes_roles`：验证 ACP `/subagents` 返回实例列表文本，`/agents` 返回生效角色摘要（含角色名、来源类别、位置及描述），`availableCommands` 同时暴露 `subagents` 与 `agents`。
  - 在 `crates/tandrio/src/tui/slash.rs` 新增测试 `slash_matches_for_subagent_hides_root_only_commands`：验证子会话补全列表包含 `/subagents`（`List subagents`）、`/agents`（`Browse agent roles`）、`/copy`、`/help`、`/tasks`、`/mcps`、`/skills` 及技能项，且不包含 `/queue`、`/steer`、`/compact`、`/new`、`/rewind`、`/always-approve` 等禁止命令。

- [ ] **Step 2: Run tests to verify failure**
  - Run: `cargo test -p shell --lib slash_commands -- --message-format short`
  - Expected: FAIL with missing `SlashCommand::Subagents`.

- [ ] **Step 3: Implement shared `SlashCommand::Subagents`, ACP split, and TUI slash scope**
  - 在 `crates/shell/src/slash_commands.rs` 添加 `SlashCommand::Subagents`（更新 `parse_input`、带参数校验、`BUILTIN_SLASH_NAMES`、`command_fields` 描述 `List subagents` / `Browse agent roles`）与 `is_subagent_allowed_command`。
  - 在 `crates/acp/src/commands.rs` 将原 `agents_text` 重命名为 `subagents_text` 绑定到 `SlashCommand::Subagents`；新增 `roles_text(cell)` 读取 `cell.handle().role_catalog()` 格式化生效角色摘要（按角色名稳定排序，标明来源类别与位置）绑定到 `SlashCommand::Agents`。
  - 在 `crates/tandrio/src/tui/slash.rs` 更新 `COMMANDS` 列表（新增 `/subagents` 使用 `"List subagents"`，`/agents` 改为 `"Browse agent roles"`，`help_modal_sections` 自动同步），新增 `slash_matches_for_scope` 按允许白名单过滤内置命令（同时保留原 `slash_matches` 委托给 `subagent_active = false`）。
  - 在 `crates/tandrio/src/session_ui/commands.rs` 为 `SlashCommand::Subagents` 补全 `match` 分支（暂先沿用 `OverlayOpen::Agents` 打开实例面板，待 Task 5 切至 `OverlayOpen::Subagents`），保持整个 workspace 可编译。

- [ ] **Step 4: Run tests to verify pass**
  - Run: `cargo test -p shell --lib slash_commands --message-format short && cargo test -p acp --test commands --message-format short && cargo test -p tandrio --lib tui::slash -- --message-format short`
  - Expected: PASS

- [ ] **Step 5: Commit**
  - `git add crates/shell/src/slash_commands.rs crates/acp/src/commands.rs crates/acp/tests/commands.rs crates/tandrio/src/tui/slash.rs && git commit -m "feat(commands): split /subagents and /agents across shell, acp, and tui"`

---

### Task 3: `list_agents` 已结束回合结果、`last_turn_id` 与 32 KiB / 64 KiB 自有上限

**Files:**
- Modify: `crates/tools/src/subagents.rs`
- Modify: `crates/shell/src/subagents/tree.rs`
- Modify: `crates/shell/src/subagents/store.rs`
- Modify: `crates/shell/src/subagents/manager.rs`
- Test: `crates/tools/src/subagents.rs`, `crates/shell/src/subagents/manager_tests.rs`

**Interfaces:**
- Consumes: `AgentStatus`, `TreeNode`, `AgentRecord`, `route_turn_terminal_shared`.
- Produces:
  - 常量：`LIST_AGENTS_MAX_MESSAGE_BYTES: usize = 32 * 1024`, `LIST_AGENTS_MAX_RESPONSE_BYTES: usize = 64 * 1024`, `LIST_AGENTS_TRUNCATION_PREFIX: &str = "[已截断，仅保留最后 32 KiB]"`
  - 纯函数：`pub fn cap_list_agent_message_tail(text: &str) -> (String, bool)`（未超 32 KiB 原样返回 `(text.to_string(), false)`；超出则保留合法 UTF-8 尾部并在开头加上前缀，确保拼装后总字节 `<= 32 * 1024`）
  - 扩展 `AgentListRow`：新增 `#[serde(default, skip_serializing_if = "Option::is_none")] pub last_turn_id: Option<String>`、`pub last_message: Option<String>`、`pub truncated: Option<bool>`
  - `TreeNode` 与 `AgentRecord` 持久化字段：`last_turn_full_message: Option<String>`、`last_turn_full_truncated: bool`（与供 8 KiB 前部保留摘要使用的 `last_turn_message` 完全分离，在卸载与磁盘重载后恢复）
  - `EventTurnState` 新增字段 `last_assistant_text: Option<String>`：在 `SessionEvent::StreamStarted` 时重开当前助手段落缓冲，在 `TextDelta` 累积并更新最新非空段落，与 `stream_partial` 剥离以防多步工具回合文本粘连；`route_turn_terminal_shared` 新增参数 `last_assistant_message: Option<String>`，不再将 `turn_status_and_body_from_outcome` 合成的取消/报错文本当作助手消息
  - `ListAgentsTool` 描述与 `list_agents` 响应上限检查更新为 `LIST_AGENTS_MAX_RESPONSE_BYTES`（64 KiB）

- [ ] **Step 1: Write failing tests for `cap_list_agent_message_tail` and `list_agents` semantics**
  - 在 `crates/tools/src/subagents.rs` 新增单元测试：
    - `cap_list_agent_message_tail_preserves_utf8_tail_and_prefix`（覆盖 ASCII 刚好 32 KiB、中文/Emoji 4 字节跨边界超出 32 KiB 两种情况，断言返回字节数 `<= 32_768`、前缀为 `"[已截断，仅保留最后 32 KiB]"`、尾部完整保留且 `truncated == true`）。
    - `list_agents_enforces_64kib_response_cap_with_result_too_large`（mock 返回多条合计超 64 KiB，断言返回 `result_too_large` 错误并提示缩小 `path_prefix`）。
  - 在 `crates/shell/src/subagents/manager_tests.rs` 新增集成测试：
    - `list_agents_returns_turn_id_and_last_assistant_message_only_when_latest_turn_ended`：覆盖 `completed`（带 `last_turn_id`、`last_message`、`truncated: false`）、`running` / `pending_init`（不带内容）、`interrupted` / `errored`（返回打断/出错时本轮最新一条助手文本，且验证 `interrupted` 仍可继续发消息开新回合）、多步工具回合前后输出两段文本并被取消（只返回最后一段，不粘连前段）、仅执行工具无助手文本的回合被取消/报错（返 `last_turn_id`，省略 `last_message` 与 `truncated`，不写入 `"The turn was cancelled."` 等合成串也不返回空串）、超 8 KiB 与超 32 KiB 消息（即便经过可靠 `workspace` 事件通道也不被 8 KiB 摘要预先截断，按尾截断加前缀）、未驻留不列出 & 重载驻留后可查、以及重复调用不消费 `NodeInbox` 也不刷新 LRU。

- [ ] **Step 2: Run tests to verify failure**
  - Run: `cargo test -p tools --lib cap_list_agent_message_tail -- --message-format short`
  - Expected: FAIL with missing `cap_list_agent_message_tail` and `AgentListRow` fields.

- [ ] **Step 3: Implement `cap_list_agent_message_tail`, decoupled storage, and `list_agents` output**
  - 在 `crates/tools/src/subagents.rs` 定义三个常量与 `cap_list_agent_message_tail`，更新 `AgentListRow` 与 `ListAgentsTool` 描述（引导使用 `path_prefix` 只列目标子树；说明仅列驻留代理与 `last_turn_id` 含义）以及 `ListAgentsTool::run` / `AgentTreeManager::list_agents` 的 64 KiB 编码校验。
  - 在 `crates/shell/src/subagents/tree.rs`、`store.rs`、`manager.rs` 增加 `last_turn_full_message: Option<String>` 与 `last_turn_full_truncated: bool`（JSON 记录带 `#[serde(default)]` 兼容旧盘记录）：
    - 在 `EventTurnState` 按 `SessionEvent::StreamStarted` 分段收集当前助手段文本并维护 `last_assistant_text: Option<String>`（仅在收到非空 `TextDelta` 时刷新为当前段；`Completed` 时取完整未截断的 `final_text`，保证多步工具调用后仅保留最后一条助手文本）；
    - 在 `route_turn_terminal_shared` 显式传入独立于通知摘要的 `last_assistant_message: Option<String>`：不使用 `turn_status_and_body_from_outcome` 合成的错误或取消文案；在可靠通道（`workspace.is_some()`）下，若普通文本超过 `MAX_NOTICE_BYTES`（8 KiB），不得由被显示预算截断的 `TurnEnded` 事件抢先 `result_delivered = true` 写坏 `last_turn_full_message`，必须由完整 `final_text` / `last_assistant_text` 路径（`on_turn_finished_and_claim_next` 或完整 `EventTurnState`）调用 `cap_list_agent_message_tail` 写入 `last_turn_full_message` 与 `last_turn_full_truncated`（同时保留 8 KiB 前部保留摘要走 `TurnResult` 通知）；
    - 若 `last_assistant_message` 为 `None`，保持 `last_turn_full_message = None`；
    - 在 `TreeState::list_resident_agents`：当状态属于 `completed | errored | interrupted | shutdown` 且 `node.last_turn_id.is_some()` 时，填充 `last_turn_id`，若有 `last_turn_full_message` 则填充 `last_message` 与 `truncated: Some(node.last_turn_full_truncated)`，否则置为 `None`；当状态属于 `pending_init | running` 时，三者全部为 `None`。全程不触碰 `touch_lru`、不消费 `inbox`。

- [ ] **Step 4: Run tests to verify pass**
  - Run: `cargo test -p tools --lib subagents -- --message-format short && cargo test -p shell --lib manager_tests::list_agents -- --message-format short`
  - Expected: PASS

- [ ] **Step 5: Commit**
  - `git add crates/tools/src/subagents.rs crates/shell/src/subagents/tree.rs crates/shell/src/subagents/store.rs crates/shell/src/subagents/manager.rs crates/shell/src/subagents/manager_tests.rs && git commit -m "feat(subagents): extend list_agents with last_turn_id and 32KiB tail-capped last assistant message"`

---

### Task 4: Actor 原子回合绑定取消与宿主子会话用户提交 / 回合归属

**Files:**
- Modify: `crates/tools/src/subagents.rs`
- Modify: `crates/shell/src/session/commands.rs`
- Modify: `crates/shell/src/session/actor.rs`
- Modify: `crates/shell/src/session/handle.rs`
- Modify: `crates/shell/src/subagents/{tree.rs, manager.rs, control_slot.rs, control_view.rs, boot.rs, live_metadata.rs, store.rs}`
- Modify: `crates/shell/tests/subagent_modules/{subagent_task5.rs, subagent_task6.rs}`、`crates/tandrio/src/{headless.rs, tui/rail.rs, tui/transcript.rs, tui/rail/activity.rs, tui/app/tests/{rail.rs, subagents.rs}}`、`crates/tandrio/tests/subagent_config_recovery.rs`（同步补齐 `AgentSnapshot.active_turn_id` 字段字面量与 `projection_bytes`）
- Test: `crates/shell/src/subagents/manager_tests.rs`, `crates/shell/src/session/actor.rs`

**Interfaces:**
- Consumes: `AgentTreeManager::cancel_agent`, `SessionCommand::Cancel`, `SessionCommand::SubmitSubagentPrompt`, `route_turn_terminal_shared`, `AgentSnapshot`, `skills::SkillCatalog`.
- Produces:
  - `pub enum HostCancelOutcome { Confirmed, StaleOrIdle, TimedOut, Failed(String) }`
  - `pub enum SubagentUserSubmitOutcome { StartedTurn { turn_id: String }, SteeredTurn { turn_id: String }, ReloadedAndStarted { session_id: String, turn_id: String }, Rejected(String) }`
  - `AgentSnapshot`: 新增 `#[serde(default, skip_serializing)] pub active_turn_id: Option<String>`（更新 `projection_bytes` 与 `clone_for_projection`，在 `TreeNode::to_snapshot` 传入 `active_turn_id` 供 TUI 传递精确目标回合身份）
  - `SessionCommand::CancelTurn { expected_turn_id: Option<String>, respond_to: oneshot::Sender<tools::HostCancelOutcome> }`（不改动现有根取消 `SessionCommand::Cancel` 签名；`SessionActor::handle_cancel_turn` 若指定 `expected_turn_id` 且当前 `self.running` 不匹配该 `prompt_id` 或已空闲，立即回复 `HostCancelOutcome::StaleOrIdle` 不取消新回合；否则以 `drop_queue: false` 复用 `cancel_running` 路径并在 `ack_finished_cancel_episode` 回复 `Confirmed`）
  - `AgentTreeManager::cancel_agent_turn(&self, root_session_id: &str, target_session_id: &str, expected_turn_id: Option<&str>) -> Result<HostCancelOutcome, SubagentError>`
  - `AgentTreeManager::submit_user_message(&self, root_session_id: &str, target_session_id: &str, text: String, image_spans: Vec<ImageSpan>, expected_turn_id: Option<&str>) -> Result<SubagentUserSubmitOutcome, SubagentError>`
  - `AgentTreeManager::submit_user_skill(&self, root_session_id: &str, target_session_id: &str, skill_name: &str, args: String, original_input: String, expected_turn_id: Option<&str>) -> Result<SubagentUserSubmitOutcome, SubagentError>`
  - `AgentControl` / `SessionHandle` 暴露 `cancel_subagent_turn`、`submit_subagent_user_message` 与 `submit_subagent_user_skill`（测试 mock 实现保留默认实现）
  - `mirrored_child_event` 补齐 `SessionEvent::PromptSteered { .. }`（不破坏 `SessionEvent::SubagentTranscript` 与 ACP 去重）

- [ ] **Step 1: Write failing tests for turn-bound cancel, human vs model turn ownership, and inbox ordering**
  - 在 `crates/shell/src/session/actor.rs` 新增单元测试 `cancel_turn_with_expected_turn_id_ignores_mismatched_newer_turn`：Turn 1 结束后立即开启 Turn 2，发送带 `expected_turn_id: Some("turn-1")` 的 `SessionCommand::CancelTurn`，断言 Turn 2 不被取消且收到 `HostCancelOutcome::StaleOrIdle`。
  - 在 `crates/shell/src/subagents/manager_tests.rs` 新增集成测试：
    - `cancel_agent_turn_distinguishes_confirmed_stale_and_timeout_and_checks_root`：验证 `root_session_id` 不匹配拒绝、已确认取消返回 `Confirmed`、回合已结束/切换返回 `StaleOrIdle`、actor 未响应超时返回 `TimedOut`（不伪装为成功取消）。
    - `human_steer_preserves_model_turn_ownership_and_completion_notice`：模型发起回合运行中，通过 `submit_user_message` 按 `(root_session_id, target_session_id)` 注入 steer，验证注入不更改 `AdmittedTurn.initiator_session_id`，回合结束（含被 `cancel_agent_turn` 中断）仍向父代理发 `TurnResult` 通知。
    - `human_started_turn_skips_parent_notice_and_wins_over_unstarted_inbox`：子代理空闲且 `NodeInbox` 已有待处理消息尚未拉起时调用 `submit_user_message`（`expected_turn_id: None`），验证人发起回合（`initiator_session_id: None`）先执行且不把人消息写入收件箱；该回合结束后不向父代理发 `TurnResult`，且之后才自动链式拉起原 `NodeInbox` 消息。
    - `human_steer_race_on_ended_turn_opens_human_turn_or_steers_chained_inbox`：预期 Turn 1 在投递前刚好结束——若子代理已空闲则立即开新人发起回合（不通知父）；若已被 `NodeInbox` 拉起 Turn 2，则将消息直接注入 Turn 2 且保留 Turn 2 原发起方归属。
    - `unloaded_resumable_child_reloads_on_human_submit_and_validates_images_and_skills`：未驻留但 `resumable` 子代理收到 `submit_user_message` / `submit_user_skill` 时自动重载并启动人发起回合；当目标子会话模型不支持图片或图片路径越出工作目录时返回 `Rejected(...)`。

- [ ] **Step 2: Run tests to verify failure**
  - Run: `cargo test -p shell --lib cancel_turn_with_expected_turn_id -- --message-format short`
  - Expected: FAIL with missing `CancelTurn` / `HostCancelOutcome`.

- [ ] **Step 3: Implement actor turn-bound cancel and manager user submit routing**
  - 在 `crates/tools/src/subagents.rs` 增加 `HostCancelOutcome`、`SubagentUserSubmitOutcome`、`AgentSnapshot.active_turn_id`（更新 `projection_bytes`、`clone_for_projection` 及全仓所有构造字面量）以及 `AgentControl::cancel_agent_turn` / `submit_user_message` / `submit_user_skill` 默认方法。
  - 在 `crates/shell/src/session/commands.rs` 与 `actor.rs` 新增 `SessionCommand::CancelTurn`（保持现有根调用 `SessionCommand::Cancel` 不变）；在 `SessionActor::admit_subagent_prompt` 支持绑定宿主的 `execution_permit` 并新增 `flush_inbox_first: bool` 参数（人按 Enter 空闲开轮传 `false` 跳过 `flush_idle_agent_inbox()` 抢跑，待人发起回合结束再由 `on_turn_finished_and_claim_next` 链式拉起 `NodeInbox`）。
  - 在 `crates/shell/src/subagents/manager.rs` 实现 `cancel_agent_turn`、`submit_user_message` 与 `submit_user_skill`：
    - 均显式校验 `self.shared.root_session_id == root_session_id` 并直接查 `nodes_by_session.get(target_session_id)`（不用路径或行号替代会话身份），校验非 `/root`、非 `history_only`、未 `PendingInit`、未 `Shutdown`；
    - `cancel_agent_turn` 校验未 `stopping`，发出 `SessionCommand::CancelTurn`（`drop_queue: false`）后立即 `drop(pin)` 再等 `turn_settled`（防止与并发 `terminate_agent` 死锁），精确返回 `Confirmed` / `StaleOrIdle` / `TimedOut` / `Failed`；
    - `submit_user_message` / `submit_user_skill` 检验目标子会话模型图片能力（`accepts_images`）与附件路径工作目录（基于目标子会话目录），必要时通过 `ensure_resident_and_pinned` 重载可恢复实例；`submit_user_skill` 先在宿主侧读取根会话已发布 `SkillCatalog` 校验启用/可见性并展开技能正文；空闲直接开轮时以 `initiator_session_id: None` 调用 `record_turn_started` 并通过 `ExecutionPermit` 占槽；运行中直接以 `FollowUpRoute::SteerCurrent` 注入当前活动回合（不改 `AdmittedTurn.initiator_session_id`）；遇竞态（actor 拒绝旧目标或目标刚切）在锁与 actor 间按当下真实状态重新落入开人回合或注入已链式新回合；
    - 在 `route_turn_terminal_shared` 中检查 `initiator_session_id.is_some()` 才向父代理入队 `TurnResult` 通知（`initiator_session_id.is_none()` 时只落盘快照与 `last_turn_full_message` 并发 `SubagentUpdated`，不发父通知也不触发父代理 `wait_agent` 误醒）；
    - 将 `SessionEvent::PromptSteered { .. }` 加入 `mirrored_child_event`（并在 `crates/acp/src/subagents.rs` 确认未知/局部事件仍忽略，不污染 ACP 转录）。
  - 在 `crates/shell/src/subagents/control_slot.rs`、`control_view.rs` 和 `crates/shell/src/session/handle.rs` 转发新方法。

- [ ] **Step 4: Run tests to verify pass**
  - Run: `cargo check --workspace --message-format short && cargo test -p shell --lib manager_tests -- --message-format short && cargo test -p shell --lib actor::tests::cancel_turn_with_expected_turn_id -- --message-format short`
  - Expected: PASS (`cargo check` 全仓无报错，测试数量 `> 0`)

- [ ] **Step 5: Commit**
  - `git add crates/tools/src/subagents.rs crates/shell/src/session/commands.rs crates/shell/src/session/actor.rs crates/shell/src/session/handle.rs crates/shell/src/subagents/tree.rs crates/shell/src/subagents/manager.rs crates/shell/src/subagents/control_slot.rs crates/shell/src/subagents/control_view.rs crates/shell/src/subagents/manager_tests.rs && git commit -m "feat(subagents): add atomic turn-bound cancel and human steer/turn ownership routing"`

---

### Task 5: `/subagents` 列表面板、回放升级实时流与每会话草稿隔离

**Files:**
- Modify: `crates/tandrio/src/ui/overlay.rs`
- Modify: `crates/tandrio/src/tui/overlays/{subagents.rs, mod.rs}`
- Modify: `crates/tandrio/src/tui/app/{subagent_transcript.rs, chrome.rs, overlay_commands.rs, activity_rail.rs, mouse.rs, mouse_selection.rs, cards.rs, frame.rs, completion.rs, policy.rs, session_view.rs, input.rs, terminal_event.rs}` & `crates/tandrio/src/tui/app.rs`
- Modify: `crates/tandrio/src/session_ui/commands.rs`
- Test: `crates/tandrio/src/tui/overlays/subagents.rs`, `crates/tandrio/src/tui/app/tests/{subagents.rs, overlay_layout.rs, display_regressions.rs}`

**Interfaces:**
- Consumes: `AgentSnapshot`（含 `active_turn_id`）、`SubagentTranscriptView`、`OverlayHost`。
- Produces:
  - `OverlayKind::Subagents`、`OverlayOpen::Subagents`（与即将重用的 `OverlayKind::Agents` 彻底拆分）
  - `SubagentsState`（重命名原 `AgentsState`）：维护 `selected_session_id: Option<String>`、`selection_invalidated: bool`（选中项被移除时清空高亮并置位，直到下一次 `↑`/`↓`/`j`/`k`/`PageUp`/`PageDown` 重新选定才允许 `Enter`）、`last_opened_session_id: Option<String>`（退出后再次打开 `/subagents` 恢复定位）
  - `VersionedDraft { generation: u64, draft: ComposerDraft }`，保存在 `TuiView.session_drafts: HashMap<String, VersionedDraft>`（按 `""` 或根 `session_id` 存根草稿，按子 `session_id` 存子草稿；切换视图时自动保存/恢复；不包含队列）
  - `TuiView::upgrade_replayed_subagent_view_to_live(&mut self, session_id: &str, agent_path: &str)`（原地切换 `view.live = true`、`view.missing = false` 并对自回放截断点之后的实时事件去重）
  - `TuiView::subagent_cancel_status_line`：输入区仅显示发送目标（窄终端可辨认）与可中断时的 `Ctrl+C stop turn` / 等待时的 `Stopping…`，**不显示投递模式**；`Esc` 不触发根双击 `Esc`

- [ ] **Step 1: Write failing tests for `/subagents` overlay selection, draft isolation, and replay upgrade**
  - 在 `crates/tandrio/src/tui/overlays/subagents.rs` 新增测试 `subagents_state_clears_highlight_on_removed_row_and_blocks_blind_enter`：实时快照移除当前选中子代理后，`selected_session_id` 置空、`selection_invalidated == true`，此时按 `Enter` 返回 `None` 并给提示，按 `↓` 重选后再按 `Enter` 才打开。
  - 在 `crates/tandrio/src/tui/app/tests/subagents.rs` 新增测试：
    - `switching_between_root_and_two_subagents_preserves_independent_drafts_without_queue`：在根、`/root/a`、`/root/b` 间切换，分别保留各自草稿与图片附件，且子会话输入区不含 Queue/Steer 模式文案。
    - `unloaded_subagent_replay_upgrades_in_place_on_reload_without_duplicate_history`：打开未驻留子代理回放视图后模拟触发重载与新消息事件（含 `PromptSteered`），验证 `is_live()` 变为 `true`、原有回放与已落盘的 `interjection` 用户消息不重复、新流式消息即时追加。
    - `subagent_esc_returns_by_tree_ancestor_and_remembers_last_opened_row_in_list`：验证子转录 `Esc` 不触发根双击 `Esc`；通过 `/subagents` 跨分支切换遵守树祖先栈规则；重新打开 `/subagents` 仍定位上次打开项。

- [ ] **Step 2: Run tests to verify failure**
  - Run: `cargo test -p tandrio --lib tui::overlays::subagents -- --message-format short`
  - Expected: FAIL with missing `SubagentsState` / `OverlayKind::Subagents`.

- [ ] **Step 3: Implement `OverlayKind::Subagents`, draft map, replay-to-live upgrade, and subagent chrome**
  - 在 `crates/tandrio/src/ui/overlay.rs` 新增 `OverlayKind::Subagents` 与 `OverlayOpen::Subagents`（**编译过渡**：在 Task 7 交付完整 `/agents` 前，`OverlayKind::Agents` / `OverlayOpen::Agents` 暂保留为只读占位提示，避免编译断链）。
  - 重构 `crates/tandrio/src/tui/overlays/subagents.rs` 将 `AgentsState` 升级为 `SubagentsState`，并将全仓 19 处 `overlays.agents` / `OverlayOpen::Agents` 子代理列表引用（含 `activity_rail.rs` 右栏 `See all`、`mouse.rs`、`cards.rs`、`frame.rs`、`completion.rs`、`mouse_selection.rs`、`policy.rs`、`session_view.rs`、`session_ui/commands.rs` 及 `overlay_layout.rs`、`display_regressions.rs`）全部切到 `overlays.subagents` 与 `OverlayOpen::Subagents`；实现按 `session_id` 保选、移除清高亮与重选保护、`last_opened_session_id` 恢复及 `Enter` 选择；`Ctrl+C` 与 `Esc` 在面板打开时仅关面板。
  - 在 `crates/tandrio/src/tui/app/subagent_transcript.rs` 与 `app.rs` 实现：
    - 切换视图（打开、切换、关闭）时原子保存/恢复 `session_drafts`；
    - 子转录内打开 `/subagents` 切代理复用 `install_subagent_view` 树祖先裁剪逻辑，并在首次打开 `consume_subagent_open_request` 时记住 `last_opened_session_id`；
    - 收到宿主对未驻留视图的重载/新事件时，调用 `upgrade_replayed_subagent_view_to_live` 将已有回放视图直接升为 `live = true`（更新 `apply_child_event` 处理 `SessionEvent::PromptSteered`，并在 `replay_post_persisted_mirror_events` 匹配 `ConversationItem::User` 中 `interjection == true` 的已落盘条目跳过重复回放）；
    - 更新 `subagent_header_line`（`Ctrl+C stop turn` / `Stopping…`）与 `chrome.rs`（子会话不渲染投递模式与队列 hints，窄终端缩略保留目标路径，允许 `Enter` 直接提交）。
    - 在 `handle_subagent_view_key` 与 `input.rs` 确保子会话 `Esc` 优先关闭前景面板和 slash/mention 补全卡，其余直接 `close_subagent_view()`，绝不进入 `try_handle_esc_policy` 的根双击 `Esc` 逻辑。

- [ ] **Step 4: Run tests to verify pass**
  - Run: `cargo test -p tandrio --lib tui::overlays::subagents -- --message-format short && cargo test -p tandrio --lib tui::app::tests::subagents -- --message-format short`
  - Expected: PASS

- [ ] **Step 5: Commit**
  - `git add crates/tandrio/src/ui/overlay.rs crates/tandrio/src/tui/overlays/subagents.rs crates/tandrio/src/tui/overlays/mod.rs crates/tandrio/src/tui/app/subagent_transcript.rs crates/tandrio/src/tui/app/chrome.rs crates/tandrio/src/tui/app/overlay_commands.rs crates/tandrio/src/tui/app.rs crates/tandrio/src/tui/app/tests/subagents.rs && git commit -m "feat(tui): add /subagents overlay, per-session drafts, and in-place live upgrade"`

---

### Task 6: 子会话单一 Steer 提交、斜杠禁令拦截、只读 `/mcps`&`/skills` 与 `Ctrl+C` 路由

**Files:**
- Modify: `crates/tandrio/src/ui/input_event.rs`
- Modify: `crates/tandrio/src/ui/session_view.rs`
- Modify: `crates/tandrio/src/tui/app/terminal_event.rs`
- Modify: `crates/tandrio/src/tui/app/input.rs`
- Modify: `crates/tandrio/src/tui/app/composer_keys.rs`
- Modify: `crates/tandrio/src/tui/overlays/mcps.rs`
- Modify: `crates/tandrio/src/tui/overlays/skills.rs`
- Modify: `crates/tandrio/src/session_ui/runtime.rs`
- Modify: `crates/tandrio/src/session_ui/input.rs`
- Modify: `crates/tandrio/src/session_ui/commands.rs`
- Modify: `crates/tandrio/src/session_ui/event_loop.rs`
- Modify: `crates/tandrio/src/session_ui/overlay_build.rs`
- Test: `crates/tandrio/src/tui/app/tests/subagents.rs`, `crates/tandrio/src/session_ui_tests.rs`

**Interfaces:**
- Consumes: `is_subagent_allowed_command`, `slash_matches_for_scope`, `SessionHandle::submit_subagent_user_message`, `SessionHandle::submit_subagent_user_skill`, `SessionHandle::cancel_subagent_turn`.
- Produces:
  - `InputEvent::SubagentSubmit { root_session_id: String, session_id: String, agent_path: String, expected_turn_id: Option<String>, draft_generation: u64, submission: Submission }`
  - `InputEvent::SubagentSkillInvoke { root_session_id: String, session_id: String, agent_path: String, expected_turn_id: Option<String>, draft_generation: u64, name: String, args: String, original_input: String }`
  - `InputEvent::SubagentCancel { root_session_id: String, session_id: String, agent_path: String, expected_turn_id: Option<String> }`
  - `InputEvent::SubagentCopy { session_id: String, agent_path: String, last_only: bool }`
  - `SessionView` 回调：`subagent_submit_settled(&mut self, session_id: &str, draft_generation: u64, outcome: Result<(), String>)`（仅当 `draft_generation` 未变才清空对应会话草稿；失败保留草稿与用户新增内容）与 `subagent_cancel_settled(&mut self, session_id: &str, outcome: shell::HostCancelOutcome)`
  - `McpsState::read_only: bool` 与 `SkillsState::read_only: bool`（子会话内屏蔽重连/重载/启停动作）

- [ ] **Step 1: Write failing tests for subagent steer-only keys, slash guard, read-only overlays, and `Ctrl+C` routing**
  - 在 `crates/tandrio/src/tui/app/tests/subagents.rs` 新增测试：
    - `subagent_composer_ignores_empty_enter_ctrl_o_and_up_and_blocks_root_shortcuts`：子会话空输入框按 `Enter`/`Ctrl+Enter`/`Ctrl+O`/`↑` 不发任何队列或 Send now 事件；`Shift+Tab`、`Ctrl+R`、`Ctrl+D`、`Ctrl+B` 被拦截提示或忽略，`Ctrl+.`/`?` 仍可用。
    - `subagent_slash_menu_filters_forbidden_and_blocks_manual_forbidden_submit`：子会话敲 `/` 不展示 `/queue`、`/steer`、`/compact`、`/new`、`/always-approve`；手敲 `/queue`、`/steer`、`/compact`、`/new`、`/mcps reconnect foo` 或 `/skills reload` 按 `Enter` 提示 `"Only available in root session"`，不发事件也不当普通文本提交。
    - `subagent_ctrl_c_targets_active_child_even_with_other_agent_ask_open_and_list_overlay_ctrl_c_only_closes_overlay`：查看运行中子代理 A 且前景挂着根代理或子代理 B 的审批卡时，按 `Ctrl+C` 发出针对 A 的 `SubagentCancel` 且保留其他审批卡；在 `/subagents` 或 `/agents` 列表面板内按 `Ctrl+C` 仅关闭面板，不发 `CtrlC` 也不发 `SubagentCancel`。
    - `subagent_mcps_and_skills_overlays_are_read_only_in_subsession`：子会话打开 `/mcps` 或 `/skills` 后按重连/重载/启停键不产生动作事件。
  - 在 `crates/tandrio/src/session_ui_tests.rs` 新增测试：
    - `subagent_late_submit_failure_preserves_newer_draft_and_blocks_during_root_global_ops`：模拟异步提交期间用户编辑草稿（generation 递增）后才收到失败回执，验证较新草稿内容未被覆盖；模拟根正在 `/rewind` 或 `/compact` 时拒绝子提交并保留草稿。
    - `subagent_ctrl_c_dedupes_in_flight_and_keeps_unconfirmed_not_interrupted`：连按 `Ctrl+C` 对同一 `(session_id, turn_id)` 仅发起一次在途取消请求；返回 `TimedOut` 时显示反馈且不标为 `Interrupted`；切走视图后迟到回执不改变新视图状态。

- [ ] **Step 2: Run tests to verify failure**
  - Run: `cargo test -p tandrio --lib tui::app::tests::subagents -- --message-format short`
  - Expected: FAIL with missing `InputEvent::SubagentSubmit` / `McpsState::read_only`.

- [ ] **Step 3: Implement subagent input routing, slash interception, read-only panels, and async `SessionRuntime` handlers**
  - 在 `crates/tandrio/src/tui/app/composer_keys.rs`、`input.rs`、`terminal_event.rs`：
    - 子会话激活时（`self.active_subagent_view().is_some()` 且非根队列编辑）：
      - 屏蔽 `Shift+Tab`、`Ctrl+R`、`Ctrl+D`、`Ctrl+B`；
      - `/` 补全调用 `slash_matches_for_scope(..., true)`；
      - 输入非空提交先走 `parse_input`：若为 `Slash(cmd)` 且 `!is_subagent_allowed_command(&cmd)`，Toast `"Only available in root session"` 并保持草稿不发往宿主；
      - 允许的 `/subagents`、`/agents`、`/tasks`、`/help`、`/mcps`（只读）、`/skills`（只读）、`/copy`（发 `SubagentCopy`）、`/<skill>`（发 `SubagentSkillInvoke`）按规则路由；`@mention` 按目标子会话工作目录补全；
      - 普通正文或带图提交无论 `self.steer` 为何值，统一发出 `InputEvent::SubagentSubmit`（捕获按键盘瞬间 `root_session_id`、目标 `session_id`、`agent_path`、`expected_turn_id` 与 `draft_generation`）；空输入时 `Enter`/`Ctrl+Enter`/`Ctrl+O`/`↑` 全部 noop；
      - 列表面板（`overlays.subagents` / `overlays.agents`）打开时 `Ctrl+C` 仅关闭对应面板不产生取消 `InputEvent`；
      - 子转录视图内按 `Ctrl+C`（无拷贝选区）时，发出 `InputEvent::SubagentCancel { root_session_id, session_id, agent_path, expected_turn_id }`，**不因他代理前景审批卡而退回根取消**，并在视图上显示 `Stopping…`（空闲/未驻留/仅历史/初始化中则直接提示并保持草稿）。
  - 在 `crates/tandrio/src/tui/overlays/mcps.rs`、`skills.rs` 增加 `read_only: bool` 阻断 `McpsReconnect`、`SkillsReload`、`SkillsToggle`。
  - 在 `crates/tandrio/src/session_ui/{runtime.rs, input.rs, commands.rs, event_loop.rs, overlay_build.rs}`：
    - 处理 `SubagentSubmit`（调用 `handle.submit_subagent_user_message`）、`SubagentSkillInvoke`（调用 `handle.submit_subagent_user_skill`）、`SubagentCopy`（读取目标子代理转录中助手消息）和 `SubagentCancel`；
    - 校验根会话不在 `rewind_rx` / `compact_rx` / `reload_rx` / `delete_rx` / `replace_phase` 期间（否则直接按版本拒绝并保留草稿）；
    - 对同一 `(session_id, expected_turn_id)` 在 `SessionRuntime.in_flight_subagent_cancels` 去重，异步调用 `handle.cancel_subagent_turn` 并通过事件循环回传结果到 `SessionView`（切回视图/根会话时丢弃迟到 UI 态更新，但草稿版本回执按 `session_id` 精确落盘）；
    - `OverlayOpen::Subagents` 与 `OverlayOpen::Agents` 在 `NullView` 收到 `OverlayAck::Unhosted` 时输出只读文本提示（对齐 spec 第 1 节）。

- [ ] **Step 4: Run tests to verify pass**
  - Run: `cargo test -p tandrio --lib tui::app::tests::subagents -- --message-format short && cargo test -p tandrio --lib session_ui_tests::subagent_ -- --message-format short`
  - Expected: PASS

- [ ] **Step 5: Commit**
  - `git add crates/tandrio/src/ui/input_event.rs crates/tandrio/src/ui/session_view.rs crates/tandrio/src/tui/app/ crates/tandrio/src/tui/overlays/ crates/tandrio/src/session_ui/ crates/tandrio/src/session_ui_tests.rs && git commit -m "feat(tandrio): wire subagent steer-only submit, slash guards, and targeted Ctrl+C"`

---

### Task 7: `/agents` 只读角色目录面板

**Files:**
- Create: `crates/tandrio/src/tui/overlays/roles.rs`
- Modify: `crates/tandrio/src/ui/overlay.rs`
- Modify: `crates/tandrio/src/ui/snapshots.rs`
- Modify: `crates/tandrio/src/tui/overlays/mod.rs`
- Modify: `crates/tandrio/src/tui/app/overlay_commands.rs`
- Modify: `crates/tandrio/src/tui/app/input.rs`
- Modify: `crates/tandrio/src/tui/app/terminal_event.rs`
- Modify: `crates/tandrio/src/session_ui/commands.rs`
- Modify: `crates/tandrio/src/session_ui/overlay_build.rs`
- Test: `crates/tandrio/src/tui/overlays/roles.rs`, `crates/tandrio/src/tui/app/tests/subagents.rs`

**Interfaces:**
- Consumes: `agent::{AgentRole, RoleCatalog, RoleSource, RoleSourceKind}`.
- Produces:
  - `pub struct RoleCatalogItem`（含 `name`, `description`, `source_kind: RoleSourceKind`, `source_location: String`, `default_model`, `default_reasoning_effort`, `fork_turns`, `can_delegate`, `can_background_bash`, `tool_scope_summary`, `allowed_tools`, `disallowed_tools`, `max_turns`, `prompt_mode`, `output_schema_fields`；**不含**凭据、原始配置文本及 `instructions` 提示词正文）
  - `OverlayKind::Agents`、`OverlayOpen::Agents { roles: Vec<RoleCatalogItem> }`
  - `RolesOverlayState`：左侧 5 分类（`All` / `Project` / `User` / `Config` / `Built-in`）与实时计数、右侧稳定按 `name` 排序列表、底部摘要、窄终端单列折叠、直接键入与粘贴搜索（不区分大小写匹配名/描述/来源，不支持 `j`/`k` 移动）、`Tab`/`Shift+Tab` 切分类、`Enter` 打开完整只读详情且支持 `↑`/`↓`/`PageUp`/`PageDown` 滚动、`Esc` 从详情回列表保态、列表页首次 `Esc` 清搜索再 `Esc` 关闭、`No matching roles` / `No agent roles` 空态

- [ ] **Step 1: Write failing tests for `/agents` role directory layout, filtering, search, details, and two-step Esc**
  - 在 `crates/tandrio/src/tui/overlays/roles.rs` 新增单元测试：
    - `roles_overlay_counts_categories_filters_and_sorts_stably`：包含 `Project`、`User`、`Config`、`Built-in` 及 `Other`（只进 `All`），验证分类计数、按名稳定排序、`Tab`/`Shift+Tab` 切换分类。
    - `roles_overlay_search_and_paste_and_two_step_esc`：直接输入 `"audit"`（包括 `j`/`k` 必须作为搜索字符而非移动高亮）及粘贴字符匹配名/描述/来源；第一下 `Esc` 清空搜索词，第二下 `Esc` 才关闭；无匹配渲染 `"No matching roles"`；空目录渲染 `"No agent roles"`。
    - `roles_overlay_details_view_and_narrow_terminal_layout`：按 `Enter` 打开完整只读详情，支持 `↑`/`↓`/`PageUp`/`PageDown` 滚动，包含 `prompt_mode` 与完整 `output` schema 字段，断言**绝不出现**测试塞入的 `instructions` 原文或凭据字样；`Esc` 返回列表并保留搜索词、分类和高亮；40 列窄终端侧栏折叠成单行且不 panic。

- [ ] **Step 2: Run tests to verify failure**
  - Run: `cargo test -p tandrio --lib tui::overlays::roles -- --message-format short`
  - Expected: FAIL with missing module `roles`.

- [ ] **Step 3: Implement `RoleCatalogItem` snapshot and `RolesOverlayState` three-pane UI**
  - 在 `crates/tandrio/src/ui/snapshots.rs` 与 `overlay.rs` 添加 `RoleCatalogItem` 及 `OverlayOpen::Agents { roles }`（更新 `OverlayHost::open` 与 `OverlayAck::Unhosted` 只读文本汇总）。
  - 在 `crates/tandrio/src/session_ui/commands.rs` 与 `overlay_build.rs` 实现从 `self.handle.role_catalog()`（最后一次成功发布的目录）构建 `Vec<RoleCatalogItem>`（确保同内容换来源 `/reload` 后打开立即体现新来源）。
  - 创建 `crates/tandrio/src/tui/overlays/roles.rs` 实现三区渲染、窄终端折叠、`Enter` 完整只读详情滚动及完整键盘与 `Event::Paste` 处理，接入 `overlays/mod.rs`、`app/input.rs`（注意 `Enter` 不要误落入旧的 `self.overlays.agents` 打开子代理逻辑——旧子代理面板已是 `self.overlays.subagents`！）与 `app/terminal_event.rs`。

- [ ] **Step 4: Run tests to verify pass**
  - Run: `cargo test -p tandrio --lib tui::overlays::roles -- --message-format short`
  - Expected: PASS

- [ ] **Step 5: Commit**
  - `git add crates/tandrio/src/tui/overlays/roles.rs crates/tandrio/src/ui/overlay.rs crates/tandrio/src/ui/snapshots.rs crates/tandrio/src/tui/overlays/mod.rs crates/tandrio/src/tui/app/overlay_commands.rs crates/tandrio/src/tui/app/input.rs crates/tandrio/src/tui/app/terminal_event.rs crates/tandrio/src/session_ui/commands.rs crates/tandrio/src/session_ui/overlay_build.rs && git commit -m "feat(tui): implement read-only /agents role directory overlay"`

---

### Task 8: 全链路验收测试与 Workspace 静态检查

**Files:**
- Modify: `crates/shell/tests/subagents.rs`
- Modify: `crates/tandrio/src/session_ui_tests.rs`
- Modify: `crates/tandrio/src/tui/app/tests/subagents.rs`

**Interfaces:**
- Consumes: Tasks 1–7 全部交付物。
- Produces: 覆盖 spec 第 7 节全量场景的集成/端到端测试套件与零警告静态校验。

- [ ] **Step 1: Add remaining end-to-end acceptance tests for cross-crate flows**
  - 在 `crates/shell/tests/subagents.rs` 与 `crates/tandrio/src/session_ui_tests.rs` 补充端到端场景测试：
    - 根默认 Mode 为 `Queue` 时子会话 `Enter` 仍走 `steer` 注入，且被注入的模型回合结束仍发前 8 KiB 摘要通知给父代理，父代理再调 `list_agents(path_prefix)` 拉取 `32 KiB` 保留尾部全文与 `last_turn_id`；
    - 子会话 `Ctrl+C` 打断正在运行回合后，再用 `Enter` 发消息开新人发起回合，结束不发父代理通知，`list_agents` 可立即读取新回合结果；
    - `Ctrl+C` 打断模型回合时收件箱后续照常接续（`drop_queue = false`），背景 Bash 保留；
    - `/reload` 仅改变自定义 `.md` 角色文件来源（例如 `User` -> `Project`）后再次打开 `/agents`，分类计数与来源标签同步更新。

- [ ] **Step 2: Run full relevant test suites sequentially (one cargo process at a time, confirm > 0 tests executed per run)**
  - Run: `cargo test -p agent --message-format short`
  - Run: `cargo test -p tools --message-format short`
  - Run: `cargo test -p acp --test commands --message-format short && cargo test -p acp --test subagents --message-format short`
  - Run: `cargo test -p shell --lib subagents --message-format short && cargo test -p shell --test subagents --message-format short && cargo test -p shell --test reload_resources --message-format short`
  - Run: `cargo test -p tandrio --lib --message-format short && cargo test -p tandrio --test headless --message-format short`
  - Expected: All test suites PASS with `> 0` executed tests and zero skipped/ignored regressions.

- [ ] **Step 3: Run Clippy and rustfmt checks on all modified crates**
  - Run: `cargo clippy -p agent -p tools -p shell -p acp -p tandrio --all-targets --message-format short -- -D warnings && cargo fmt --check`
  - Expected: Exit code 0 with zero warnings and clean formatting.

- [ ] **Step 4: Commit final verification tests**
  - `git add crates/shell/tests/subagents.rs crates/tandrio/src/session_ui_tests.rs crates/tandrio/src/tui/app/tests/subagents.rs && git commit -m "test(subagents): add end-to-end acceptance coverage for steer-only subsession, list_agents, and /agents"`
