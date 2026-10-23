# Task3A 实施报告（INCOMPLETE checkpoint）

日期：2026-10-23。状态：**NEEDS_CONTEXT**。父 Task3 的 3B/3C 尚未实现；本阶段自审发现 setup 前置登记的真实所有权窗口，不能声称 3A 已完成。父已明确批准未完成 checkpoint，由新实现者继续关闭 3A setup 窗口；BASE 为 `abdc3e76d6a09cb51dcae47007c13fc3e99b02b7`，分支 `codex/acp-agent`，工作树 `/Users/wjs/work/ossp/tandrio/.worktrees/acp-agent`。

## 已实现内容与责任文件

- `vendor/acp-sdk/agent-client-protocol/src/{budget.rs,lib.rs,jsonrpc.rs,jsonrpc/transport_actor.rs}`：由实际 outgoing writer 完成者发布 `TransportTermination::{Closed,Failed}`；输入/bridge 错误继续持有并 poll 物理 writer，不能用 future Drop 宣布完成。新增无 payload/无 accumulator 强引用、checked-add 不复用的 `ResponseBatchId` 与 `Responder::batch_id()`。
- `crates/acp/src/{sdk_transport.rs,transport.rs,gateway.rs}`：准确 `WriteReceipt` 和真实 termination wait；原十秒 barrier 只给调用者超时，不改票据结果。Gateway stop 关闭输入准入后继续 await SDK 收尾。物理 close Pending 保留 driver，真正失败清理不伪造 ticket flush。
- `crates/acp/src/{session_lifecycle.rs,session_receipts.rs,session.rs,agent.rs,resources.rs}`：唯一 `LifecycleInner.receipts` 保存真实 TurnGuard、TurnLease、ForegroundOwner、SessionSetup、准确 tickets、operation-active 与 batch group。watcher 通过 Weak service，去掉 `mem::forget` 和 `TurnLease::disarm`。响应 gate 不跨 written 等待；同 group close 自依赖立即 retry，独立 envelope/不同 group turn close 可正常停 actor 并等回执；setup guard 可重入复用。真实 Failed 先确认 actor 停止，再释放 turn；仍有 journal 失败则保留 append 责任。
- `session.rs` 的 foreground operation handle 只通知操作是否结束；实际 owner 在集合。Written 和操作结束同时满足才放行。已提交 actor 后 future Drop 不释放；明确未启动 prepare 失败可收回空 owner。`settle_written_receipts` 在新 mutation/operation 准入同步结算准确 Written，避免 watcher 尚未调度时误拒绝。
- `crates/acp/src/session_receipt_tests.rs` 与 `crates/acp/tests/receipt_lifecycle.rs`：实际 Gateway/SDK、真实 actor/ClientSubmission、物理 writer fault/gate、虚拟十一秒 deadline、实际 queued sampler 次数与 close 重试证据。不是仅手工改计数验证。
- `crates/acp/tests/common/{runtime.rs,mod.rs,write_gate.rs}`：共享仅暂停指定 final response/idle 的真实物理 writer gate。
- `crates/acp/tests/commands.rs`：按父裁决，v2 在当前 session 当前 user_message 后等待本轮 idle，再发送下一业务 prompt；原业务断言保留，无 sleep/重试 prompt。
- `crates/acp/tests/session_transactions.rs`：按父裁决，旧 fork 测试改为精确 final-response gate；before-written 新 mutation 拒绝且真实 actor 无插入/排队/采样，after-written 正常。只允许 startup 的目录/usage 通知先于 fork response，正文/工具仍不允许。没有修改生产 startup 顺序。
- `crates/acp/Cargo.toml`：仅 dev tokio 加 test-util 以虚拟时间跨 deadline；Cargo.lock 未改。

## 尚未闭合的 3A blocker

`publish_session_response` 当前在自身首个 await 前登记 setup，但它之前已有等待：

1. `agent.rs` 的 7 个 new/load/resume/fork 成功分支先 await `config_view`。
2. `SessionLifecycleService::resume/load` 在 `restore` 返回完整 setup 后，仍 await `publish_session_info` / replay / written；`open_session` 的 v2 replay 分支同类。

