# ACP 验收流程优化与剩余验收 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: 默认使用 `superpowers:executing-plans` 逐任务执行；只有用户在执行会话明确选择且环境允许时，才改用 `superpowers:subagent-driven-development`。任务内复选框用于记录实际执行，不表示本计划编写时已完成。

**Goal:** 在不缩减原 24 组交付合同的前提下，复用有效证据，按阻塞项和受影响范围修复、回归，最后对一个固定版本完成完整 ACP 验收。

**Architecture:** 以原 spec 和原 24 组覆盖表为合同；以一份证据索引连接已有测试、真实交互和待补缺口。修复阶段只运行针对性 RED/GREEN 及受影响回归，代码和驱动稳定后才冻结最终版本并执行一次完整签收；阶段结果与最终结果分开。

**Tech Stack:** Rust/Cargo 1.88、Cargo.lock、Tokio、锁定 ACP SDK 3.3/schema 1.11、Python 3 驱动、本机 macOS、禁网本机 Docker Linux。

**Spec:** `docs/superpowers/specs/2026-10-14-acp-agent-design.md`；完整要求和原任务分别见 `docs/superpowers/plans/2026-10-23-acp-finalization.md`、`docs/superpowers/plans/2026-10-14-acp-agent.md` 的“Spec 验收覆盖表”。

## Global Constraints

- 继续使用 `/Users/wjs/work/ossp/tandrio/.worktrees/acp-agent` 的 `codex/acp-agent` 工作树；保留已有改动、未跟踪文件及 `scripts/**/__pycache__/`。不 reset、stash、清理或覆盖他人改动，不 push/merge。
- 原 spec 的 24 组、v1/v2、真实 IDE/provider、共享 terminal-only、remote helper、完整 workspace 测试和严格 Clippy 范围不变。可以提前报告内部阶段结果；若要推迟或取消原要求，必须由用户明确决定，不能将阶段通过改称最终通过。
- 原始合同数值保持：内容总预算 512 MiB；outbox 1024 项/128 MiB，其中控制保留 32 项/256 KiB 包含于总额；frame 128 MiB；单图 32 MiB、总 raw 64 MiB、20 图、文本 2 MiB、metadata 4 MiB、256 块；每连接 16 驻留会话/4 前台，每会话 16 交互/每连接 64 reverse RPC；输出停滞 30 秒、清理软 5 秒/硬 30 秒。具体上下文以原计划为准，不以缩小输入或放宽期限通过测试。
- 写出、进程退出和资源退休必须基于实际回执或确认；超时、取消和 Future Drop 不等于物理完成。不得以全局 `allow`、删除断言、改变默认并发或隐藏失败充当通过。
- 原已拒绝的 stdio `Reaper::retry` 恢复补丁和输出合并候选不重建、不重试，也不通过其他路径绕过拒绝。若无实质不同且可被正常审核的安全方案，记 `BLOCKED`，继续无依赖任务。
- 本地可用 fixture 优先；只使用已授权的真实 IDE/provider 和本机 Docker。不得输出凭据或请求正文；环境或自动审批不允许时保留 `BLOCKED`，不通过扩大权限或转向其他主机绕过限制。
- 项目指令与现有代码约定冲突时，默认遵循现有代码并在报告中指出；只有用户明确要求按指令修改现有代码时才反向处理。不能因此悄然改写原安全或验收合同。
- 一个执行者写生产代码；当前会话与本计划的编写只创建本计划。执行方式如需变化，由用户在执行会话决定。
- 生产修复按任务边界做独立 spec 与 quality 审核；同一稳定改动可由一次审查看完两方面，不对每条测试重复审查。最后再审核整分支；未完成审核的修复不得记为最终签收。
- 固定 Rust/Cargo 1.88 和 `--offline --locked`；同一个工作树、工具链及 profile 复用自己的 target。不同工作树不得共用 target。阶段运行记录实际源码快照和环境；最终证据仅归属于冻结的 `verified_revision`。
- **用户终端执行（已由用户决定）：**最终 workspace/all-targets 测试、严格 Clippy、最终二进制构建、Docker/Linux 用例，以及任何因代理沙箱不允许本机回环、Unix socket、PTY 或进程查询而无法运行的命令，由执行者生成可审计脚本，用户在自己的终端运行并交回日志。执行者不以 `BypassSandbox` 或其他方式自行绕过沙箱。2026-11-02 沙箱内全仓运行的 250 项失败主要源于此类限制，只作历史输入，不作产品失败结论。代理沙箱内可以跑通的定向测试仍由执行者直接运行。
- 测试任务先运行已有能复现的原始用例；确需新行为时先增加具体回归、确认失败，再做最小修复和 GREEN。已有足够证明力的回归不复制成镜像测试。

## Review Focus

1. 失败或阻塞的物理 writer 仍持有资源时，不能提前返还预算或报告写出；通知乱序和自动取消不得错认 ticket。任务 2、2A、2B 用真实 pipe/Gateway 和原退休失败测试覆盖。
2. 特殊历史行和重复追加不得超预算、丢行或改变错误语义；任务 3、4 用现有 `once_*` 和真实预算夹具覆盖。
3. 未授权的远端父目录不可读取，但已授权范围内的忽略规则仍须生效；任务 6 保留两类反例。
4. v1/v2、请求/通知及反向请求不能互借证据；不适用项必须有对应合同依据，任务 7 检查反例。
5. 长标识、满预算及多会话并发下，来源、回执和结果不得串用；任务 4、5 的现有真实 Gateway 与默认并发回归覆盖，未覆盖的长 session ID 单独补测。

---

## 文件与产物

| 路径 | 责任 |
| --- | --- |
| `docs/superpowers/specs/2026-10-14-acp-agent-design.md` | 不改写的 24 组合同和能力边界 |
| `docs/superpowers/plans/2026-10-14-acp-agent.md` | 原 24 组到测试入口的映射；本计划表格是执行索引，不替代完整合同 |
| `docs/superpowers/plans/2026-10-23-acp-finalization.md` | 原修复范围、冻结版本和验收规则；只在确需同步状态时修改 |
| `docs/acp/verification.md`、`docs/acp/interop.md` | 保留旧记录并补可核验的阶段说明；真实测试与 fixture 分开 |
| `crates/acp/tests/common/method_executor.rs`、`method_executor_contract.rs`、`method_executor_live.rs`、`method_cases/` | 现有方法证据的适用性、真实请求和效果关联；只做必要的有限扩展 |
| `crates/acp/src/{stdio,session,processing}.rs`、`crates/shell/src/session/processing.rs` | 物理回执、root 来源和预算的相关实现及库内回归 |
| `crates/chat/src/projection.rs` | journal 预算、去重、解析、持久化及其 `once_*` 回归 |
| `crates/acp/tests/{v2_updates,subagents}.rs`、`crates/tools/tests/remote_grep.rs` | 原始压力、并发、远端授权失败用例；不改变原阈值 |
| `scripts/acp_interop.py`、`scripts/tests/test_acp_interop.py`、`crates/acp/examples/reference_client.rs` | 本地真实 Agent 与官方 SDK 驱动；分别记证据 |
| `evidence/acp-acceptance-20261105/`（执行时创建） | 工作树中非 `/private/tmp` 的本地证据目录；不自动 `git add` 原始日志。`index.md` 是唯一动态索引，包含脱敏结果、日志位置及 hash，完整原始输出仅在确认无秘密后保留 |

