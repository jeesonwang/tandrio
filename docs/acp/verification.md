# ACP 验证记录（Task 27）

工作树 `/Users/wjs/work/ossp/tandrio/.worktrees/acp-agent`，分支 `codex/acp-agent`。未提交。下面只记录已经实际执行的命令。

## 新目标

命令：

```text
/private/tmp/acp-cargo-low-disk test --offline -p acp --test method_matrix --test faults --test backpressure --test concurrency -- --test-threads=1
```

结果：PASS。method_matrix 3、faults 6、backpressure 5、concurrency 2，合计 16 passed / 0 failed。

覆盖：`MethodMatrix::run` 对 v1/v2 声明集合 `missing_declared_methods == 0`；v1 `session/set_model` 仅在 `nanobuild.legacyModelSelection` 对象门下。八个 JSON-RPC 码、`illegal_state`、未知资源和取消来自真实 router 响应，不来自 fixture 布尔值。五个 Review Focus 里需要排队的步骤用 `FaultScheduler` 的 gate/barrier，不用 sleep。终态 `idle`/`tool`/`terminal` 与 `terminal/kill`、`terminal/release` 各自都能走保留额度，普通流量不能占用；`AdmitKind::Other` 不能吃掉保留。`charge_raw` 在被调用时拒绝并在释放后归零；入站解析不调用它，也不把 SDK 队列再记进 512 MiB。内容帽测试里 `peak_acp_content_bytes` 等于 512 MiB 整额，多 1 字节被拒绝，drop 后为 0。自动错误把 `error.data` 计入字节。

## fmt

```text
/private/tmp/acp-cargo-low-disk fmt --all
/private/tmp/acp-cargo-low-disk fmt --all -- --check
```

第二次退出码 0。第一次 `--check` 失败，包含本任务文件和原先未格式化的测试；已用 `fmt --all` 收齐后再检查。

## clippy

```text
/private/tmp/acp-cargo-low-disk clippy --offline --workspace --all-targets -- -D warnings
```

结果：FAIL，退出码 101。不是本任务测试套件的通过。

已修并复核：

- `crates/skills/src/load.rs` 的 `needless_borrow`（`from_utf8(&bytes)` → `from_utf8(bytes)`）。
- `nanobuild` 两处未使用的 `User(user)` 绑定改为 `_user`。
- `advertise_meta(true)` 接到 v1 initialize 的 `_meta`。
- `rewind_candidates` 接到 rewind intake。`effect_json` 仅测试使用，已有 `cfg_attr(not(test), allow(dead_code))`，本次 clippy 未再把它列为死代码。

仍失败且不在本次产品修复范围内：`tools` 大量 `result_large_err` / `new_without_default` / `type_complexity`；`sampler` `SendError` 的 `result_large_err`；`acp` 既有 `too_many_arguments` 与 `BackendError` 大错误类型；vendor SDK `--all-targets` 的 `cfg(test)` 缺少 dev-dependencies，`lib test` 55 个编译错误（D06，未宣称已修）。

## workspace 测试

并行：

```text
/usr/bin/time -l /private/tmp/acp-cargo-low-disk test --offline --workspace --all-targets -- --test-threads=8
```

FAIL。`acp` 的 `observability` 两个用例失败：`undelivered_terminal_closes_the_connection`、`post_commit_notify_failure_keeps_a_terminal`。二者共用进程内 `script_compaction_notify_faults`。单独重跑 `undelivered_terminal_closes_the_connection` 为 PASS。`/usr/bin/time -l`：maximum resident set size `1958756352` 字节（约 1.82 GiB），peak memory footprint `125862488`。套件在该失败处停止，后面的 crate 没有跑完。

串行：

```text
/usr/bin/time -l /private/tmp/acp-cargo-low-disk test --offline --workspace --all-targets -- --test-threads=1
```