在这些等待上 Drop future，setup/lifecycle guard 仍只有局部 owner，可能早释放。现有 final-response deadline 测试覆盖的是更晚的阶段，不能拿其 GREEN 证明这段安全。自审发现后已告父并停止生产改动，父裁决由新实现者只续此 3A 窗口，不移给 3B/3C。需要把准确 setup receipt 身份和完整 owner 提至创建/restore/fork 完成后的首次后续 await 前登记，发布响应复用同 token/group；内部 recreate 非 RPC setup 必须另按实际责任处理，不能留下永不收到 RPC ticket 的 owner。还需要该窗口的取消/Drop 与真实 close 出口回归。

## 最新验证与准确退出结果

所有 Cargo 均使用 Rust 1.88.0、锁定现有 Cargo.lock，唯一 host Cargo owner。wrapper `/private/tmp/acp-cargo-low-disk` 仅设置 DEV/TEST debug=0、incremental=0 后执行 `rustup run 1.88.0 cargo`。每次 cwd 均为上述工作树，shell `/bin/bash`、login=false。日志原文在 `task-3-evidence/3a/`；`INDEX.md` 提取所有实际结果。文件名包含 green/final 不代表通过。

### 最终关联套

```bash
/private/tmp/acp-cargo-low-disk test --offline --locked -p acp --lib --test receipt_lifecycle --test commands --test v1_turn --test v2_turn --test session_transactions --test session_transaction_faults --test session_transaction_fix1 --test sdk_compat --test concurrency --test content -- --nocapture > /private/tmp/task3a-focused-final-3.log 2>&1
```

退出 101。已通过：lib24、commands13、concurrency2、content10、receipt_lifecycle11、sdk_compat5、session_transaction_faults10、session_transaction_fix1 7、session_transactions7；v1_turn 6/7。失败 `v1_usage_reports_window_not_used_count`：测试先 route=256000 open，后改 WINDOW=777777，却要求完整 trace（含 open 前 startup）每条 usage.size 都是 777777。原日志明确 startup 两条 256000，改值后均 777777。未修改 usage 生产。父随后核对并批准修夹具，实际修复和补跑见下节；这次原始失败日志完整保留，不能把原整套运行称为全绿。

v2_turn 被 failfast 阻断，随后实际单独补跑：

```bash
/private/tmp/acp-cargo-low-disk test --offline --locked -p acp --test v2_turn -- --nocapture > /private/tmp/task3a-v2-turn-final.log 2>&1
```

退出 0，3/3。

父核对 usage 夹具后批准只改该测试：保留初始化 usage.size=256000 的真实断言，改值前记录 trace 基线，等待当前 session 新 WINDOW 事件，检查该事件及之后的 usage.size 和非零 used；删除原200ms sleep。随后只跑：

```bash
/private/tmp/acp-cargo-low-disk test --offline --locked -p acp --test v1_turn -- --nocapture > /private/tmp/task3a-v1-turn-final.log 2>&1
```

退出0，7/7。未再跑无变化整套。结合最终关联套已通过的89项、v1_turn补跑7项、v2_turn补跑3项，当前关联覆盖为99项通过；这是三次实际运行的合计，不称单次全套99/99。最后仅测试夹具修改，未再次构建 CLI。最终警告清单早于此夹具修改，v1_turn 的这次改动做过源码自审和 Cargo test，未重复 Clippy。

最新同步准入回归明确 RED→GREEN：

```bash
/private/tmp/acp-cargo-low-disk test --offline --locked -p acp --lib admission_settles_exact_written_owner_before_watcher_runs -- --nocapture > /private/tmp/task3-admission-race-red.log 2>&1
/private/tmp/acp-cargo-low-disk test --offline --locked -p acp --lib admission_settles_exact_written_owner_before_watcher_runs -- --nocapture > /private/tmp/task3-admission-race-green.log 2>&1
```

RED 退出101（真实票据已写出，但未 yield 给 watcher 时下一准入 busy）；GREEN 退出0、1/1。该测试在最终关联套再次通过。

### 原始行为 RED/GREEN 对照

下表列实际日志对应的回归/结果；各原始日志保留输出，但较早日志没有保存 shell 命令头，不能从文件名推断当时所有 CLI 参数。可复验入口是本报告完整最终关联命令与日志中的实际 test 名称。