`evidence/` 是本地未跟踪产物，不因所在目录而自动进入 Git；最终需向用户报告其位置和备份状态。冻结后的报告/日志是验收输出，不修改已冻结的代码、测试驱动或静态文档输入；若之后需把报告单独纳入版本控制，应明确区分报告提交和被验证的代码提交。

## 证据接口与状态

每条证据以 `case_id` 标识，索引字段固定为：`组/方法/版本/方向/适用性/合同或断言/命令或交互/代码版本与必要的 diff hash/工具链与能力环境/实际结果/日志路径与 SHA-256/覆盖限制`。同一日志可以关联多个**实际运行并被其断言覆盖**的合同；不能用 v1 代替 v2、mock 代替 IDE、同号 ID 代替反向请求证据，或把旧快照绿测写成最终绿测。

各单项使用 `PASS`、`FAIL`、`BLOCKED`、`NOT_RUN` 或 `N/A`；`N/A` 必须注明锁定 schema/明确合同和具体版本与方法。组状态只有所有适用合同都在 `verified_revision` 上有足够的最终证据、且未验证项为零时才是最终 `PASS`；其余显示 `PARTIAL`、`FAIL` 或 `BLOCKED`。报告分别统计实际通过、有效 N/A、失败和未验证，不把 70/480 当产品进度。

## 固定命令环境

执行时先核对 1.88 工具链和当前工作树；以下命令从该工作树执行。target 专属于本工作树（目录名含 `acp-agent`），首次使用为冷编译；之后在同一工作树和相同工具链/profile 下复用，不复用其他工作树或隔离副本的产物（历史上 `/private/tmp/acp-notify-ticket-validation-20261103` 副本曾使用本工作树 `target/`，不再沿用该做法）。

代理每条命令运行在新的 shell 中，`export` 不会跨命令保留。任务 0 将以下内容写入 `evidence/acp-acceptance-20261105/env.sh`（只含路径和构建选项，不含凭据），之后每条命令先 `source` 该文件：

```bash
# evidence/acp-acceptance-20261105/env.sh
export ACP_WORKTREE=/Users/wjs/work/ossp/tandrio/.worktrees/acp-agent
export ACP_RUST_BIN=/Users/wjs/.rustup/toolchains/1.88.0-aarch64-apple-darwin/bin
export PATH="$ACP_RUST_BIN:$PATH"
export RUSTC="$ACP_RUST_BIN/rustc"
export CARGO_TARGET_DIR=/private/tmp/tandrio-acp-agent-target-20261105
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0
export ACP_EVIDENCE_DIR="$ACP_WORKTREE/evidence/acp-acceptance-20261105"
```

```bash
source /Users/wjs/work/ossp/tandrio/.worktrees/acp-agent/evidence/acp-acceptance-20261105/env.sh
cd "$ACP_WORKTREE"
rustc --version
cargo --version
```

任务 10 另建 `final-env.sh`（见该任务），冻结后的命令只 source 它，不与本文件混用。

运行命令前记录完整命令、开始/结束时间及退出码；只需在一次执行中保留一份原始日志和摘要。`--nocapture` 和 `--no-fail-fast` 不改变断言；单线程只可用于诊断，不作为默认并发最终证据。

### Task 0: 建立基线、证据索引和环境预检

**Files:** 读取 `docs/superpowers/plans/2026-10-23-acp-finalization.md`、`.superpowers/sdd/2026-10-23-acp-finalization/task-9-evidence/recovery-handoff-20261101.md`、两个 `local-validation-20261102/`、`local-validation-20261103/`；创建 `evidence/acp-acceptance-20261105/index.md`。

**Interfaces:** 消费原 spec、历史日志和当前工作树；产出上节定义的 `case_id` 索引、阻塞清单、工具链/环境表，供任务 1–10 引用。

- [ ] 执行 `git branch --show-current`、`git rev-parse HEAD`、`git status --short`、`git diff --check`；保留未跟踪目录清单。对未提交源码记录 `git diff --no-ext-diff --binary | shasum -a 256`，如果有已暂存内容另记录 cached diff hash；属于本次测试输入的未跟踪源码逐个记录路径和 hash。不能把 HEAD 冒充未提交快照，也不读取无关未跟踪文件。当前 HEAD 为 wip 提交，另有约 37 个已跟踪文件（约 6000 行）未提交、本计划文件未跟踪；将该规模登记到索引，供任务 10 的整分支审核界定范围。
- [ ] 创建证据目录和上节 `env.sh`；在 `.git/info/exclude`（本地、不改已跟踪 `.gitignore`）加入 `/evidence/`，防止任务 10 选择提交时误纳入证据。用 `git check-ignore -v evidence/acp-acceptance-20261105/index.md` 确认生效。
- [ ] 检查计划引用的 `/private/tmp/acp-final-acceptance-20261023/` 是否存在，并仅在项目已有证据目录和已知交接路径查找副本。没有原报告时，在索引中标明缺失；以现存 spec、原覆盖表及日志逐条建立可核验清单，不猜测原报告内容。仅缺原报告的核对项标 `BLOCKED`，其余任务继续。
- [ ] 在 `index.md` 建立原 24 组、方法证据、当前失败及已验证内容的入口，链接现存原始日志；先复制或摘录需长期保留的**脱敏**证据到上面的本地目录，记录 hash，不能只指向易失的 `/private/tmp` 或被忽略的 `.superpowers`。原始日志含敏感内容时只留脱敏摘要和受控原位置，不复制秘密。
- [ ] 预检 Rust/Cargo 1.88、离线依赖、`python3`、`rg`、本机回环/Unix socket/PTY 及 Docker 是否可用；测试实际需要的权限和真实 IDE/provider 可用性分项登记，不暴露配置或凭据。已知旧 Linux runner `/private/tmp/acp-remediation-linux-run.py` 目前缺失；不要把旧 runner 路径写成当前可执行。若 Docker 镜像或权限不可用，标该项 `BLOCKED`，不联网拉取或改变系统设置。沙箱内预检不通过的能力（回环、Unix socket、PTY、进程查询、Docker）不等于本机不可用，登记为“需用户终端执行”，由任务 10 的用户执行脚本覆盖。
- [ ] 索引记录 2026-11-03 的阶段事实：root 回执 48/48、相关合批 137 项、长输出失败、subagents 50/52、ACP lib 107/108 且 1 ignored、remote grep 21/22、方法 70/480 已记录含 N/A。它们是历史输入，不是当前最终 PASS；真实 IDE 和真实 provider 的已完成阶段场景也分别列出。
- [ ] **完成条件：**每个原报告缺失项有明确状态；已找到的日志 hash 可重算；用户已有工作树内容未被改动；无需执行全仓测试即可进入任务 1–6。

### Task 1: 先梳理 24 组和方法维度，停止重复造证据

**Files:** `evidence/acp-acceptance-20261105/index.md`；读取 `crates/acp/tests/fixtures/method_manifest.json`、`crates/acp/tests/method_cases/`、原计划覆盖表和已有 `method_*_evidence.rs`。

**Interfaces:** 消费任务 0 的 `case_id` 索引；产出每组合同→已有测试/真实交互→缺口、以及 60 行按版本/方向区分的方法适用性清单，供任务 7、9、10 使用。