FAIL，停在 `acp` `session_transactions::sdk_fork_response_must_be_written_before_target_mutation_admission`（3 秒内 `handles`/`session_count` 未同时到 2）。把本任务已跟踪改动 `git stash` 后，同一命令对原代码同样在该断言超时失败，因此不把它记成这次预算改动引入的回归。maximum resident set size `1927888896`，peak memory footprint `118555224`。`observability` 五个用例在这次串行里全部 PASS。

随后：

```text
/usr/bin/time -l /private/tmp/acp-cargo-low-disk test --offline -p acp --test sessions --test subagents --test v1_turn --test v2_turn --test v2_updates -- --test-threads=1
```

FAIL。`sessions` 18 passed / 3 failed：`idle_v1_consumer_faults_on_corrupt_journal`、`idle_v1_consumer_faults_on_partial_outbox_admission_and_waits_writer`、`idle_v1_consumer_faults_on_required_config_rejection`。失败点是 2 秒内 `consumer_failure()` 仍为 None；config 用例的 trace 里 mode 更新已经写出。maximum resident set size `1305247744`，peak memory footprint `90997264`。`--exclude acp` 的其余 workspace 测试因 `&&` 没有启动。

## 资源峰值（协议帽）

`backpressure::shared_content_budget_rejects_before_queue_growth_and_refunds`：把 `ContentBudget` 填到 `512 * 1024 * 1024` 后多 1 字节失败；drop 后 `snapshot.bytes == 0`。这是内容账本帽，不是进程 RSS。进程 RSS 见上面的 `time -l`。

## 2026-10-22 复跑

```text
/private/tmp/acp-cargo-low-disk test --offline -p acp --test sessions idle_v1_consumer_faults -- --test-threads=1
```

PASS。3 passed，0.09s。日志 `/private/tmp/task27-sessions-faults-green.log`。

```text
/private/tmp/acp-cargo-low-disk test --offline -p acp --test observability -- --test-threads=8
```

PASS。5 passed，33.88s。日志 `/private/tmp/task27-observability-parallel-green.log`。压缩故障脚本按 session id 分开，并行不再互相弹出。

```text
/private/tmp/acp-cargo-low-disk test --offline -p acp --test method_matrix --test faults --test backpressure --test concurrency -- --test-threads=1
```

PASS。5 + 2 + 6 + 3 = 16 passed。日志 `/private/tmp/task27-matrix-green.log`。

## 未宣称

全 workspace `cargo test` 与全 workspace `clippy -D warnings` 都没有 PASS。`sdk_fork_response_must_be_written_before_target_mutation_admission` 在 `9cacd29` 上同样超时。没有提交。

## Task 28 追加

没有重跑上面的全 workspace 测试或全 workspace clippy，也不把它们改成 PASS。本任务实际跑过的命令和真实 IDE 缺口写在 [interop.md](interop.md)。其中与本次 `read_file` 修改直接相关的是：

```text
/private/tmp/acp-cargo-low-disk test --offline -p tools --lib implementations::read_file::tests -- --test-threads=1
```

17 passed，0 failed。这不等于 workspace 通过。


## 2026-11-06 Task 9A：只追加离线阶段

MAIN 和 Task 9A 的证据索引只存在于生成它们的本地工作树中，不随 Git 提交。新的检出可能缺少这些历史索引。最终验收须在冻结版本上重新采集证据。

上文是保留的 Task 27/28 历史记录，其 FAIL、重跑结果和命令不改写为当前最终结果。本次 `PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts/tests -p test_acp_interop.py -v` 的离线范围、RED/GREEN 与源码 hash 见 [Task 9A](../../evidence/acp-acceptance-20261105/task-9A/index.md)。它不绑定 socket、不运行真实 Agent/SDK/provider/IDE/Docker，也不运行 workspace 或 strict Clippy 最终门。

MAIN 仍是动态状态依据；`verified_revision=UNSET`，24 组仍 **OPEN / NOT_RUN**。用户终端最终脚本须在冻结源码、准确工具链和对应 binary 上重新固定并独立审核。先前 SDK/HTTPS 脚本及 pins 仍 **STALE / ON HOLD**，本次没有刷新或推荐它们。
