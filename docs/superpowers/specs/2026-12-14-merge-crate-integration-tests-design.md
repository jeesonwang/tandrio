# 合并单 Crate 下的碎片集成测试文件

日期：2026-12-14  
状态：已实施

范围：工作区全部 10 个 crate（`agent`、`skills`、`protocol`、`sampler`、`mcp`、`chat`、`tools`、`tandrio`、`shell`、`acp`）的 `crates/*/tests/` 集成测试组织方式，以及根 [Cargo.toml](../../../Cargo.toml) 的 `[profile.dev]` 调试信息配置。  
不改变任何生产代码逻辑、公共 API、依赖关系或测试断言语义。

## 背景

当前工作区共有 **180 个**顶层 `crates/*/tests/*.rs` 集成测试目标：

- Cargo 会将每一个顶层 `tests/*.rs` 编译并链接为一个独立的可执行二进制文件，导致全工作区产生 ~180 次重型测试链接（尤其是依赖全栈重型依赖的 `acp` 53 个、`shell` 33 个、`tandrio` 18 个）。
- 共享测试辅助模块被反复重复编译：仅 `crates/acp/tests/common/`（12,300 LOC）就被 48 个测试目标各自 `mod common;` 编译 48 遍，`common/method_executor.rs` 被编译 11 遍，`method_cases/` 与 `shell/tests/support/aux_fixture.rs` 亦被多次重复编译。
- 不只链接阶段，连 `cargo clippy --workspace --all-targets` 与本地 `rust-analyzer` 都在重复解析与检查数十万行冗余测试辅助代码；同时默认 dev profile 保留完整依赖 debuginfo，进一步拖慢链接并推高 `target/` 磁盘占用。

## 目标

1. 将 10 个 crate 的集成测试从 **180 个**目标收口为 **18 个**（砍掉 **90%** 链接次数）：每个 crate 统一提供 1 个主入口 `crates/<crate>/tests/integration.rs`，原有非豁免测试文件移入 `crates/<crate>/tests/integration/<name>.rs` 作为子模块挂载。
2. 消除 `crates/acp/tests/common/`、`common/method_executor.rs`、`method_cases/`、`method_prompt_cancel_support/shared.rs` 与 `crates/shell/tests/support/aux_fixture.rs` 的多目标重复编译。
3. 保留必须独占操作系统进程全局状态的 8 个特殊测试目标不动，并对 `acp` 中 4 个无键（unkeyed）全局故障注入测试补充子进程自隔离，保证无论在 CI 的 `cargo nextest`（单测单进程）还是本地裸跑 `cargo test`（单二进制多线程）下均 100% 确定性通过。
4. 在根 `Cargo.toml` 启用 `[profile.dev]` 行号表级 debuginfo 并关闭第三方依赖 debuginfo，进一步缩短链接时间与 `target/` 体积。

## 非目标

- 不修改任何 `crates/*/src/` 生产代码逻辑。
- 不削弱或删减任何现有测试断言与测试用例覆盖率。
- 不修改全局状态隔离语义（不强行重构 `#[global_allocator]`、`set_global_default` 隐私证据测试或 `WriterReaper` 冷启动测试）。
- 不调整历史 spec / plan，也不修改 [docs/mcp.md](../../mcp.md) 中的历史验证记录。
- 本次不拆分新的 workspace `test-support` 辅助 crate（留作后续可选演进）。

## 方案对比与关键决策

| 方案 | 最终二进制数 | 核心取舍 | 结论 |
| --- | ---: | --- | --- |
| **方案 A（采用）**：全量收口 + 8 个进程独占测试豁免 + `[profile.dev]` 瘦身 | **18** | 拿走 90% 链接与重复编译收益，零篡改内存预算/隐私证据/冷启动隔离语义，风险最低 | **采用** |
| 方案 B：重改 5 个 `set_global_default` 隐私测试为共享路由 subscriber | 12 | 仅再少 5 个二进制，但需改动安全证据测试底层捕获逻辑，收益风险比不划算 | 放弃 |
| 方案 C：方案 A + 把 `acp/tests/common` 抽成独立库 crate | 18 | 可把 `common` 严格降至 1 遍，但需重构内部可见性与 manifest，适合作为后续增量 | 延后 |