- [ ] 对照本计划末尾 24 组入口表和 spec 原文，为每个子合同关联现有测试或真实日志；先标识运行版本、观察到的输入/效果及其限制。仅当测试的断言实际覆盖多个子合同，才让一条证据关联多个子合同。
- [ ] 为方法的八个维度分别判断适用性，并标注请求/通知、客户端/Agent 方向及版本；例如普通请求的“零响应”与没有 session 参数的初始化方法的“未知会话”均需各自的合同理由。能力、取消和安全维度不能因为难测而直接标 N/A。
- [ ] 对未接入方法登记器但已存在的 `method_prompt_cancel_evidence`、`method_file_reverse_evidence`、`method_terminal_reverse_evidence`、`method_elicitation_reverse_evidence`，逐项核对真实 wire、效果、能力和版本；符合条件的列为候选证据，缺证明的才进入任务 7 补测。
- [ ] **完成条件：**所有 24 组和声明方法均能定位到合同、已有证据或明确缺口；登记器现有 70/480 不改变为产品完成百分比；不因旧快照或仅手填状态而产生最终 PASS。

### Task 2: stdio 物理所有者与退休失败

**Files:** 检查 `crates/acp/src/stdio.rs`；验证 `crates/acp/tests/stdio_budget_accounting.rs`、`crates/acp/tests/output_deadline.rs` 和现有实际 pipe 夹具；仅在找到经允许的不同方案时修改相关文件。

**Interfaces:** 消费任务 0 中当前 `stdio_outer_thread_panic_keeps_the_original_blocked_io_owner_paid` 失败；产出真实 owner 退休后才返还额度、Written 只来自物理写出的证据，供组 8/22 使用。

- [ ] 不修改原测试，运行 `cargo test --offline --locked -p acp --lib stdio::tests::stdio_outer_thread_panic_keeps_the_original_blocked_io_owner_paid -- --exact --nocapture`；记录是否仍返回 `WouldBlock`，不得把测试启动失败称 RED。
- [ ] 对照 `stdio_unknown_retirement_panic_keeps_actual_blocked_owner_and_other_io_progresses`、`stdio_real_worker_panic_becomes_io_error_and_preserves_actual_retirement`、真实 pipe 和慢写测试，画出 owner、worker 与回执谁负责退休的现有边界；明确不能复用已拒绝的候选。
- [ ] 若存在实质不同且可正常审核的窄方案，先补最小反例：外层异常时原阻塞 owner 的实际 FD/额度仍存活、其他 I/O 可推进、真实退休后恰好释放一次；不改真实 pipe/回执断言。若无法提出符合约束的方案，登记 `BLOCKED`、理由和测试日志，转任务 3，不编造通过。
- [ ] 修复后运行上述原测试和 `cargo test --offline --locked -p acp --test stdio_budget_accounting --test output_deadline --no-fail-fast`；必要时单独运行 ignored 的真实 helper 并记录环境。完成条件为原失败和物理写出相关回归通过，且未改变既有所有权合同。

### Task 2A: 通知 ticket 与实际帧一一对应

**Files:** `crates/acp/src/{transport,sdk_transport,gateway,session_receipt_tests}.rs`、`crates/acp/tests/{receipt_lifecycle,connection,connection_owner_accounting}.rs`；仅当确认现有 SDK 接口不能传递真实身份时检查 `vendor/acp-sdk/` 的最小接缝。

**Interfaces:** 消费 `local-validation-20261103/acp-notification-ticket-order-repro-20261103.log`、`acp-cancel-notification-ticket-baseline-20261103.log` 及独立审查记录；产出每个真实 Written ticket 只确认其实际写出的帧，供组 3/8/18/20/22 使用。

- [ ] 历史 RED 测试源码未保留在工作树或证据目录，只有日志；以下按日志**重写**，沿用历史名并放回原模块 `session::receipt_owner_tests`（`crates/acp/src/session_receipt_tests.rs`）。用真实 Gateway 和可控 barrier 重写 `concurrent_notification_ticket_waits_for_its_own_actual_frame`：A 已预留但未进入发送队列，B 先送达时 B 的 ticket 可确认、A 不得 Written；再放行 A 并要求其实际帧及 ticket 确认。先确认当前实现 RED，若行为已变化如实记录新结果。
- [ ] 重写历史 `cancel_frame_cannot_confirm_an_unsubmitted_notification`（基线日志 `acp-cancel-notification-ticket-baseline-20261103.log`），并按 v1/v2 分别覆盖；另补新用例 `business_notification_can_finish_before_delayed_cancel_enqueue`。两者：交换自动取消和业务通知的准入/物理写出顺序，验证取消不能确认业务 ticket、业务帧实际送达后也不应被延迟的取消永久阻挡。
- [ ] 核查同一连接的 batch、多连接相同 ID、公开 legacy hook 和 raw Channel 直接帧；只按**实际来源和物理帧**绑定所有者。先前依赖队列顺序/内容猜测的隔离候选没有覆盖全部路径，不得直接当作修复。
- [ ] 最小修复后运行 `cargo test --offline --locked -p acp --lib transport::concurrent_admission_tests`、`cargo test --offline --locked -p acp --lib session::receipt_owner_tests`（含上述重写与新增用例）及 `cargo test --offline --locked -p acp --test receipt_lifecycle --test connection --test connection_owner_accounting --no-fail-fast`。如无法保证某一公开入口的真实身份，保留该入口 `BLOCKED`，不能只凭局部 GREEN 宣称全部 ticket 修复。

### Task 2B: 满额时慢 writer 的计时器预算

**Files:** `crates/acp/src/{sdk_transport,session_receipt_tests}.rs`、`crates/acp/tests/output_deadline.rs`；测试夹具参考 `local-validation-20261103/acp-full-budget-writer-repro-test-20261103.diff`（仅测试 diff）。

**Interfaces:** 消费隔离基线 `acp-full-budget-writer-corrected-baseline-20261103.log`；产出已接纳的帧在预算占满时仍能等待实际写出、停滞期限真实生效的证据，供组 8/20 使用。

- [ ] 在真实 Gateway 回归中使用 1024 字节 duplex：根终端事件及三条通知已接纳后占满 512 MiB 内容账本，客户端暂不读取；writer 已有实际进度再遇到 Pending 时不能因额外 idle timer 无额度而虚假确认或无端丢失已接受帧。保留基线 RED 与实际额度/进度记录。
- [ ] 恢复客户端读取，核对 chunk 和完整二进制快照与原数据一致，真实 Written 后才归还对应额度；另验证持续无进度仍按原 30 秒停滞合同失败。绝不借用另一事件的来源额度、取消控制保留、调整期限或把超时当 Written。
- [ ] 修改后运行该真实 Gateway 回归和 `cargo test --offline --locked -p acp --test output_deadline --test backpressure --test receipt_lifecycle --no-fail-fast`，同时覆盖 v1/v2、控制帧、batch/自动错误的适用路径；无法证明的路径保持 OPEN。先前仅在隔离副本 GREEN 的 frame-credit 候选存在来源归属缺口，不直接合入。

### Task 3: journal 特殊历史行的实际内存预算

**Files:** `crates/chat/src/projection.rs`、相关 `crates/chat/tests/`；已有阶段证据 `local-validation-20261103/acp-journal-raw-preflight-red2-20261103.log` 和 `acp-journal-rawvalue-budget-proof-20261103.log`。

