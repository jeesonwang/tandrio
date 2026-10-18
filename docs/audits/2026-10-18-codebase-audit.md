# Nanobuild 代码库深度审计记录

日期：2026-10-18。审计基线：`d59b822ac367ee61f91ea81bcb7f8fd4eb2bd501`。

本次覆盖全部 9 个 workspace crate，结合调用图、实际入口、全仓引用、测试输入及断言审计遗留代码。清理无运行入口的私有实现、无读取状态和重复依赖声明；删除 3 个只验证旧实现的测试，合并 1 段重复场景，新增 3 个回滚故障测试。实际修复检查点回滚遗漏、工具链版本不兼容及一处测试释放信号的竞态，并修正一项过期的跨后端测试期望。后续已完成全部 31 处 Clippy 告警修复，严格检查及全量回归通过。

审计开始时 `rust-toolchain.toml` 已有新增 `rust-analyzer` 的用户修改，另有两份未跟踪的 ACP 设计及计划文档。审计相关提交应排除该组件配置和两份 ACP 文档；工具链仅提交 Rust 1.88.0 版本修复。

## 删除依据与保留的运行路径

下表的“删除项”均先核实调用关系和源码引用，再实施删除。未把调用图中的零连接直接视为删除证据。

| 删除项 | 不再需要的证据 | 保留的运行路径与覆盖 |
| --- | --- | --- |
| `permission_ui.rs` 的 `PermissionSlot`、`PermissionQueue`、`permission_agent_id` | 全仓只有该实现内部自引用，没有构造入口；所在模块私有，`lib.rs` 没有导出这些类型 | 权限队列由 `SessionRuntime.active_ask/queued_asks` 和 `session_ops.rs` 接管；保留 `subagent_view_permission_queue_keeps_both_and_survives_parent_turn`、`subagent_view_drop_only_child_ask_clears_card`、`subagent_view_unload_drops_child_asks_without_deny` 等真实入口测试 |
| `tui/app/paint_line.rs` 的 `paint_running_tool`、`paint_tool_status` | 前者只有定义；后者仅由 2 个旧 helper 测试调用，生产绘制已使用 `SpanRole` 和 `compose_style_with_theme`；旧的“标题一直为 FG”预期也不符合当前选中及展开语义 | 保留 `activity_focus_from_read_to_search_restores_semantic_colors`、`activity_unselected_status_is_not_dimmed`、`activity_expanded_group_header_stays_bright_when_unselected`、`activity_running_and_failed_keep_status_colors_together`、`edit_headers_keep_running_and_failed_suffixes` |
| `tui/render.rs` 的 `render_footer` | 只有 2 个本文件测试调用；真实状态及操作行由 `tui/app/chrome.rs` 构建。同名的 modal footer 属于另一函数，没有删除 | 保留真实 view 的 `ux_footer_keeps_context_actions_and_permission_mode`，覆盖 Queue、Steer、always-approve、Send now、Save；保留 `compose_status_line` 的宽度等边界测试 |
| `QueueEditSession.original` | 只有 `begin_queue_edit` 写入和测试构造，无读取 | 保留真正用于恢复编辑内容的 `stash` 和全部队列编辑、取消、图片 span 测试 |
| `RenderToolMember`、`RenderToolContext.members/width`、`RenderedToolBody.member_ranges` 及无效传参链 | 所有 renderer 都不读取这两个 context 字段；`member_ranges` 唯一赋值是 `Vec::new()`，对应成员查找和锚点改写分支恒不可达 | 保留 ToolOutput 到 ToolDisplay 的锚点转换、真正的活动分组与成员标识；保留 `structured_read_anchors_roundtrip_and_survive_resize`、`structured_group_anchor_keeps_member_when_an_earlier_read_finishes`、`grouped_member_anchor_survives_earlier_tool_completion` 等测试 |
| `NoticeWake.seq` | 唯一消费路径 `SubagentManager::take_notices` 只读取 `agent_id`，没有 seq 读取或序列化 | 保留 `NoticeBoard.announced.insert(seq)` 去重及通知消费、终态、截断测试 |
| `InFlightSkillsReload.join` | 只存储，不 await、abort 或读取；原来 drop 时也只是 detach | 显式 `drop(tokio::spawn(...))` 保持生命周期；完成仍由 mailbox、epoch 和 cancellation 检查控制；保留 reload 延迟发布和取消测试。真正会 abort/await 的 `InFlightExtension.join` 保留 |
| `SubagentParent.permission/file_lock/parent_path` | 三个私有字段只有构造赋值，无读取或解构；实际权限和文件锁由 `ChildSessionFactory` 独立持有并使用 | 保留 factory、全部 subagent 测试及 `from_session` 的 file lock 可用性检查，不改变构造错误契约 |