### 10 个 Crate 收口对照表（180 → 18）

| Crate | 改造前 | 改造后 | 并入 `integration.rs` | 原位保留（进程独占豁免） |
| --- | ---: | ---: | ---: | --- |
| `acp` | 53 | 4 | 50 | `stdio_budget_accounting.rs`、`remote_error_privacy_evidence.rs`、`sdk_diagnostics_privacy.rs` |
| `shell` | 33 | 1 | 33 | — |
| `tools` | 23 | 1 | 23 | — |
| `chat` | 20 | 3 | 18 | `history_writer_buffer.rs`、`history_writer_reaper_startup.rs` |
| `tandrio` | 18 | 1 | 18 | — |
| `mcp` | 15 | 4 | 12 | `http_auth_privacy.rs`、`http_startup_privacy.rs`、`private_diagnostics.rs` |
| `sampler` | 7 | 1 | 7 | — |
| `protocol` | 5 | 1 | 5 | — |
| `skills` | 4 | 1 | 4 | — |
| `agent` | 2 | 1 | 2 | — |
| **合计** | **180** | **18** | **172** | **8** |

## 进程隔离与并发安全设计

### 1. 8 个进程独占豁免测试
1. `crates/acp/tests/stdio_budget_accounting.rs`：定义全局 `#[global_allocator]` 统计进程堆分配。
2. `crates/chat/tests/history_writer_buffer.rs`：定义全局 `#[global_allocator]` 统计进程堆分配。
3. `crates/chat/tests/history_writer_reaper_startup.rs`：验证进程首次启动时全局单例 `WriterReaper` 处于未初始化状态。
4. `crates/acp/tests/remote_error_privacy_evidence.rs`：调用 `tracing::subscriber::set_global_default` 独占进程全局日志订阅器。
5. `crates/acp/tests/sdk_diagnostics_privacy.rs`：调用 `tracing::subscriber::set_global_default` 独占进程全局日志订阅器。
6. `crates/mcp/tests/http_auth_privacy.rs`：调用 `tracing::subscriber::set_global_default` 独占进程全局日志订阅器。
7. `crates/mcp/tests/http_startup_privacy.rs`：调用 `tracing::subscriber::set_global_default` 独占进程全局日志订阅器。
8. `crates/mcp/tests/private_diagnostics.rs`：调用 `tracing::subscriber::set_global_default` 独占进程全局日志订阅器。

（`crates/sampler/tests/provider_error_logs.rs` 内部已使用 `OnceLock` 捕获且同 crate 内无其他 subscriber 设置者，可安全并入 `sampler/tests/integration.rs`。）

### 2. 统一进程级环境变量锁（`ENV_LOCK`）
- `crates/mcp/tests/integration.rs` 与 `crates/tandrio/tests/integration.rs` 在顶层各自声明唯一的 `pub(crate) static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());`。
- `mcp` 中的 `http_client`、`sse_client` 改用 `crate::ENV_LOCK.lock().await`。
- `tandrio` 中的 `cli_config`、`subagent_config_recovery`、`acp_credential_source` 统一共用 `crate::ENV_LOCK`：同步 `#[test]` 中使用 `blocking_lock()`，异步 `#[tokio::test]` 中使用 `.lock().await`（严禁在 Tokio 运行时内调用 `blocking_lock()`）。
- `sampler` 中的 `one_shot.rs` 通过 `crates/sampler/tests/integration.rs` 顶层共享的 `ENV_LOCK` 串行化修改，并以单守卫多 key（`TestEnvGuard::apply`）避免自死锁。

### 3. `current_exe() + --exact` 自举子进程名更新
文件移入 `tests/integration/<name>.rs` 后，测试全名由 `<fn_name>` 变为 `<name>::<fn_name>`。涉及的 12 个测试文件（`chat` 5 个、`tools` 3 个、`acp` 3 个、`tandrio` 1 个）需同步把 `--exact` 参数更新为模块限定名。