**Interfaces:** 消费真实 append 和 `snapshot_reserved` 的已知超额证据；产出“分配前预付或明确资源错误、未修改原历史”的保证，供任务 4 和组 8/12/22 使用。

- [ ] 用已有离线夹具在专用临时目录复现：约 200080 字节的特殊行、总预算 2500000，分别对真实 append 与 `snapshot_reserved` 检查不能接受超出预算的解析分配；单独检查 fork 的实际入口，不把静态怀疑写成已复现。
- [ ] 历史 RED 源码未保留，只有 `acp-journal-raw-preflight-red2-20261103.log`；按日志重写并沿用历史名 `projection::once_tests::raw_value_old_row_must_be_prepaid_before_append` 和 `raw_value_old_row_must_be_prepaid_before_replay`。先确认历史 “replay” 入口是否即 `ProjectionJournal::snapshot_reserved`；若不同，两条入口分别覆盖，不以一个代替另一个。两入口在分配前拒绝或有足够预付，失败不追加新行、原历史可读、释放后额度归零；另记录 fork 实测结论。不要把简单固定倍数当作已证明的上界。
- [ ] 设计最小资源所有权修复，并通过 `cargo test --offline --locked -p chat --lib once_`；保留 `once_append_preserves_serde_special_object_and_error_semantics`、`once_prepared_append_rechecks_mutation_and_rename_retry` 和 `once_retry_after_rename_requires_durability_and_preserves_unknown_lines` 对损坏、外部修改、重试和持久化的原断言。
- [ ] **完成条件：**真实 append/snapshot 的 RED 转 GREEN，fork 有实际结果；额度与错误语义、历史字节和已有 once 回归均成立。若 fork 或上界无法证明，该子项保持 `BLOCKED`，不进入最终签收。

### Task 4: v2 长输出与根终端预算

**Files:** `crates/chat/src/projection.rs`、`crates/acp/src/{processing,session,session_receipt_tests}.rs`、`crates/shell/src/session/processing.rs`；原压力测试 `crates/acp/tests/v2_updates.rs`。

**Interfaces:** 消费任务 3 已验证的 journal 合同和任务 0 的原始长输出日志；产出 4 MiB 预算/1500 行/60 秒原条件下的完整输出或符合原断言的明确资源错误，以及满额来源回执证据。

- [ ] 以现有日志中的历史扫描/解析/同步计时为起点，先用同机、同工具链的小规模受控 journal 基准记录不同记录数的耗时和读取/写入次数；仅在方案改变可能影响原测试结果时再运行一次 60 秒原用例。累计耗时不视为独占 CPU 或唯一根因。
- [ ] 给候选优化保留逐条输出、去重、异常历史、原子替换/同步、重试和预算/租约；不恢复被拒绝的输出合并候选，不采用已知不能保持逐条故障前缀的批量原型。先跑 `cargo test --offline --locked -p chat --lib once_` 和原有 v2 短输出回归。
- [ ] 运行 `cargo test --offline --locked -p acp --lib session::receipt_owner_tests`；重点核对 `root_v2_terminal_snapshot_uses_prepaid_credit_under_global_pressure`、`gateway_root_terminal_uses_its_admission_under_global_pressure` 和旧 turn 来源。补一个使用真实自定义 `SessionFactory` 的 `root_v2_terminal_long_escaped_session_id_remains_prepaid`：长转义 session ID 与实际 owner 一致，满额时输出和物理回执正确，不能以伪造来源绕过校验。
- [ ] 运行 `cargo test --offline --locked -p acp --test v2_updates v2_retained_bash_output_finishes_or_reports_budget_error -- --exact --nocapture`。**通过条件：**原测试完整 PASS；记录块数、耗时和清理结果，不改 4 MiB、1500 行、60 秒、原断言或测试内部资源错误判定。
- [ ] 原压力失败时保存诊断并停止重复 60 秒试验；只有新定位或新修改后再重跑。该任务未通过时仍可继续无依赖任务，但组 8/20 不能最终通过。

### Task 5: 子会话并发与真实回执稳定性

**Files:** `crates/acp/tests/subagents.rs`、`crates/acp/src/{subagents,session,projection}.rs`、必要的 `crates/chat/src/projection.rs`。

**Interfaces:** 消费任务 4 的根输出和 journal 基线；产出默认并发下来源、ticket、关闭重试互不串用的回归结果，供组 4/16/20/22 使用。

- [ ] 将历史失败聚类到 `load_large_legacy_tree_declares_direct_parents_without_resident_children`、`v2_root_write_timeout_drains_later_accepted_events_on_close_retry`、`fix1_child_discard_cannot_refund_unwritten_root_source`；仅按需单项运行以定位等待条件，记录是否受 journal 锁、资源或其他条件影响，不断言单一根因。
- [ ] 对确认的竞态先用 gate/barrier 复现：原写入未确认时后续已接受事件与来源额度不能提前释放；不同 session 的任务不能串 ID、结果或取消。修复仅落在复现涉及的所有者上。
- [ ] 相关修复稳定后运行 `cargo test --offline --locked -p acp --test subagents --no-fail-fast` 一次，默认并发且不筛选；任何失败仍为 FAIL。单项通过不覆盖全组失败，最终 workspace 也必须包含该组。

### Task 6: 远端忽略规则与授权合同

**Files:** `crates/tools/src/implementations/grep.rs`、`crates/tools/tests/remote_grep.rs`、`crates/tools/tests/remote_policy.rs`、`crates/tools/tests/workspace_backend.rs`；必要时核对 `WorkspaceIdentity` 的调用方。

**Interfaces:** 消费原测试 `remote_gitignore_inside_cwd_is_honored_when_git_root_is_above_cwd` 与 `remote_gitignore_applies_when_parent_is_explicit_additional_root`；产出授权范围和 ignore 处理的确定合同，供组 13/19/23 使用。

- [ ] 核查现有 workspace 授权和后端读取记录：分别验证 cwd 内 `.gitignore`、显式授权的父级 `.gitignore`、未授权父级和越界目录项。不能因为本机 Git 可读父目录就扩大远端 authority。
- [ ] 保留原失败测试及 `remote_parent_listing_rejects_outside_git_entry_before_ignore_reads` 的越界断言。若原测试同时要求读取未授权父规则，与已确认的授权合同不一致，先记录该冲突和可观察差异；将需要父规则的 fixture 改为显式附加根，并保留一个无父授权时禁止读取父目录、且 cwd 本地规则仍生效的独立回归。不能把未授权父规则的预期静默标通过。
- [ ] 运行 `cargo test --offline --locked -p tools --test remote_grep --test remote_policy --test workspace_backend --no-fail-fast`。若无法在不扩大授权的前提下满足双方合同，列出需用户决定的具体差异并标 `BLOCKED`，继续其他组。

### Task 7: 只补缺失的真实方法证据

**Files:** `crates/acp/tests/common/method_executor.rs`、`crates/acp/tests/method_executor_contract.rs`、`crates/acp/tests/method_executor_live.rs`、`crates/acp/tests/method_cases/` 与任务 1 列出的现有反向证据测试。

**Interfaces:** 消费任务 1 的适用性清单和真实证据候选；产出 `PASS/N/A/FAIL/BLOCKED/NOT_RUN` 的方法报告，不要求新增一套平行执行器。