| 行为 | RED 原始日志 | 后续实际 GREEN / 备注 |
| --- | --- | --- |
| v1 两会话 prompt 同 batch gate 互等 | task3-batch-red.log | task3-batch-green.log；最终 receipt11/11 |
| 输入失败不能丢 physical close Pending | task3-physical-integration-red.log | task3-physical-green.log |
| SDK BrokenPipe 必须通知 Failed、不能假 Written | task3-termination-red.log | task3-termination-green.log |
| Gateway stop 不能丢 driver | task3-gateway-stop-red.log | task3-gateway-stop-green.log；最终 lib24/24 |
| v1 final 超时实际前台 owner 保持 | task3-final-owner-red-2.log | task3-final-owner-green.log；后强化真实 actor 第二轮 sampler 次数 |
| fork/resume 超时 guard + close authority | task3-setup-owner-red-2.log | task3-receipt-phase-green-3.log；最终 receipt11/11 |
| v2 late idle Written 后可释放原 foreground | task3-v2-owner-red-2.log | task3-receipt-phase-green.log 及最终 receipt11/11 |
| actual Failed 后 source/foreground/close 可达 | task3-actual-failure-red.log | task3-actual-failure-green.log；最终包含 v1 Failed 停 actor 后不执行 queued 第二轮 |
| 明确 prepare 失败不挂死空 foreground | task3-preparation-owner-red.log | 最终 receipt11/11 |
| prompt+close 同 batch 不等自身 slot | task3-owner-phase-green-2.log 中 receipt8/9 | task3-batch-close-green.log；后 exact group 全覆盖 |
| 不同 batch/独立 envelope close 不被泛拒 | task3a-focused-final.log、task3-close-context-green.log 中 concurrency1/2 | task3-close-context-green-2.log、task3-exact-batch-green.log；最终 concurrency2/2 |
| Written 后 deferred 仍保持；已提交 actor future Drop 仍保持 | 早期新测试编译/夹具失败不算行为 RED | task3-operation-owner-green-4.log 2/2；最终 lib 内再次通过 |
| v2 commands 当前 prompt idle 同步 | task3-phase1-focused-2.log commands11/13 + task3-commands-idle-diagnostic.log idle_count=0 | task3-commands-green.log13/13；最终再13/13 |
| 旧 fork physical gate 夹具修正 | task3a-focused-final-2.log transactions6/7 | task3-fork-gate-green.log1/1；最终 transactions7/7 |

### 编译/夹具失败与中间失败，不伪装成 RED 或全绿

- `task3-physical-red.log`：SDK 自身 lib tests 55 项编译诊断（缺 tokio dev dependency、旧 ConnectionTo/OutgoingMessageTx 构造签名等），未进入行为测试。真实 SDK 行为改走 ACP 集成入口；不声称 SDK lib tests 通过。
- `task3-final-owner-red.log`：初始空 sampler 未产生期望 final gate；后使用真实 scripted model completion，RED-2 才是行为证据。
- `task3-setup-owner-red.log`：early error response 被同 writer gate 挡住；后改观察 admission + actual mutation 拒绝。
- `task3-setup-owner-green.log`：错误认为 resume result 含 sessionId；`task3-setup-owner-green-2.log`、`task3-v2-owner-red.log`：v2 initialize 缺 info；修夹具后再运行。
- `task3-receipt-phase-green-2.log`：误把 running_turn API 当成包含 Draining；后改用真实 queued sampler 调用次数，保留业务责任断言。
- `task3-phase1-focused.log`：请求不存在的 --test extensions，未执行测试。
- `task3-operation-owner-green{,-2,-3}.log`：先后为编译问题、未 initialize/缺真实 ClientSubmission 的夹具问题、缺 Value 导入；green-4 才是2/2通过。
- `task3-owner-phase-green.log`：started 标记放错 v1 局部位置引发编译失败，随后按唯一 v2 锚点修正。
- `task3a-focused-final-2.log`：只有 transactions6/7失败，后续 v1/v2 turn 未运行；不是整套绿。
- 所有诊断日志、失败日志原文均保留；没有删除或弱化业务断言、增加 sleep 掩盖问题、只串行执行或宽泛 busy 重试。