同时删除 `SessionActor.agent`、`SessionHandle.permission` 上过时的 `dead_code` 抑制，保留实际字段。修正环境上下文分支两处未使用变量；将删除旧绘制 helper 后仅测试使用的 `OK` 导入限制到 `cfg(test)`。

## 测试清理与覆盖映射

完整删除的 3 个测试是：

1. `tui::app::tests::session::successful_read_dims_only_marker_and_keeps_label_and_summary_readable`。
2. `tui::app::tests::activity::failed_tool_keeps_label_readable_and_red_suffix`。
3. `tui::render::tests::footer_includes_steer_mode`。

它们只验证已经退出生产路径的旧 helper，替代覆盖见上表。没有删除任何失败测试以处理本次测试基线的失败。

`tui::render::tests::footer_queued_and_modes` 改名为 `permission_mode_notices_and_cycle`，仅删除对旧 `render_footer` 的断言，保留权限通知、权限模式循环的全部有效断言。

`read_file_and_search_replace_run_honor_read_guard` 改名为 `read_file_run_honors_read_guard`，去掉跨工具重复的 SearchReplace 半段。它与专属 `search_replace_run_does_not_read_denied_env` 都使用 `.env=SECRET=1`、`Deny Read **/.env`、Preview 阶段的相同 read/write guards，以及相同的替换参数。专属测试保留 permission denied 和磁盘未变化断言，并补入原组合测试独有的 `!result.ok`。ReadFile 自己的失败、内容不泄露、无图片断言均保留。

完整测试体的正文归一化扫描未发现可直接据此删除的完全重复项。JSON 与 SSE、401 与 403、不同换行、流输出前后失败等相似测试覆盖不同分支，全部保留。该扫描只用于筛选线索，不是 Rust 语义等价证明。

## 重复依赖声明

以下 18 条 dev dependency 与同一 manifest 的普通 dependency 声明完全相同。普通依赖本身仍保留：

| Manifest | 删除的重复开发依赖 |
| --- | --- |
| `crates/agent/Cargo.toml` | skills |
| `crates/mcp/Cargo.toml` | tools、serde_json、tokio-util |
| `crates/nanobuild/Cargo.toml` | async-trait、clap、agent、chat、mcp、shell、skills、tools、protocol、tokio、tokio-util |
| `crates/shell/Cargo.toml` | tokio-util、protocol |
| `crates/skills/Cargo.toml` | sha2 |

保留增加额外 feature 的 sampler/test-util、tokio/net 等声明。清理前后分别执行 `cargo metadata --format-version 1 --all-features --locked --offline`，对比全部 resolve node 的包 ID、依赖目标和启用 feature：389 个包完全相同，`Cargo.lock` 没有修改。

## 真实问题与修复证据

### 无原检查点文件时的回滚

事务开始时不存在 `.rewind_points`，`apply_points` 的 rename 成功后、journal 的 `points_applied` 写入前发生失败：原 `rollback_impl` 只检查 `points_applied` 或是否有备份，因此实时回滚及崩溃恢复都可能留下新 sidecar。

修复在 `crates/chat/src/rewind_txn.rs` 复用已有 `session_artifact_already_replaced`，通过 staging tmp 消失且目标出现识别未标记的替换，然后使用现有恢复逻辑恢复原来“文件不存在”的状态。共享 helper 的契约没有改变。

新增并保留：