- [ ] 先写最小合同回归 `coverage_rejects_na_without_versioned_contract`：没有具体方法、版本和 schema/合同依据的 N/A 被拒绝；`coverage_rejects_cross_protocol_evidence`：v1 证据不能登记 v2；`coverage_accepts_initialize_unknown_session_na_from_schema`：无 session 字段的方法可依据锁定 schema 对“未知会话”登记 N/A，其他适用维度保持未验证。
- [ ] 按这些断言扩展现有 `NotApplicable`/登记接口：每个 N/A 绑定精确 `MethodKey`、`Dimension` 和可审核合同出处；仅允许与实际合同一致的条目。不得添加接受任意文字、fixture bool 或缺少边界证明的万能 PASS/N/A 接口。
- [ ] 复用已有真实测试的请求/响应或通知、效果与回执；仅当同一次测试实际观察了各个方法和各自断言时关联多条证据。为剩余适用且缺证据的维度补具体场景：逐批覆盖生命周期/配置、prompt/cancel、文件/终端反向调用、认证/provider、elicitation/MCP；每批先确认已有测试未覆盖，再运行对应 `method_*_evidence` 目标。
- [ ] 执行 `cargo test --offline --locked -p acp --test method_executor_contract --test method_executor_live --test method_matrix --no-fail-fast`，并合批运行本任务修改涉及的 `method_prompt_cancel_evidence`、`method_file_reverse_evidence`、`method_terminal_reverse_evidence`、`method_elicitation_reverse_evidence`。输出报告列出所有未验证和 N/A 理由；不以矩阵数字替代产品测试或真实联调。
- [ ] **完成条件：**每个声明方法的每个**适用**原合同都有真实证据；每个不适用项都有对应锁定合同；没有把共享未协商入口冒充 v1/v2 专属证据。缺任一项时保持 OPEN。

### Task 8A: 关闭原计划其余真实缺陷和缺失合同

**Files:** 按原 2026-10-23 计划 Task 3–8 和任务 1 索引定位；优先 `crates/acp/tests/{ide_semantics_evidence,sdk_diagnostics_privacy,client_terminal,elicitation}.rs`、`crates/nanobuild/tests/acp_login.rs`、`crates/mcp/tests/private_diagnostics.rs`、`crates/tools/tests/pattern_ecma.rs`。

**Interfaces:** 消费 24 组逐项差异、历史 39 项失败/3 个 ignored 入口及任务 2–7 的结果；产出每个仍适用原合同的实际修复与对应回归，供任务 9/10 收证。旧报告缺失时不得猜测 39 项的名称或声称已逐项消除。

- [ ] 对原计划 Task 3/4：核对 batch、root/child 写出回执、journal/source credit、history writer 退出、SDK 入站/出站/自动错误预算，以及 sampler 请求/错误缓冲。已由任务 2–5 证明的子合同直接引用；其余按实际入口补最小 RED/GREEN，运行涉及的 `connection`、`receipt_lifecycle`、`backpressure`、`faults`、`session_transactions` 等 target。
- [ ] 对原 Task 5/6：核对终端正常/取消/超时/late create/kill/release 的真实 owner、远端 namespace 及客户端 fs 四种能力组合；运行相关 `client_terminal`、`method_terminal_reverse_evidence`、`client_fs`、`method_file_reverse_evidence`、`command_backend`。不得把任务 6 的授权调整用于放宽文件/写入边界。
- [ ] 对原 Task 7/8：核对终端登录重连/授予/logout、未配置安全入口的失败、MCP 诊断去密、form/url 反向交互和实际 QuickJS pattern worker 预算；核对真实 IDE 的 v1 正文不重复与拒绝不被误报为取消。对仍失败者先定位实际边界再修复，运行上述对应测试及 `ide_semantics_evidence`、`method_elicitation_reverse_evidence`、`secure_entry_configuration`、`pattern_ecma`。本地回环不可用时只阻塞依赖它的用例。
- [ ] 修正 `crates/tools/tests/pattern_ecma.rs::install_worker` 当前写死 `target/debug/pattern-worker` 的夹具：使用 Cargo 为集成测试提供的 `env!("CARGO_BIN_EXE_pattern-worker")` 取得**本次构建**的二进制，保留原全部 QuickJS 断言。以任务 0 的独立 `CARGO_TARGET_DIR` 运行 `cargo test --offline --locked -p tools --test pattern_ecma`，要求实际 worker 用例通过；不能偷偷使用另一个工作树的旧二进制。同类检查 `crates/mcp/src/lib.rs::find_fixture_bin`：它优先读 `CARGO_TARGET_DIR`，否则回退到 `../../target`；确认在设置独立 target 及任务 10 最终源码目录下只解析到本次构建产物，必要时同样改为本次构建路径，并保留原断言。
- [ ] 以任务 0 的日志索引逐条关联**实际找到**的历史失败和 ignored 入口到当前测试、实际结果或缺失原因；仅在源码/环境变更、当前失败或明确缺证据时重跑。无法找回的历史条目列为未能核验，不以全仓绿测猜出原条目内容。
- [ ] **完成条件：**原 Task 3–8 每条未勾选合同在索引中有已验证的入口、具体失败或 BLOCKED 原因；所有新发现的可修复缺陷都经过真实 RED/GREEN，未完成项不得进入最终 PASS。

### Task 8B: 固定可复现的 SDK 子进程驱动

**Files:** `crates/acp/examples/reference_client.rs`；创建 `scripts/acp_sdk_interop.py`、`scripts/tests/test_acp_sdk_interop.py`；以只读方式参考 `local-validation-20261103/sdk-v2-lifecycle-driver.py` 和 `sdk-v2-idle-driver.py`。

**Interfaces:** 新驱动 `run_sdk_scenario(agent: Path, client: Path, protocol: int, scenario: str, output: Path) -> int` 接收显式绝对二进制路径；CLI 接受 `--agent`、`--reference-client`、`--protocol {1,2}`、`--scenario {lifecycle,cancel}` 和 `--output`。报告仅含 `protocol`、`scenario`、`status`、`completed_steps`、`client_exit_code`、`agent_exit_code`、`cancelled_terminal_observed`、`resumed_without_reexecution`；退出码未真实观察到时为 null，不能推造。lifecycle 的取消标记为 false 不影响通过；cancel 必须为 true。不输出报文、路径或凭据。v1 的取消终态从原请求结果验证，v2 从对应 session 的实际 idle 验证。供任务 9/10 使用。

- [ ] 先确认历史驱动写死了旧工作树的 `target/debug`，且原参考客户端对取消分支未证明对应 `idle=cancelled`。历史驱动只能用于复核旧证据，不能作为最终版本的脚本直接执行。
- [ ] 在 `scripts/tests/test_acp_sdk_interop.py` 写最小驱动合同测试：显式 agent/client 路径被原样用于子进程、无效协议或场景不启动进程、子进程失败不输出 PASS、报告无自由文本字段。为 `reference_client.rs` 增加定向回归：只认可实际目标 session 在取消后发出的 `idle` 且 `stopReason=cancelled`；旧 idle、其他 session 或仅发送 cancel 均不算通过。
- [ ] 以现有 SDK typed API 和受控本地 fixture 最小实现上述接口；允许复用原驱动的临时目录和模型响应，但不硬编码用户工作树、target 或诊断二进制。慢请求须先由 fixture 证实已到达，再发送取消；记录真实取消终态后才继续 close/resume/下一次 prompt。
- [ ] 运行 `PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts/tests -p test_acp_sdk_interop.py -v` 和 `cargo test --offline --locked -p acp --example reference_client`；用 `cargo build --offline --locked -p nanobuild --bin nanobuild` 和 `cargo build --offline --locked -p acp --example reference_client` 构建当前二进制。
- [ ] 只用一次 `PYTHONDONTWRITEBYTECODE=1 python3 scripts/acp_sdk_interop.py --agent "$CARGO_TARGET_DIR/debug/nanobuild" --reference-client "$CARGO_TARGET_DIR/debug/examples/reference_client" --protocol 2 --scenario cancel --output "$ACP_EVIDENCE_DIR/sdk-v2-cancel-stage.json"` 验证新驱动真实接线；完整四场景留到任务 10 的冻结版本运行，避免同一完整联调在冻结前后各跑一遍。