## Clippy 与自审

首次严格命令：

```bash
/private/tmp/acp-cargo-low-disk clippy --offline --locked -p acp --lib --test receipt_lifecycle --test commands -- -D warnings
```

`task3a-clippy.log` 退出101，tools依赖24诊断，未执行到 acp。加 `--no-deps` 的 `task3a-clippy-nodeps.log` 退出101，acp33诊断；其中本阶段2项 let_unit_value 已修。其余31逐条对照 BASE 源码为未触及表达式，**没有完整重跑 BASE lint，不能称已证实 baseline 全量结果**。

最终警告清单（用途是新增改动行审计，不是严格通过）：

```bash
/private/tmp/acp-cargo-low-disk clippy --offline --locked -p acp --no-deps --lib --test receipt_lifecycle --test commands --test session_transactions > /private/tmp/task3a-clippy-final-inventory.log 2>&1
```

退出0，acp lib31 + common test2。新增回执模块/物理 gate/测试没有新诊断。`clippy-source-audit.md` 包含每项当前位置、BASE匹配位置与原表达式；未添加 allow，旧源码诊断交 Task8。严格 Clippy 仍未通过。

生产/测试 `git diff --check` 最后检查退出0。文档暂存时完整 diffcheck 仅指出18份原始 Cargo 日志结尾空行；为保留逐字节原始证据没有裁剪日志。Markdown与生产/测试分别检查无空白错误，`SHA256SUMS` 校验54份日志与 `/private/tmp` 原件一致。未改 Cargo.lock、全局环境、父计划与旧 pycache；父计划本身的已有改动和两个 pycache 仍保留工作树，不能 stage 到本阶段。

## 构建、CLI hash、未跑项

```bash
/private/tmp/acp-cargo-low-disk build --offline --locked -p nanobuild --bin nanobuild > /private/tmp/task3a-cli-build-final.log 2>&1
shasum -a 256 target/debug/nanobuild
```

当前实际 CLI 构建退出0（在最后仅修改 v1 usage 测试之前）；`target/debug/nanobuild` SHA256 为 `190aabea17715f311ba58bf279941e12e3e714cc51717ce2a8f055d81eb10489`。这是生产代码检查点 `67601caca7a638f9ab7d76021b8305df65b41f0b` 对应的 CLI 构建，之后只修改测试夹具/文档，没有重新构建或改生产。该 hash 不代表完整 Task3 验收。

未跑：真实 stdio（3C）、history 实际退出（3C）、3B exact-envelope/journal/child receipts、Task4全预算、全 workspace 默认39+2、真实 IDE/provider/helper 24组。Task2 的 connection_states_and_budget unknown/expired response BrokenPipe 仍交 Task8，没有冒称被当前 termination 回归覆盖。

## 安全执行与交接

初期两个泛编辑脚本被自动审批拒绝，分别涉及 SDK 截断风险及扫描括号批量删参数；被拒动作没有执行，随后改用核对唯一锚点的小 patch 完成安全替代。没有重试原被拒脚本或清理旧 workspace。单次测试 helper 抽取脚本 assertion 失败也未写文件，随后按明确53行范围重做。日志/报告不声称这些失败操作完成了实现。

当前工作树实现与测试由本代理独占；父只维护计划/ledger，其他准备为只读。完整 API/owner/close/group/测试 seam/后续注意见 `task-3-interface-handoff.md`。该文档明确新增 setup 前置登记 blocker。

生产/测试 checkpoint commit：`67601caca7a638f9ab7d76021b8305df65b41f0b`，标题 `fix(acp): checkpoint receipt ownership (INCOMPLETE setup admission)`，21个明确文件。报告和原始证据由后续文档提交保存。父计划和两个旧 pycache 未 stage；没有 push/merge。

3A 仍为 NEEDS_CONTEXT，不是 DONE_WITH_CONCERNS；独立审核等新实现者关闭 setup 窗口后统一审 BASE `abdc3e76d6a09cb51dcae47007c13fc3e99b02b7` 到最终 HEAD。Cargo 最后运行已退出，无后台 Cargo；本代理交还 host 唯一 Cargo owner。父 Task3 的3B/3C范围完整保留。