- `transaction_rolls_back_when_points_rename_fails`：正式使用此前未使用的 rename 前故障 hook，验证文件、会话及检查点恢复，以及后续消息继续写入原 JSONL。
- `transaction_rollback_removes_new_points_after_post_rename_failure`：覆盖无备份时的实时回滚。
- `crash_recovery_removes_new_points_after_post_rename_failure`：直接调用 journal 恢复路径，覆盖无备份时的崩溃恢复。

首版 live 测试忽略了 `ChatStateHandle::load` 会自动补建检查点，已纠正 fixture：加载后模拟 sidecar 被删除，并在 prepare 前确认不存在。随后在原生产代码下重新运行 `cargo test -p chat --lib new_points_after_post_rename_failure --locked --offline`，live 与 crash 两项均在“原文件应不存在”的断言失败；修复后 38 项 rewind 测试通过。首版 fixture 的失败不作为 Bug 证据。

因此保留 `txn_fault::fail_points_rename` 故障入口，清除它和所在测试模块已无必要的 `dead_code` 抑制。未把“暂时没有调用”误当作故障测试入口不再有价值。

### 工具链与锁定依赖不兼容

默认 Rust 1.85.0 执行 `cargo test --workspace --locked --offline` 在编译前失败：globset、ignore、rmcp 及 ICU 等锁定包要求 Rust 1.88。将工具链固定到本机已安装并验证的 1.88.0，同步两份 README，保留用户增加的 rust-analyzer。没有通过降级依赖或忽略 rust-version 掩盖错误。

### 过期的 Messages 测试期望

沙箱外基线中 `pipe_call_ids_round_trip_from_terminal_and_incremental_outputs` 失败，Messages 分支实际产生 `a_fc_one`，测试错误地要求 `a|fc_one`。追踪后确认现有 `MessagesToolIdMap` 按请求统一规范化 ID 并防止碰撞，protocol 的 `messages_tool_ids_are_normalized_together_and_do_not_collide` 另有独立覆盖。