### Task 8: 严格质量门与受影响回归

> 执行顺序：任务 8 排在 8A、8B 之后执行，避免 8A 的代码改动使 Clippy 结果失效。整体顺序为 0 → 1 → 2/2A/2B → 3 → 4 → 5 → 6 → 7 → 8A → 8B → 8 → 9 → 10；无依赖任务受阻时可跳过继续。

**Files:** 按 Clippy 实际诊断确定；首先核对 `crates/tools/src/backends/fs.rs` 中公开 `BackendError`，再核对 `crates/acp/src/subagents.rs` 的大枚举及当前测试。

**Interfaces:** 消费任务 2–7、8A、8B 已稳定的实现；产出不屏蔽告警的 Rust 1.88 严格结果和受影响功能回归，供任务 10 使用。

- [ ] 运行 `cargo clippy --offline --locked -p tools --all-targets -- -D warnings`，确认当前 `result_large_err` 的实际位置和数目；将以往 21 项作为历史，不预设当前数目。保留 `BackendError` 的公开字段、错误类别、未知写入 owner 和预算合同，先比较兼容方案，不盲目 Box 公开字段。
- [ ] 对已确认告警做最小修复及相关行为回归，例如 `cargo test --offline --locked -p tools --lib --test command_backend --test remote_grep --test remote_policy --no-fail-fast`；对 `large_enum_variant` 只在证明预算与生命周期后调整。无需为诊断告警改变无关项目代码。
- [ ] 运行 `cargo fmt --all -- --check` 和 `git diff --check`；受影响 crate 的严格 Clippy 通过后，执行一次 `cargo clippy --offline --locked --workspace --all-targets -- -D warnings` 以便冻结前发现其余问题。若有新问题修复后先只重跑受影响诊断；最终版本的 workspace 结果归任务 10。命令行临时 `-A` 只可作为定位，不可登记严格门 PASS。

### Task 9: 真实互操作准备与 24 组阶段盘点

**Files:** `scripts/acp_interop.py`、`scripts/tests/test_acp_interop.py`、任务 8B 的 SDK 驱动、`crates/acp/examples/reference_client.rs`、`crates/nanobuild/tests/acp_stdio.rs`、`docs/acp/{interop,verification,helper}.md`、任务 0 的索引。

**Interfaces:** 消费任务 1、2/2A/2B、3–8B 的结果和现有阶段日志；产出互操作前置检查及 24 组阶段索引。下面标为“冻结后”的检查由任务 10 在最终版本上各执行一次；本任务只准备入口和环境，除任务 8B 的单次驱动冒烟外不提前重复完整真实联调。所有“冻结后”命令先 `source` 任务 10 生成的 `final-env.sh`，`$CARGO_TARGET_DIR`、相对路径 `scripts/...` 均指向最终源码目录；由任务 10 的用户执行脚本统一运行。

- [ ] 本地驱动运行 `PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts/tests -p test_acp_interop.py -v`；复用任务 8B 对当前源码已构建的 binary/example，源码或构建参数有变化才重建。驱动单测、真实 Agent 子进程、SDK 客户端、真实 IDE、真实 provider 分别记录，不互相替代。
- [ ] 核对真实 IDE/扩展、provider 能力、Docker quality image、权限和离线依赖的可用性；有缺口时逐项标 `BLOCKED`，先完成不依赖它的步骤。盘点下表 24 组已有阶段证据和待运行清单，检查工具只引用最终会构建的路径。
- [ ] **冻结后：**使用实际二进制和受控本地 fixture，分别执行 `python3 scripts/acp_interop.py --binary "$CARGO_TARGET_DIR/debug/nanobuild" --protocol 1 --scenario full --output "$ACP_EVIDENCE_DIR/agent-v1.json"` 和相同命令的 `--protocol 2 --output "$ACP_EVIDENCE_DIR/agent-v2.json"`；检查报告 `status=agent_pass`，并如实记录 v2 该场景未观察到编辑器未保存缓冲区。
- [ ] **冻结后：**SDK 驱动按以下四个具体场景各运行一次，逐条记录退出码；每条命令 exit 0 且相应报告 `status=pass` 才算该场景通过。旧诊断副本若缺少终态断言，只能证明它实际观察的部分。

```bash
PYTHONDONTWRITEBYTECODE=1 python3 scripts/acp_sdk_interop.py --agent "$CARGO_TARGET_DIR/debug/nanobuild" --reference-client "$CARGO_TARGET_DIR/debug/examples/reference_client" --protocol 1 --scenario lifecycle --output "$ACP_EVIDENCE_DIR/sdk-v1-lifecycle.json"
PYTHONDONTWRITEBYTECODE=1 python3 scripts/acp_sdk_interop.py --agent "$CARGO_TARGET_DIR/debug/nanobuild" --reference-client "$CARGO_TARGET_DIR/debug/examples/reference_client" --protocol 1 --scenario cancel --output "$ACP_EVIDENCE_DIR/sdk-v1-cancel.json"
PYTHONDONTWRITEBYTECODE=1 python3 scripts/acp_sdk_interop.py --agent "$CARGO_TARGET_DIR/debug/nanobuild" --reference-client "$CARGO_TARGET_DIR/debug/examples/reference_client" --protocol 2 --scenario lifecycle --output "$ACP_EVIDENCE_DIR/sdk-v2-lifecycle.json"
PYTHONDONTWRITEBYTECODE=1 python3 scripts/acp_sdk_interop.py --agent "$CARGO_TARGET_DIR/debug/nanobuild" --reference-client "$CARGO_TARGET_DIR/debug/examples/reference_client" --protocol 2 --scenario cancel --output "$ACP_EVIDENCE_DIR/sdk-v2-cancel.json"
```
- [ ] **冻结后：**真实 IDE 使用隔离 profile 和合成工作区，逐项核对 v1 初始化/文本不重复/工具/四权限/取消/未保存文件/终端/模型与思考/load-resume；记录 IDE/扩展版本、二进制 hash 和逐条实际结果。客户端不支持 `resume` 等能力时明确 `BLOCKED` 或按合同核验 fallback，不冒充实现。
- [ ] **冻结后：**已授权的真实 provider 使用隔离状态和最小合成输入，分别验证 v1/v2 文本、工具、图片和 thinking；只记录能力、布尔/计数与退出，禁止记录密钥/正文。能力不支持或不可用时标明范围与原因。先前选定 provider 的历史通过只作定位。
- [ ] 本机 Docker 仅使用现有可核实的固定 Rust 1.88 quality image、`--network none --pull never`、只读最终源码归档和独立可写 target/Cargo 缓存；不得 SSH 上传。历史 image 候选为 `sha256:ac6b42ea3f301f9cb99d73a0a3baac9c624fef277e198bc4fcb0ce87685a024c`，使用前以 `docker --context desktop-linux image inspect` 验证实际存在、架构和 1.88 工具链，不能把旧日志当当前环境。检查旧 `/private/tmp/acp-remediation-linux-run.py` 是否仍存在；缺失时使用可审计的等价本地运行方式，先检查镜像、架构、缓存和只读挂载，无法离线满足则 Linux 标 `BLOCKED`。另检查镜像内三条 Docker 用例实际依赖的工具（`cat`、shell、以及 workspace service 用到的 `rg` 等；历史记录显示缓存镜像缺少 Linux ripgrep），缺失时登记，不在容器内联网安装。Docker 用例使用硬编码的 `--context desktop-linux`，预检需确认该 context 存在。这些 Docker 步骤均属用户终端执行范围。
- [ ] **冻结后：**对最终源码在上述 Linux 环境中以非特权用户离线运行 `cargo build --offline --locked -p nanobuild --bin nanobuild-acp-workspace --bin nanobuild-acp-helper`，记录二进制 hash。仅挂载源码归档、依赖缓存和任务自有 target，不挂载凭据或用户配置；依赖缓存缺失时标 `BLOCKED`。创建一个带任务标签的专用 `--network none --pull never` 容器，将两个实际二进制复制到 `/opt/acp-bins/` 对应文件名，不能用指向其他位置的符号链接。导出 `NANOBUILD_ACP_TEST_DOCKER` 为 `command -v docker`，`NANOBUILD_ACP_TEST_CONTAINER` 为刚创建的任务自有容器 ID。
- [ ] **冻结后：**逐条运行以下三个原 `#[ignore]` Docker 用例，保留每条退出码；无论通过与否均确认仅清理任务自有容器。不对其他容器或卷执行删除。