### 4. `acp` 4 个无键全局故障注入测试子进程自隔离
以下 4 个 `acp` 测试函数调用了不区分会话/路径的全局故障开关，在单二进制多线程 `cargo test` 下可能与并发用例互相干扰，因此在函数入口复用 `current_exe() + --exact` 自举隔离（与 `v2_updates.rs`、`pattern_ecma.rs` 相同，且断言子进程输出含 `"1 passed"` 防止假绿）：
- `auth::v1_and_v2_auth_cover_success_status_params_and_cancel`（`arm_auth_commit_gate`）
- `providers::provider_methods_cover_success_status_params_and_cancel`（`arm_auth_commit_gate`）
- `faults::actor_panic_yields_one_error_outcome`（`arm_next_turn_panic`）
- `observability::post_commit_notify_failure_keeps_a_terminal`（`fail_next_compaction_identity`）

### 5. `tools::bridge` `TMPDIR` 子进程自隔离
- `crates/tools/tests/integration/bridge.rs` 中的 `bash_registry_transfer_hands_over_process_output_and_private_state_file_without_cwd_pollute` 会扫描 `std::env::temp_dir()` 下的 `shell-*` 状态文件；为避免同进程并行运行的其他 `bash` 测试同时写入临时目录造成计数竞争，该用例通过 `current_exe() + --exact` 为子进程分配独立的 `tempfile::tempdir()` 作为 `TMPDIR`/`TEMP`/`TMP`。

## 路径、模块与属性适配规则

1. **目录与挂载方式**：原文件移至 `crates/<crate>/tests/integration/<name>.rs`，由 `crates/<crate>/tests/integration.rs` 通过 `#[path = "integration/<name>.rs"] mod <name>;` 挂载；不设置 `autotests = false`，且 `integration/` 内不放置 `main.rs`。
2. **`#![cfg(unix)]` 迁移**：9 个顶层带 `#![cfg(unix)]` 的文件移除文件级内属性，改为在 `integration.rs` 中写 `#[cfg(unix)] #[path = "integration/<name>.rs"] mod <name>;`。
3. **相对路径宏观调**：`include_str!` / `include_bytes!` 与未提升到 `integration.rs` 顶层的局部 `#[path = "..."]` 因源文件下沉一层，统一在路径前补一层 `../`（`env!("CARGO_MANIFEST_DIR")` 与 `CARGO_BIN_EXE_*` 不受影响）。
4. **共享辅助模块顶层提升**：
   - `acp`：`crates/acp/tests/common/` 保留原位（供 `integration.rs` 及 2 个豁免隐私测试共用）；`integration.rs` 顶层声明一次 `mod common;`、`#[path = "common/method_executor.rs"] pub mod method_executor;`、`#[path = "common/sdk_wire.rs"] mod sdk_wire;`、`method_cases` 各子模块与 `method_prompt_cancel_support`。各子模块移除重复的 `mod common;` / `pub mod method_executor;`，必要时改用 `use crate::...`。
   - `shell`：`integration.rs` 顶层声明一次 `#[path = "support/aux_fixture.rs"] mod aux_fixture;`，原 3 个使用文件改为 `use crate::aux_fixture;`。

## Dev Profile 优化

在根 [Cargo.toml](../../../Cargo.toml) 新增：
```toml
[profile.dev]
debug = "line-tables-only"

[profile.dev.package."*"]
debug = false
```
保留自身 crate 的文件与行号堆栈信息，同时去除第三方依赖的 DWARF 调试信息，降低链接耗时与 `target/` 体积。

## 验证清单

1. `cargo metadata --no-deps --format-version 1` 确认全工作区集成测试目标数精确为 **18**（10 个 `integration` + 8 个豁免目标）。
2. 检查 `crates/*/tests/integration/` 无孤儿未挂载 `.rs` 文件，且所有 crate 的 `#[test]` / `#[tokio::test` 数量与迁移前基线一致（无遗漏）。
3. `cargo fmt --all -- --check` 通过。
4. `cargo clippy --workspace --all-targets --no-deps --locked -- -D warnings` 与 `cargo check --workspace --all-features --locked` 零警告通过。
5. `cargo test --workspace --locked` 全量通过（验证多线程单二进制执行、统一 `ENV_LOCK` 以及所有 `current_exe() + --exact` 自举子进程均真正执行到目标用例）。