保留该测试所有 terminal/incremental、item ID、后端组合，以及内部原始 ID 和 call/result 配对断言，仅把 Messages 的预期写成独立字面值 `a_fc_one/a_fc_two`；Responses 和 Chat Completions 继续要求原 ID。[Messages 工具调用文档](https://platform.claude.com/docs/en/agents-and-tools/tool-use/handle-tool-calls)也明确结果以对应调用 ID 配对。

### 子代理准入测试的释放信号竞态

首次全 feature 全量运行中，`subagent_spawn_admission` 在 `factory entered` 等待处超时，其他 3174 项通过；同一已编译测试单独运行通过。这项失败完整保留在首次全量日志中，没有因单独重跑成功而忽略。

`mark_subagent_taint_precedes_factory` 的 parent actor 先发送 `started.notify_one()`，随后才创建 `release.notified()`。多线程测试可能在两者之间调用 `hold_release.notify_waiters()`；该广播不保存 permit，因此 actor 会错过释放通知。该 release 对象在本场景只有一个等待者，改成 `notify_one()` 可在等待者尚未注册时保存 permit。保留全部 ordering、taint、factory count 断言及原 3 秒 timeout，没有延长超时、跳过或删除测试。

独立复审核对了本机实际依赖 Tokio 1.53.1 的 `sync/notify.rs`：`notify_one` 无等待者时保留 permit，`notify_waiters` 不保留。factory 的 entered 通知本身已经使用 `notify_one`，不是本次修改目标。

该竞态窗口在 HEAD 已存在，符合首次失败表现；没有记录当次线程调度，不能证明它是该次超时的唯一原因。修复后的聚焦测试通过，随后重新执行同一全量命令。

## 保留项目与审计边界

- Serde/schemars 字符串属性、trait 动态分派和子测试模块 `use super::*` 会造成图漏边。`default_true`、`is_false`、schema default、`key/key_mod/tiny_png` 等均有真实消费者，保留。
- `launch_plan`、`ChatRewindGuard::txn_id`、`replace_items_keeping_last_route`、`McpClient::refresh_tools/stderr_tail` 等公开 API 即使没有仓内生产调用，也不足以证明没有下游使用，保留；其弃用与移除需要单独确认兼容性契约。
- `TranscriptEntry::SubagentNotice` 和有效的 `ConversationItem::SubagentNotice` 历史恢复兼容路径保留。
- `anchored.rs` 未被测试调用的 rename/unlink 故障 hook 保留。它们可能提示缺少故障覆盖，目前没有证据证明对应场景不再需要，也没有确认其运行 Bug。
- 两个 `#[ignore]` 的 MCP 环境 probe 是普通测试在受控子进程中主动执行的入口，不是失效测试，保留。
- 历史设计文档和计划不是运行代码，不按旧命名或日期批量删除。

结构审计使用 codebase-memory 的有界 Auditor 流程：精确符号搜索、双向 trace、snippet、逐文件 coverage，再用源码与全仓 `rg` 核对宏、公开导出、字段读写和测试入口。六个核心 crate 完整分页检查了 1498 个函数及 337 个方法；图结果只用于找候选。初始 generation 为 `2026-10-14T10:22:27Z`，修改时自动刷新；证据路径未报告索引缺口，变更文件同时核对实际 diff。通用名字仍可能误连，未把图中无记录缺口解释为全仓绝对完整。

本次按测试行为和保留断言核对覆盖，没有采集行覆盖率百分比。运行环境为 macOS arm64；Linux/Windows、真实外部模型和远程 MCP 没有实机验证。

## Clippy 告警修复

全部 31 处告警已解决，工作区所有 target、所有 feature 的严格 Clippy 检查退出 0，诊断为 0 告警、0 错误。没有新增 `allow` 或 `expect`，没有删除测试或弱化断言，公开 API 保持不变。

修复前 Rust 1.88 的完整日志有 32 条诊断输出，其中同一 `render.rs` 诊断在 lib/lib-test 重复一次，去重为 31 处、16 个文件、15 类。独立复审逐项对照 HEAD，确认对应源码在审计基线已存在；没有推断旧 1.85 版本也会输出相同集合。下表保留修复前的文件位置，便于核对全部处理范围。

| 文件 | 诊断与位置 |
| --- | --- |
| `tools/src/changes.rs` | 111、121：type_complexity |
| `tools/src/tool.rs` | 163：question_mark；168：manual_unwrap_or_default |
| `mcp/src/adapter.rs` | 115：当前工具链不认识既有 clippy::manual_is_multiple_of 属性 |
| `chat/src/images.rs` | 21：uninlined_format_args |
| `shell/src/host.rs` | 285：too_many_arguments |
| `shell/src/session/changes.rs` | 312、348、1344：field_reassign_with_default；608：question_mark；1083、1101：redundant_closure；1440：map_entry；3258：drop_non_drop |
| `shell/src/subagents/manager.rs` | 1065、1093：too_many_arguments；2837：nonminimal_bool |
| `nanobuild/src/tui/app/frame.rs` | 391：if_same_then_else；1216：explicit_counter_loop |
| `nanobuild/src/tui/app/mouse_selection.rs` | 127：question_mark；151：double_ended_iterator_last |
| `nanobuild/src/tui/app/viewport_render.rs` | 186、343、344：needless_borrows_for_generic_args |
| `nanobuild/src/tui/rail.rs` | 183：too_many_arguments |
| `nanobuild/src/tui/render.rs` | 2710：uninlined_format_args |
| `nanobuild/src/tui/transcript.rs` | 2057：too_many_arguments |
| `nanobuild/tests/mcp_config.rs` | 297：uninlined_format_args |
| `nanobuild/src/tui/app/tests/size_regressions.rs` | 147：double_ended_iterator_last |
| `nanobuild/src/tui/app/tests/rail.rs` | 744：uninlined_format_args |

上表路径均位于 `crates/`，行号是本轮修复前的位置。修复方式如下：

- 使用精确的私有 `WriteFault` 类型别名消除重复复杂签名；用 `?` 和 `unwrap_or_default()` 保留原 Option 与 JoinError 处理结果。
- 将 5 个私有多参数函数的相关输入整理为 `SessionHandles`、`ResidentFollowup`、`RailContent`、`RailLayout`、`SubagentRowState`；保留原参数值、捕获快照时机、锁与 await/drop 顺序、侧栏布局退让顺序。
- 使用结构初始化、BTreeMap entry、等价布尔条件和格式捕获；只读过滤器改用 `next_back()`，计数循环改用 `enumerate()`。测试中用局部作用域替代对无 Drop 类型的显式 drop，保留原结束位置。
- 移除 MCP 中当前工具链不认识的旧 lint 豁免，改用 `is_multiple_of(4)`；该方法已用固定的 Rust 1.88 编译验证。

本轮增量限于上述 16 个 Rust 文件。独立只读复审逐项核对修改前后源码、全部参数映射及测试断言，未发现确定回归。没有为等价写法新增镜像测试，保留原有 3175 项测试并完成全量运行。

## 验证结果

| 检查 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | 通过 |
| `git diff --check` | 通过 |
| `cargo test -p chat --lib rewind::tests:: --locked --offline` | 38 passed，0 failed |
| `cargo test -p shell --test subagents subagent_spawn_admission --all-features --locked --offline` | 修复测试同步后 1 passed，0 failed |
| `cargo test --workspace --all-features --no-fail-fast --locked --offline` | Clippy 修复后完整运行退出 0；74 个 harness 汇总 3175 passed，0 failed，2 ignored；包含 workspace 的 doc tests |
| `cargo metadata --format-version 1 --all-features --locked --offline` 前后对比 | 389 个包的解析依赖目标及启用 feature 完全相同 |
| `cargo clippy --workspace --all-targets --all-features --locked --offline --message-format=json -- -D warnings` | 修复后退出 0；0 告警、0 错误，31 处告警全部消除 |

两个 ignored 测试是 `mcp_environment_probe` 和 `mcp_reload_environment_probe`；普通集成测试使用 `--ignored --exact` 在配置受控的子进程中调用它们，未删除或新增 ignore。最终测试数量按各 harness 的结果行汇总，不另重复计入这些子进程探针。

最初默认沙箱禁止本机端口监听，造成 MCP HTTP 测试的 PermissionDenied。随后获准在允许 loopback 和 fixture 子进程的同机环境运行完整测试，没有把环境失败误判为可删测试。首次全量的 1 项准入测试超时也如实记录；修复同步窗口后才取得上表的完整通过结果。

独立只读复审覆盖了所有实际删除、替代测试映射、Messages ID 期望、回滚修复及最终测试同步修复，未发现确定的新行为回归。未采集定量行覆盖率，不将测试通过表述为覆盖率百分比不变。

本次本地日志可供复查：

- `/private/tmp/nanobuild-audit-baseline.log`：Rust 1.85 与锁定依赖不兼容。
- `/private/tmp/nanobuild-audit-baseline-unrestricted.log`：原 Messages 测试期望失败。
- `/private/tmp/nanobuild-audit-chat-corrected-red.log`：正确 fixture、原生产代码下 live/crash 两项真红。
- `/private/tmp/nanobuild-audit-chat-final-green.log`：38 项回滚测试通过。
- `/private/tmp/nanobuild-audit-workspace-final.log`：首次全量 3174 passed、1 failed、2 ignored。
- `/private/tmp/nanobuild-audit-spawn-fixed.log`：释放信号修复后的聚焦通过。
- `/private/tmp/nanobuild-audit-workspace-verified.log`：最终完整重跑 3175 passed、0 failed、2 ignored。
- `/private/tmp/nanobuild-audit-clippy-final.log`、`/private/tmp/nanobuild-audit-clippy-strict-final.log`：上轮清理后、Clippy 修复前的完整告警与严格检查失败。
- `/private/tmp/nanobuild-clippy-before.jsonl`：本轮重新确认的 31 处初始诊断。
- `/private/tmp/nanobuild-clippy-after.jsonl`、`/private/tmp/nanobuild-clippy-after-build.log`：本轮严格 Clippy 退出 0，0 告警、0 错误。
- `/private/tmp/nanobuild-clippy-tests.log`：Clippy 修复后完整回归 3175 passed、0 failed、2 ignored。
- `/private/tmp/nanobuild-clippy-review.md`：本轮 16 文件增量的独立只读复审。

详细取证过程另保存在 `/private/tmp/nanobuild-audit-{ui,shell-tools,core,lint}-evidence.md`。临时日志不是长期构建产物；删除依据、修复条件、测试名称和命令已完整保留在本记录中。