```bash
cargo test --offline --locked -p nanobuild --test acp_stdio remote_workspace_service_runs_in_isolated_linux_namespace -- --ignored --exact
cargo test --offline --locked -p nanobuild --test acp_stdio remote_helper_runs_and_reaps_commands_in_isolated_linux_namespace -- --ignored --exact
cargo test --offline --locked -p nanobuild --test acp_stdio v1_client_terminal_uses_remote_helper_in_isolated_linux_namespace -- --ignored --exact
```
- [ ] 用下表完成 24 组阶段盘点：已在相同批次运行的测试只登记一次；每组的全部子合同须对照 spec 原文。未实现、未观察、环境受限和旧快照分别写明，不能把未跑结果标 PASS。冻结后再用该索引登记最终结果。

### Task 10: 固定版本、一次完整最终签收

**Files:** 任务 0 索引；`docs/acp/{verification,interop,compatibility,helper}.md` 和原计划仅在冻结前按实际结果更新。

**Interfaces:** 消费任务 0–8B 的结果及任务 9 的环境准备；产出 `verified_revision`、对应 source/binary hash、每项命令结果和 24 组最终状态。此任务只在适用缺陷关闭、驱动/文档稳定且运行环境可用后执行。

- [ ] 对完整改动做一次独立整分支审核，范围包括 HEAD 的 wip 提交和任务 0 登记的全部未提交改动；确认未丢用户改动、未误纳入缓存/日志/凭据，修复已确认问题并运行受影响回归。提交时只选择经核对的相关文件，按既有 `codex/acp-agent` 规则固定一个候选 commit，不 push/merge；记录 `git rev-parse HEAD`、源码归档和相关二进制 SHA-256。
- [ ] **生成用户执行脚本：**执行者在证据目录生成 `final-gate.sh`（不进入源码 commit），并与 `final-env.sh` 一同交给用户审阅。脚本只做下列步骤，不含凭据、不联网、不修改工作树源码；每步用 `/usr/bin/time -p` 包裹，日志写 `$ACP_EVIDENCE_DIR/final/<step>.log`，并在 `final/summary.tsv` 追加 `step  start  end  exit_code  log_sha256`。脚本不使用 `set -e`，单步失败继续执行后续独立步骤，最后打印汇总。执行者先在沙箱中用 `zsh -n` 检查语法，并对其中沙箱可运行的前置步骤（归档、解包、fmt）预跑一次以确认路径正确。
- [ ] 脚本第一部分：在工作树以 `verified_revision` 创建最终源码归档，解包到独立临时目录，并写出 `final-env.sh`。检查归档与 commit 一致，不包含用户未跟踪文件或动态证据；最终源码目录使用独立 target，不与工作树缓存混用：

```bash
source /Users/wjs/work/ossp/tandrio/.worktrees/acp-agent/evidence/acp-acceptance-20261105/env.sh
cd "$ACP_WORKTREE"
ACP_VERIFIED_REVISION="$(git rev-parse HEAD)"
git archive --format=tar --output="$ACP_EVIDENCE_DIR/final-source.tar" "$ACP_VERIFIED_REVISION"
shasum -a 256 "$ACP_EVIDENCE_DIR/final-source.tar"
ACP_FINAL_SOURCE="/private/tmp/tandrio-acp-final-src-$ACP_VERIFIED_REVISION"
mkdir -p "$ACP_FINAL_SOURCE" && tar -xf "$ACP_EVIDENCE_DIR/final-source.tar" -C "$ACP_FINAL_SOURCE"
cat > "$ACP_EVIDENCE_DIR/final-env.sh" <<EOF
source "$ACP_EVIDENCE_DIR/env.sh"
export ACP_VERIFIED_REVISION=$ACP_VERIFIED_REVISION
export ACP_FINAL_SOURCE=$ACP_FINAL_SOURCE
export CARGO_TARGET_DIR=/private/tmp/tandrio-acp-final-$ACP_VERIFIED_REVISION-target
cd "\$ACP_FINAL_SOURCE"
EOF
```

- [ ] 脚本第二部分（`source final-env.sh` 后在最终源码目录执行）：
  1. `cargo fmt --all -- --check`
  2. `cargo clippy --offline --locked --workspace --all-targets -- -D warnings`
  3. `cargo test --offline --locked --workspace --all-targets --no-fail-fast`（默认并发，不筛选，包含原 1500 行压力测试）
  4. `cargo build --offline --locked -p nanobuild --bin nanobuild --bin nanobuild-acp-helper` 和 `cargo build --offline --locked -p acp --example reference_client`，记录 `nanobuild`、`nanobuild-acp-helper`、`reference_client` 的 SHA-256
  5. 需要预先构建 helper 的 ignored 用例：`cargo test --offline --locked -p acp --test client_terminal real_helper_wait_then_single_snapshot_and_cursor_chunks -- --ignored --exact`（它从同一 target 的 `debug/` 查找 `nanobuild-acp-helper`，必须在第 4 步之后运行）
  6. 任务 9 的冻结后本地驱动：两条 `acp_interop.py` 和四条 `acp_sdk_interop.py`
  7. 任务 9 的 Linux 构建、专用容器准备、三条 Docker ignored 用例及只清理任务自有容器（Docker 部分可单独拆为 `final-docker.sh`，便于失败后单独重跑）
- [ ] **ignored 清单（共 9 个，逐条登记）：**`client_terminal::real_helper_wait_then_single_snapshot_and_cursor_chunks` 与三条 `acp_stdio` Docker 用例必须实际运行；`acp/src/stdio.rs:777`、`stdio_budget_accounting.rs:53`、`subagent_config_recovery.rs:258`、`:472`，以及 `client_history::sidecar_publication_crash_child` 是由父测试启动的子进程辅助用例，登记为 `N/A`，理由为“由父测试以子进程方式运行，父测试结果即其证据”，并在索引中关联对应父测试；其中 sidecar helper 关联 `published_sidecar_is_recovered_after_owner_process_dies`。
- [ ] **用户交回：**用户运行 `zsh "$ACP_EVIDENCE_DIR/final-gate.sh"`（必要时另运行 `final-docker.sh`），完成后告知执行者。执行者只读取 `final/summary.tsv` 和各日志，重算日志 SHA-256 并核对与 summary 一致；核对日志中的源码路径为 `ACP_FINAL_SOURCE`、二进制 hash 与第 4 步一致。日志若含敏感内容，只保留脱敏摘要。执行者不得在沙箱内用另一次运行替代用户日志，也不得把沙箱内的失败与用户终端结果混合登记。
- [ ] 真实 IDE 与真实 provider 的冻结后步骤需人工交互，由用户使用第 4 步记录 hash 的二进制按任务 9 的清单操作；执行者提供逐项检查表，用户交回逐项结果和版本信息。查阅下表逐组关联实际结果；标准一致的原命令只运行一次，不能用不同源码快照拼成最终 PASS。
- [ ] 若最终发现需要更改代码、测试驱动或静态文档输入，修复并重新冻结 commit；旧结果降为阶段证据，最终门对新 commit 重跑。仅生成不参与构建和验收输入的日志/摘要不会改变冻结对象。
- [ ] **完成条件：**原 spec 的 24 组所有适用子合同在 `verified_revision` 上有匹配证据，workspace/fmt/严格 Clippy、真实互操作和要求的平台均实际 PASS；每个 N/A 有版本化合同依据；无 FAIL/BLOCKED/NOT_RUN。否则报告确切未完成项、原因和产物，不提交完成状态。

## 24 组执行入口与去重规则

下表是候选入口，不声称任何入口已覆盖相应组的全部子合同。简写 `A:x`、`C:x`、`S:x`、`T:x`、`N:x`、`M:x` 分别表示 `cargo test --offline --locked -p acp|chat|shell|tools|nanobuild|mcp --test x`；同一 target 出现在多组时，在同一版本和环境下运行一次，再把其实际断言分别关联。最终 `--workspace --all-targets` 已执行的非 ignored target 不需再逐组重复运行。

| 组 | 原合同 | 候选自动化与必要的独立证据 |
| --- | --- | --- |
| 1 | 初始化、入口、输入错误 | A:`sdk_compat`、`connection`、`content`；N:`acp_stdio` |
| 2 | 多 cwd、隔离、并发准入 | C:`session_lease`；S:`backend_wiring`；A:`sessions`、`concurrency` |
| 3 | 完整回合、工具/权限 ID、屏障 | S:`reliable_events`；A:`v1_turn`、`v2_turn`、`permission` |
| 4 | 权限选项、硬 Deny、子来源 | T:`workspace_backend`；A:`permission`、`subagents`；真实 IDE 四选项 |
| 5 | 模型/工具/权限取消及再提示 | A:`v1_turn`、`v2_turn`、`client_terminal`、`method_prompt_cancel_evidence` |
| 6 | 跨进程恢复、路径/cwd 边界 | C:`session_lease`、`client_history`；A:`sessions`、`replay` |
| 7 | MCP 传输、冲突、秘密隔离 | M:`stdio_client`、`http_client`、`interaction`；A:`mcp_tunnel`、`sdk_diagnostics_privacy` |
| 8 | 慢客户端、EOF、资源和清理 | S:`reliable_events`；A:`connection`、`backpressure`、`output_deadline`、`stdio_budget_accounting`；任务 2/2A/2B/3/4 |
| 9 | 旧 TUI、headless、provider、subagent | N:`headless`、`subagents_cli`；完整 workspace |
| 10 | 全方法和 v2 生命周期 | A:`method_matrix`、`method_executor_contract`、`method_executor_live`、`v1_turn`、`v2_turn`、`sessions`、`auth`；任务 7 |
| 11 | 配置目录、运行中提交、回滚 | S:`config_commit`；A:`config_options`、`providers` |
| 12 | 内容、附件、MIME、预算、回放 | C:`client_history`；A:`content`、`replay`；任务 3 |
| 13 | 未保存文件、同源和后端授权 | T:`workspace_backend`；S:`backend_wiring`；A:`client_fs`、`method_file_reverse_evidence`；真实 IDE |
| 14 | 终端、状态、后台和释放 | T:`command_backend`；N:`acp_helper`、`acp_stdio`；A:`client_terminal`、`method_terminal_reverse_evidence`；真实 terminal/helper |
| 15 | 命令、skills、拒绝记忆、询问 | A:`permission`、`commands`、`elicitation`；S:`extension_ops`；N:`skills_cli` |
| 16 | list/close/delete/fork/child | A:`sessions`、`session_transactions`、`subagents` |
| 17 | 认证、provider、各 MCP 传输 | M:`sse_client`、`http_client`、`stdio_client`；A:`mcp_tunnel`、`auth`、`providers`；真实 provider |
| 18 | 版本、能力、双向 ID、batch 和错误 | A:`sdk_compat`、`connection`、`method_matrix`、`faults` |
| 19 | additionalDirectories、恢复、继承 | T:`workspace_backend`；A:`sessions`、`session_transactions`、`subagents` |
| 20 | v2 接纳、upsert、ID 和 bytes | S:`prompt_acceptance`；A:`v2_updates`、`client_terminal`、`replay`；任务 4 原长输出 |
| 21 | 压缩、notice、session info、usage | A:`observability`；S:`session_tui_events`、`skills_history`；C 的 `cargo test --offline --locked -p chat --lib compact`，以 spec 子合同逐项关联 |
| 22 | 生命周期竞态、租约、panic、半事务 | C:`session_lease`；S:`prompt_acceptance`、`config_commit`；A:`faults`、`concurrency`、`session_transactions`；任务 2/2A/3/5 |
| 23 | fs 四组合、未知写结果、helper、late create | A:`client_fs`、`client_terminal`、`faults`；T:`remote_policy`、`remote_grep`；N:`acp_helper`、`acp_remote_profile`、`acp_stdio` |
| 24 | form/url/fallback、MCP、logout | M:`interaction`；A:`elicitation`、`mcp_url_completion`、`auth`、`method_elicitation_reverse_evidence`；N:`acp_login` |

## 执行时的进度报告

- 每次汇报只给四项：已完成的可观察功能、通过/失败的实际测试、完整验收尚缺的证据、当前阻塞与下一条具体命令。记录耗时但不猜测总耗时或节省比例。
- 每个疑难候选诊断约 30 分钟后做一次检查点：若没有新的可区分证据或可验证的下一步，记录已试方案、阻塞和恢复条件，转做无依赖任务；新证据出现后再回来。检查点不是测试的超时，也不是永久放弃，更不能把失败记为通过。
- 任务 2、3、6 任一受阻，不停止无依赖任务；但禁止将受阻项或其所属组标成最终通过。最终版本和外部能力不可用时给出明确复现条件，不以其他类型证据替代。
