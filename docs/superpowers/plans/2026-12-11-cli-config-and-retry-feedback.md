# `-p`、配置诊断与重试反馈 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 加固 `-p` 的 stdout 写失败与 Unix `SIGPIPE` 退出语义、统一 `--config` 入口校验与安全配置诊断（缺失/损坏/合并校验来源定位），并打通 429 与短暂网络故障的端到端重试倒计时反馈。

**Architecture:** 拆分为 4 个彼此边界清晰、可分批独立交付的任务：Task 1 在 CLI 入口拦截误用 `--config` 并在 `-p` 实现收尾后再按 `SIGPIPE` 终止的 stdout/stderr 容错；Task 2a 为 `ConfigDocument` 增加 TOML 跨度行列计算、脱敏解析诊断与普通/ACP 共用的安全启动诊断出口；Task 2b 在同一 `ConfigDocument` 上建立合并后校验错误的精确来源（文件行列 / 环境变量 / CLI 参数 / 多来源组合）对照追踪；Task 3 让 `sampler` 单次计算等待时长并在发起下一次请求前发射 `RetryAttemptStarted`，经 `shell` 驱动 TUI 倒计时与 `-p` stderr 重试行。

**Tech Stack:** Rust 2021、Clap 4、Tokio（含 `tokio::time::pause` 可控时钟测试）、`toml_edit` span、`libc`（Unix `SIGPIPE` 恢复与自发信号）、`tracing`、`wiremock`。

**Spec:** [第二批 · `-p`、配置和重试反馈](../specs/2026-12-10-session-ux-and-reliability-design.md#-p配置和重试反馈)。本计划内任务可独立发布；因与计划二存在共用文件，推荐整体顺序：**计划一 → 计划三 → 计划二**。

## Global Constraints

- `--config` 仅允许配合 `--acp-login` 使用；任何其他入口（TUI、`-p`、`--acp` 等）传入 `--config` 时，必须在加载配置前退出状态 `2`。
- `-p` 的 `Completed` 和 `WaitingUser` 仅在 stdout 写入与 `flush()` 都成功时返回 `0`；Unix 下 stdout `BrokenPipe` 在完成会话关闭、子任务收尾与剩余事件消费后，由 CLI 顶层恢复 `SIGPIPE` 为 `SIG_DFL`、解除线程屏蔽并向自身重发 `SIGPIPE`（shell 看到 `141`）；其他 stdout 错误退出 `1` 并尽力向 stderr 诊断；stderr 写失败不得阻断消费 `TurnEnded` 与完成收尾。
- 普通 TUI 与 `-p` 读取 `~/.tandrio/config.toml`，ACP 读取所选状态目录下的 `.tandrio/config.toml`，每次启动各读一次 TOML；`NotFound` 按空文件配置正常启动。
- TOML 解析失败归类为 `InvalidData` 语义并在启动会话前以非零状态退出，损坏文件原地保留、不创建备份、不回退默认配置；行列从同一次读取的 `span()` 按 1 起始计算（无跨度回退 `1:1`）；诊断使用脱敏后的 `message()`，stderr 与日志均省略 TOML 原文、错误行摘录、原始解析错误链与凭据。
- 普通与 ACP 共用安全启动诊断出口：运行期日志未初始化前也能记录一次 error 级事件；有独立启动日志出口时记录到该出口并向 stderr 输出一行 `{文件路径}:{行}:{列}: {错误信息}`；无独立出口时该行 stderr 即作为启动错误日志；ACP 诊断也走 stderr。对非文件损坏类错误（如缺少 API key），普通 CLI/TUI 保留既有操作提示，ACP 保持安全单行输出。
- 合并后校验失败按实际生效值追溯来源：TOML 字段用同一份 `ConfigDocument` 跨度定位文件与行列；环境/CLI 覆盖标明对应来源；仅在多来源组合后出现的错误报告合并校验错误及可定位来源。
- 429 或短暂网络故障时，`sampler` 计算一次实际等待时长，先在重试状态中记录该时长与等待开始时间，再发布请求 ID、重试序号（原始请求之后的重试次数）、上限、等待时长与安全的原因类别（省略 provider 原始响应正文）；当前 `MAX_RETRIES = 2`（运行时显示 `retry 1/2`、`retry 2/2`，规格中的 `retry 2/3 in 4s` 为展示格式示例，按实际 `max_retries` 动态格式化）；TUI 据等待时长与收到事件时刻计算剩余等待时间，`-p` 每次安排重试向 stderr 写一行；退避结束、发起下次请求前即按请求 ID 与重试序号结束倒计时转回等待响应（发生在 provider 返回响应之前）；轮次结束、取消、切换会话或请求被替换时清除状态并丢弃旧请求/旧序号事件。
- 新增测试名称、夹具正文和断言消息优先使用英文。按 `rust-dev` 串行运行 Cargo，每个任务只暂存所列文件。

## Review Focus

- Unix 下 Rust 运行时默认忽略 `SIGPIPE`：必须先完成 `handle.retire().await`（可通过会话 JSONL 已落盘最终回复佐证）再恢复 `SIG_DFL`、解除屏蔽并 `libc::raise(libc::SIGPIPE)`，使父进程 `ExitStatusExt::signal()` 看到 `Some(SIGPIPE)` 且 shell 看到 `141`。见 Task 1。
- `--config` 配合普通 TUI、`-p` 或 `--acp` 且主目录存在损坏 TOML 时，必须在读配置前退出 2，stderr 报告 `--config` 用法冲突而非 TOML 报错。见 Task 1。
- TOML 语法错误行内直接出现凭据哨兵（如未闭合引号 `api_key = "sk-sentinel-secret`）或 `toml_edit` `message()` 夹带非法片段时，脱敏必须在进入错误结构体、stderr 与日志前完成。见 Task 2a。
- HTTP 503 携带 `Retry-After` 头时虽然命中 `RetryClass::RetryRateLimit`，其安全原因类别必须是 `ServerError` 而非 `RateLimited`；只有 HTTP 429 或明确限流提示才归类为 `RateLimited`。见 Task 3。
- 退避归零后下一次 HTTP 请求发出但 provider 长时间未返回首字节时，必须通过 `RetryAttemptStarted` 在响应前切回 `Waiting for response…`；旧 `request_id` 或更低 `attempt` 的迟到事件不得覆盖或提前清除新请求的倒计时。见 Task 3。

---

## 文件分工

| 文件 | 职责 |
| --- | --- |
| `crates/tandrio/src/cli.rs`、`crates/tandrio/src/main.rs`、`crates/tandrio/src/lib.rs`、`crates/tandrio/src/headless.rs`、`crates/tandrio/src/acp_factory.rs` | `--config` 入口守卫、`-p` stdout 写与 flush 校验、stderr 写容错、收尾后 Unix `SIGPIPE` 终止 |
| `crates/tandrio/src/config/{document.rs,schema.rs,mod.rs}`、`crates/tandrio/src/lib.rs`、`crates/tandrio/src/acp_factory.rs` | Task 2a：TOML 跨度行列计算、脱敏解析诊断与普通/ACP 统一安全启动诊断出口 |
| `crates/tandrio/src/config/{document.rs,schema.rs,mod.rs,providers.rs,models.rs,policy.rs,acp.rs,small_model.rs,subagents.rs}` | Task 2b：合并后校验错误的文件行列 / 环境变量 / CLI / 多来源组合精准追溯 |
| `crates/sampler/src/{retry.rs,events.rs,actor.rs,lib.rs,scripted.rs,delivery.rs,native_request_tests.rs}`、`crates/sampler/tests/{chat_completions_sse.rs,responses_sse.rs,messages_sse.rs,provider_errors.rs}`、`crates/shell/src/session/{events.rs,turn.rs}`、`crates/shell/src/subagents/manager_tests.rs`、`crates/shell/tests/turn_loop.rs`、`crates/acp/src/events/{v1.rs,v2.rs}`、`crates/tandrio/src/tui/{turn_status.rs,transcript.rs}`、`crates/tandrio/src/headless.rs` | Task 3：端到端重试状态、安全原因分类、`RetryAttemptStarted`、TUI 倒计时、`-p` stderr 行与全工作区穷举匹配更新 |

### Task 1 — `--config` 入口校验与 `-p` stdout 失败 / Unix `SIGPIPE` (`141`) 收尾

**Files:**
- Modify: `crates/tandrio/src/cli.rs`
- Modify: `crates/tandrio/src/headless.rs`
- Modify: `crates/tandrio/src/lib.rs`
- Modify: `crates/tandrio/src/main.rs`
- Modify: `crates/tandrio/src/acp_factory.rs`
- Test: `crates/tandrio/src/headless.rs`、`crates/tandrio/tests/cli_config.rs`、`crates/tandrio/tests/headless.rs`

**Interfaces:**
- `crate::cli::config_flag_conflict(cli: &Cli) -> Option<&'static str>`：当 `cli.config.is_some() && !cli.acp_login` 时返回 `Some("`--config` requires --acp-login")`。
- `crate::headless::HeadlessExit`: `#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub enum HeadlessExit { Code(i32), BrokenPipe }`（保留 `run_headless(...) -> i32` 兼容既有测试，新增 `run_headless_exit(...) -> HeadlessExit` 与 `run_headless_with_event_observer_exit(...) -> HeadlessExit`）。
- `crate::ProcessExit`: `#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub enum ProcessExit { Code(i32), Sigpipe }` 与 `pub async fn run_standalone_exit(cli: Cli, env: EnvSnapshot, home: Option<PathBuf>) -> ProcessExit`。`main.rs` 收到 `ProcessExit::Sigpipe` 时在所有异步收尾结束后调用 `terminate_with_sigpipe()`。

- [ ] **Step 1: 写失败测试**

  在 `crates/tandrio/tests/cli_config.rs`、`crates/tandrio/src/headless.rs` 与 `crates/tandrio/tests/headless.rs`（复用其现有 `MockServer` 夹具）添加测试：

```rust
// crates/tandrio/tests/cli_config.rs — config_flag_outside_acp_login_exits_2_before_loading_config
// Verify TUI (`tandrio --config bad.toml`), `-p` (`tandrio -p hi --config bad.toml`), and `--acp`
// (`tandrio --acp --config bad.toml`) all exit 2 even when home config is corrupt TOML,
// and stderr mentions `--config` / `--acp-login` rather than TOML parse error.

// crates/tandrio/src/headless.rs — headless_stdout_write_and_flush_errors_control_exit
// 1. Completed & WaitingUser with BrokenPipe on write or flush -> returns HeadlessExit::BrokenPipe
//    ONLY AFTER handle.retire() and event drain have completed.
// 2. Completed & WaitingUser with non-BrokenPipe ErrorKind::Other on write or flush -> returns Code(1)
//    and writes diagnostic to stderr.
// 3. Failing stderr writer during streaming events still consumes TurnEnded and finishes retire().

// crates/tandrio/tests/headless.rs (#[cfg(unix)]) — headless_broken_pipe_terminates_via_sigpipe_after_cleanup
// Spawn actual `tandrio -p` binary against MockServer with stdout pipe closed before final answer:
// - Assert child ExitStatusExt::signal() == Some(libc::SIGPIPE).
// - Assert `sh -c '...'` wrapper sees exit status 141.
// - Assert the session JSONL under temp HOME contains the committed final assistant reply
//   (proving cleanup/retire completed before SIGPIPE terminated the process).
```

- [ ] **Step 2: 确认失败**

  串行运行：
  - `cargo test -p tandrio --lib headless:: --message-format short`
  - `cargo test -p tandrio --test cli_config config_flag_outside_acp_login --message-format short`
  - `cargo test -p tandrio --test headless headless_broken_pipe_terminates_via_sigpipe_after_cleanup --message-format short`
  确认失败。

- [ ] **Step 3: 实现 `--config` 守卫与 `-p` stdout/SIGPIPE 收尾**

  1. 在 `cli.rs` 添加 `config_flag_conflict(&Cli)`；在 `main.rs`、`lib.rs::run_with_tracing` 与 `acp_factory.rs::run_acp` 最前部（早于任何配置读取）检查 `config_flag_conflict`，命中则向 stderr 报错并返回 `2`。
  2. 在 `headless.rs` 中：
     - 将 `SessionEvent::TurnEnded { .. }` 的 `saw_turn_end = true` 判定独立于 `write_headless_event` 的 stderr 写入结果，确保即便 stderr 写失败也必定消费 `TurnEnded`、调用 `events.finish_write()` 并完成 `handle.retire().await`。
     - 为 `Completed { final_text }` 和 `WaitingUser { message, .. }` 统一执行 `writeln!(stdout, ...)` 与 `stdout.flush()`：都成功记 `HeadlessExit::Code(0)`；任一步返回 `io::ErrorKind::BrokenPipe` 记 `HeadlessExit::BrokenPipe`；其他 I/O 错误尽力向 stderr 输出诊断并记 `HeadlessExit::Code(1)`。
     - 保持后续 `handle.retire().await`、剩余事件排空与最终 `agent_snapshots` 全部执行完毕；当 `HeadlessExit::BrokenPipe` 且清理报告非干净时，仍尽力向 stderr 输出清理诊断，返回值保持 `HeadlessExit::BrokenPipe`。
  3. 在 `lib.rs` 返回 `ProcessExit::Sigpipe`；在 `main.rs`（`#[cfg(unix)]`）待 `runtime_main` 返回后，通过 `libc::signal(libc::SIGPIPE, libc::SIG_DFL)` + `libc::pthread_sigmask(libc::SIG_UNBLOCK, ...)` + `libc::raise(libc::SIGPIPE)` 按系统默认 `SIGPIPE` 终止（附 `// SAFETY:` 注释）。

- [ ] **Step 4: 验证**

  串行运行：
  - `cargo test -p tandrio --lib headless:: --message-format short`
  - `cargo test -p tandrio --test cli_config config_flag_outside_acp_login --message-format short`
  - `cargo test -p tandrio --test headless headless_broken_pipe_terminates_via_sigpipe_after_cleanup --message-format short`
  确认全部通过。

- [ ] **Step 5: 提交**

  只暂存 Task 1 所列文件，提交 `fix(cli): enforce --config guard and headless stdout/SIGPIPE exit`。

### Task 2a — 配置缺失、TOML 损坏脱敏诊断与统一启动诊断出口

**Files:**
- Modify: `crates/tandrio/src/config/document.rs`
- Modify: `crates/tandrio/src/config/schema.rs`
- Modify: `crates/tandrio/src/config/mod.rs`
- Modify: `crates/tandrio/src/lib.rs`
- Modify: `crates/tandrio/src/acp_factory.rs`
- Test: `crates/tandrio/src/config/document.rs`、`crates/tandrio/src/config/mod.rs`、`crates/tandrio/tests/cli_config.rs`

**Interfaces:**
- Produces (consumed by Task 2b):
  - `pub struct ConfigLocation { pub path: PathBuf, pub line: usize, pub column: usize }`（1-based，缺 span 回退 `1:1`）。
  - `pub enum ConfigValueOrigin { File(ConfigLocation), Env(&'static str), Cli(&'static str), Merged(Vec<ConfigValueOrigin>) }`。
  - `pub struct StartupConfigDiagnostic { pub io_kind: std::io::ErrorKind, pub origin: Option<ConfigValueOrigin>, pub message: String }`，提供 `pub fn format_single_line(&self) -> String`（`File(loc)` → `"{}:{}:{}: {}"`；`Env`/`Cli`/`Merged` → 带清晰来源前缀的单行消息）。
  - `ConfigDocument::parse_with_path(text: Option<&str>, path: Option<&Path>) -> Result<Self, ConfigError>`、`ConfigDocument::source_path(&self) -> Option<&Path>`、`ConfigDocument::location_for_span(&self, span: Option<std::ops::Range<usize>>) -> Option<ConfigLocation>`、`ConfigDocument::field_location(&self, key_path: &[&str]) -> Option<ConfigLocation>`。
  - `pub fn sanitize_config_diagnostic(raw: &str) -> String`（剥离引号内字面量、URL 凭据、疑似 key/token 与多行摘录）。
  - `ConfigError::io_error_kind(&self) -> std::io::ErrorKind`（TOML 解析失败返回 `ErrorKind::InvalidData`）与 `ConfigError::startup_diagnostic(&self) -> StartupConfigDiagnostic`。
  - `pub fn emit_startup_config_diagnostic(err: &ConfigError, acp: bool, stderr: &mut impl std::io::Write)`：
    - 当存在独立启动日志/tracing 订阅者时，发出一次脱敏 `tracing::error!(target: "tandrio::startup", ...)`；
    - 始终向 `stderr` 写出单行安全诊断；
    - 对文件解析失败、损坏或可定位配置错误，stderr 严格仅输出单行 `{文件路径}:{行}:{列}: {错误信息}`（省略 TOML 原文、错误行摘录、原始解析错误链与示例 TOML）；
    - 对 `MissingApiKey` 等非损坏/缺少凭据类错误，普通入口（`acp == false`）保留既有操作引导提示，ACP 入口（`acp == true`）仅输出安全单行。

- [ ] **Step 1: 写失败测试**

  在 `crates/tandrio/src/config/document.rs` 与 `crates/tandrio/tests/cli_config.rs` 编写测试：

```rust
// missing_default_config_starts_with_empty_file_in_tui_headless_and_acp
// NotFound on ~/.tandrio/config.toml or <acp_state_dir>/.tandrio/config.toml succeeds with env/CLI/defaults.

// corrupt_toml_returns_invalid_data_preserves_file_and_redacts_secret_sentinel
// Put `"sk-secret-sentinel-987654"` on broken TOML line (e.g. unterminated string) for TUI, -p, and ACP:
// - Non-zero exit before starting any session; err.io_error_kind() == io::ErrorKind::InvalidData.
// - Single-line stderr matches `{path}:{line}:{col}: {sanitized_message}` (and `1:1` when span is absent).
// - Neither stderr nor captured startup tracing error event contains `sk-secret-sentinel-987654`,
//   raw TOML line excerpt, raw parser chain, or example TOML block.
// - Original file bytes unchanged; no backup file created in directory.

// startup_diagnostic_works_with_and_without_tracing_subscriber
// 1. Without tracing subscriber: writes single sanitized line to stderr.
// 2. With installed startup tracing subscriber: records redacted error event AND writes single line to stderr.
```

- [ ] **Step 2: 确认失败**

  串行运行：`cargo test -p tandrio --lib config::document --message-format short` 与 `cargo test -p tandrio --test cli_config corrupt_toml_returns_invalid_data --message-format short`。确认旧实现不携带路径/行列且输出示例 TOML。

- [ ] **Step 3: 实现 `ConfigDocument` 跨度定位、脱敏与统一启动诊断出口**

  1. 在 `config/document.rs`：
     - 保存 `source_path: Option<PathBuf>` 与字节行首索引表 `line_starts: Vec<usize>`（兼容 LF 与 CRLF，不暴露全文）。
     - 解析失败时通过 `toml_edit::TomlError::span()` 计算 1-based `(line, col)`（无跨度回退 `(1, 1)`），对 `err.message()` 应用 `sanitize_config_diagnostic`，构造带 `ConfigLocation` 与 `InvalidData` 语义的 `ConfigError::InvalidToml`。
     - 实现 `field_location(&self, key_path: &[&str]) -> Option<ConfigLocation>`（支持顶层键、嵌套表与 `providers` 数组/映射项 span 查找，供 Task 2b 使用）。
  2. 在 `config/mod.rs`：`read_startup_document` 与 `load_config_from_path` 将同一次读取的 `path` 传入 `ConfigDocument::parse_with_path(Some(&text), Some(path))`。
  3. 在 `config/schema.rs`、`lib.rs` 与 `acp_factory.rs`：实现 `emit_startup_config_diagnostic` 并接入普通启动错误出口与 ACP 启动错误出口（ACP 仍走 stderr，且移除旧 `print_acp_config_error` 重复分叉；保留普通入口 `MissingApiKey` 提示以不回退用户体验）。

- [ ] **Step 4: 验证**

  串行运行：
  - `cargo test -p tandrio --lib config:: --message-format short`
  - `cargo test -p tandrio --test cli_config --message-format short`
  - `cargo test -p tandrio --test acp_credential_source --message-format short`
  全部通过。

- [ ] **Step 5: 提交**

  只暂存 Task 2a 所列文件，提交 `fix(config): add span-located sanitized TOML parse diagnostics and shared startup sink`。

### Task 2b — 合并后校验失败的来源追溯与定位

**Files:**
- Modify: `crates/tandrio/src/config/document.rs`
- Modify: `crates/tandrio/src/config/schema.rs`
- Modify: `crates/tandrio/src/config/mod.rs`
- Modify: `crates/tandrio/src/config/providers.rs`
- Modify: `crates/tandrio/src/config/models.rs`
- Modify: `crates/tandrio/src/config/policy.rs`
- Modify: `crates/tandrio/src/config/acp.rs`
- Modify: `crates/tandrio/src/config/small_model.rs`
- Modify: `crates/tandrio/src/config/subagents.rs`
- Test: `crates/tandrio/src/config/mod.rs`、`crates/tandrio/tests/cli_config.rs`

**Interfaces:**
- Consumes: Task 2a 的 `ConfigLocation`、`ConfigValueOrigin`、`StartupConfigDiagnostic`、`ConfigDocument::field_location`、`sanitize_config_diagnostic`。
- Produces: 为合并后校验失败附加精确 `ConfigValueOrigin`（`ConfigError::with_origin(self, origin: ConfigValueOrigin) -> Self`），按以下对照表绑定实际生效值来源：

| `ConfigError` 类型 | TOML 字段路径 | 环境变量来源 | CLI 参数来源 | 多来源组合（`Merged`）触发条件 |
| --- | --- | --- | --- | --- |
| `BadBaseUrl` | `["base_url"]` 或 `["providers", <id>, "base_url"]` | `TANDRIO_BASE_URL` | `--base-url` | —（按最高优先级生效值定位） |
| `BadModelsUrl` | `["models_url"]` 或 `["providers", <id>, "models_url"]` | — | — | — |
| `BadApi` | `["api"]` 或 `["providers", <id>, "api"]` | — | `--api` | — |
| `BadAuthScheme` | `["auth_scheme"]` 或 `["providers", <id>, "auth_scheme"]` | — | — | — |
| `BadHeader` | `["headers", <k>]` 或 `["providers", <id>, "headers", <k>]` | — | — | — |
| `MissingApiKey` | `["auth_scheme"]` / `["providers", <id>]` | `TANDRIO_API_KEY` | — | 文件配置了非 `none` 认证/provider 且环境变量未提供 key |
| `UnknownModel` / `AmbiguousModel` | `["model"]` / `["provider"]` / `["providers"]` | `TANDRIO_MODEL` | `--model` | CLI/Env `--model` 与文件 `providers` 列表不匹配（报 `Merged([Cli/Env, File(providers)])`） |
| `BadPermissionRule` | `["permission", "rules"]` | — | — | — |
| `BadWritableRoot` | `["workspace", "writable_roots"]` | — | — | — |
| `BadSubagentConfig` | `["subagents", ...]` | — | — | — |
| `BadToolsConfig` | `["tools", ...]` | — | — | — |
| `BadAcp` | `["acp", ...]` | — | `--acp-state-dir` | ACP 活跃 profile 引用与文件 `acp` 表组合错误 |
| `StartupFailed`（如合并后缓存/端点组合校验失败） | 对应字段 span | 对应 `TANDRIO_*` | 对应 `--*` | 例如文件 `base_url` + CLI `--api` 组合不兼容，报 `Merged([File(...), Cli("--api")])` |

- [ ] **Step 1: 写失败测试**

  在 `crates/tandrio/src/config/mod.rs` 与 `crates/tandrio/tests/cli_config.rs` 添加测试：

```rust
// post_merge_validation_locates_toml_field_env_cli_and_combined_origins
// 1. Invalid `base_url` in TOML line 4 -> diagnostic begins with `{path}:4:{col}:` and redacts any URL credentials.
// 2. Invalid `base_url` via `TANDRIO_BASE_URL` -> diagnostic names `env TANDRIO_BASE_URL` (not file line).
// 3. Invalid `api` via `--api bogus` -> diagnostic names `cli --api`.
// 4. Valid TOML `providers` + `--model nonexistent/foo` -> diagnostic reports merged validation error
//    citing both `cli --model` and `{path}:{providers_line}:{col}`.
// 5. Invalid `[acp]` field in ACP startup -> diagnostic locates exact `{path}:{line}:{col}` in ACP config file.
// 6. Verify error values containing credential sentinels (e.g. bad header or URL with user:pass) are redacted.
```

- [ ] **Step 2: 确认失败**

  串行运行：`cargo test -p tandrio --lib post_merge_validation_locates_toml_field_env_cli_and_combined_origins --message-format short`。确认未附带来源定位。

- [ ] **Step 3: 实现合并后校验来源追溯**

  1. 在 `config/schema.rs` 为 `ConfigError` 添加携带可选 `ConfigValueOrigin` 的能力（通过包装变体或内部结构保留既有 `PartialEq`/匹配兼容，并确保 `BadBaseUrl`/`BadModelsUrl`/`BadHeader`/`BadAcp` 格式化时先经 `sanitize_config_diagnostic`）。
  2. 在 `config/mod.rs`、`providers.rs`、`models.rs`、`policy.rs`、`acp.rs`、`small_model.rs`、`subagents.rs` 按上表为每个合并后校验失败计算实际生效来源：
     - 生效值来自 CLI → `ConfigValueOrigin::Cli("--...")`；
     - 生效值来自 Env → `ConfigValueOrigin::Env("TANDRIO_...")`；
     - 生效值来自 TOML → 用同一份 `doc.field_location(...)` 得到 `ConfigValueOrigin::File(loc)`；
     - 错误由多来源组合触发 → 收集所有可定位来源封装为 `ConfigValueOrigin::Merged(origins)`。
  3. 确认单次启动仍只读取配置文件一次（复用同一 `ConfigDocument`）。

- [ ] **Step 4: 验证**

  串行运行：
  - `cargo test -p tandrio --lib config:: --message-format short`
  - `cargo test -p tandrio --test cli_config --message-format short`
  - `cargo test -p tandrio --test acp_credential_source --message-format short`
  - `cargo test -p tandrio --test mcp_config --message-format short`
  确认全部通过。

- [ ] **Step 5: 提交**

  只暂存 Task 2b 所列文件，提交 `fix(config): trace post-merge validation errors to file spans, env, CLI, or combined origins`。

### Task 3 — 429 与短暂网络故障的端到端重试倒计时反馈

**Files:**
- Modify: `crates/sampler/src/retry.rs`
- Modify: `crates/sampler/src/events.rs`
- Modify: `crates/sampler/src/actor.rs`
- Modify: `crates/sampler/src/lib.rs`
- Modify: `crates/sampler/src/scripted.rs`
- Modify: `crates/sampler/src/delivery.rs`
- Modify: `crates/sampler/src/native_request_tests.rs`
- Modify: `crates/sampler/tests/chat_completions_sse.rs`
- Modify: `crates/sampler/tests/responses_sse.rs`
- Modify: `crates/sampler/tests/messages_sse.rs`
- Modify: `crates/sampler/tests/provider_errors.rs`
- Modify: `crates/shell/src/session/events.rs`
- Modify: `crates/shell/src/session/turn.rs`
- Modify: `crates/shell/src/subagents/manager_tests.rs`
- Modify: `crates/shell/tests/turn_loop.rs`
- Modify: `crates/acp/src/events/v1.rs`
- Modify: `crates/acp/src/events/v2.rs`
- Modify: `crates/tandrio/src/tui/turn_status.rs`
- Modify: `crates/tandrio/src/tui/transcript.rs`
- Modify: `crates/tandrio/src/headless.rs`
- Test: `crates/sampler/src/actor.rs`、`crates/tandrio/src/tui/turn_status.rs`、`crates/tandrio/src/headless.rs`

**Interfaces:**
- `sampler::RetryReasonKind`:
  ```rust
  #[derive(Debug, Clone, Copy, PartialEq, Eq)]
  pub enum RetryReasonKind {
      RateLimited,
      ServerError,
      NetworkError,
      StreamInterrupted,
      TransientError,
  }
  ```
  含 `pub fn display_label(self) -> &'static str`（`"Rate limited"` / `"Server error"` / `"Network error"` / `"Stream interrupted"` / `"Transient error"`；绝不含 provider 原始响应正文）。
  分类规则：
  - HTTP 429 或带明确限流提示（`is_rate_limit_hint`）→ `RateLimited`；
  - HTTP 5xx / 408 / 409（含携带 `Retry-After` 的 503！）→ `ServerError`；
  - HTTP 发送/连接传输错误 → `NetworkError`；
  - SSE 流中途可重试故障（非限流）→ `StreamInterrupted`；
  - 其余可重试故障 → `TransientError`。
- `sampler::SamplingEvent`:
  - `Retrying { request_id: String, attempt: u32, max_retries: u32, delay: Duration, reason: RetryReasonKind }`（`attempt` 为原始请求后的 1-based 重试序号 `1..=max_retries`；当前 `MAX_RETRIES = 2`，TUI 与 `-p` 按字段动态格式化，故实际运行时显示 `retry 1/2`、`retry 2/2`；规格里的 `retry 2/3 in 4s` 为格式示例）。
  - `RetryAttemptStarted { request_id: String, attempt: u32 }`
- `shell::SessionEvent`:
  - `Retrying { request_id: String, attempt: u32, max_retries: u32, delay: Duration, reason: sampler::RetryReasonKind }`
  - `RetryAttemptStarted { request_id: String, attempt: u32 }`
- `tandrio::tui::turn_status::TurnStatus`:
  - `ActivityKind::Retrying { request_id: String, attempt: u32, max_retries: u32, delay: Duration, wait_started_at: Instant, reason: sampler::RetryReasonKind }`（以收到事件时的 `now: std::time::Instant` 作为 `wait_started_at`，不跨边界传递 `tokio::time::Instant`，避免与暂停时钟混用）。
  - 渲染格式：`"{reason_label} · retry {attempt}/{max_retries} in {remaining_secs}s"`，其中 `remaining_secs` 为 `delay.saturating_sub(now.saturating_duration_since(wait_started_at)).as_millis().div_ceil(1000)`（0 时为 `0s`）。
  - 收到匹配的 `RetryAttemptStarted { request_id, attempt }` 时立即切回 `ActivityKind::WaitingForResponse`；旧 `request_id` 或旧 `attempt` 事件直接丢弃；`TurnEnded`、`Error`、`StreamStarted`、取消、会话切换或新 `request_id` 替换时清除旧重试状态。

- [ ] **Step 1: 写失败测试**

  在 `crates/sampler/src/actor.rs`、`crates/tandrio/src/tui/turn_status.rs` 和 `crates/tandrio/src/headless.rs` 添加测试：

```rust
// crates/sampler/src/actor.rs — retry_records_delay_once_classifies_503_vs_429_and_emits_attempt_started_before_response
// With tokio::time::pause():
// 1. Mock server returns 429 with `Retry-After: 4` and secret sentinel in body on attempt 0,
//    then holds attempt 1 open behind a notify barrier:
//    - SamplingEvent::Retrying carries request_id, attempt == 1, max_retries == MAX_RETRIES,
//      delay == Duration::from_secs(4), reason == RetryReasonKind::RateLimited; logs/events omit raw body.
//    - Advance clock by 4s -> SamplingEvent::RetryAttemptStarted { request_id, attempt: 1 } arrives
//      BEFORE the held HTTP response is released.
// 2. Mock server returns 503 with `Retry-After: 3` -> reason == RetryReasonKind::ServerError (NOT RateLimited),
//    delay == Duration::from_secs(3).
// 3. Also cover final failure after exhausting MAX_RETRIES and cancellation during backoff sleep.

// crates/tandrio/src/tui/turn_status.rs — retry_countdown_ticks_exits_before_response_and_drops_stale_events
// 1. Apply SessionEvent::Retrying { request_id: "req-1", attempt: 2, max_retries: 3, delay: 4s, reason: RateLimited }:
//    at +0s -> "Rate limited · retry 2/3 in 4s"; at +1.5s -> "in 3s"; at +4s -> "in 0s".
// 2. Apply RetryAttemptStarted { request_id: "req-1", attempt: 2 } -> immediately "Waiting for response…" (exits "in 0s").
// 3. Stale RetryAttemptStarted or Retrying with old request_id or lower attempt is ignored.
// 4. New request_id replaces old retry state; TurnEnded / Error / cancel / clear() resets retry state.

// crates/tandrio/src/headless.rs — headless_writes_one_safe_stderr_line_per_scheduled_retry
// Emit SessionEvent::Retrying -> stderr contains single line `Rate limited · retry 1/2 in 4s` (no raw provider body).
```

- [ ] **Step 2: 确认失败**

  串行运行：
  - `cargo test -p sampler --lib retry_records_delay_once --message-format short`
  - `cargo test -p tandrio --lib turn_status::tests --message-format short`
  - `cargo test -p tandrio --lib headless:: --message-format short`
  确认字段缺失或断言失败。

- [ ] **Step 3: 实现端到端重试状态、事件、倒计时与全工作区调用点更新**

  1. 在 `crates/sampler/src/{retry.rs,events.rs,actor.rs,lib.rs}`：
     - 定义并导出 `RetryReasonKind` 与辅助分类函数（区分 429/限流 vs 503/服务器错误 vs 网络错误 vs 流中断）。
     - 在 `run_request` 中维护局部 `RetryWaitState { delay: Duration, started_at: tokio::time::Instant }`：
       - 当 `attempt > 0` 时，在 `do_attempt` 之前立即发送 `SamplingEvent::RetryAttemptStarted { request_id: request_id.clone(), attempt }`。
       - 收到 `AttemptOutcome::Retry` 且 `attempt < MAX_RETRIES` 时，单次计算 `delay = Duration::from_millis(backoff_ms(attempt, retry_after_ms))`，先写入 `RetryWaitState { delay, started_at: tokio::time::Instant::now() }`，再记录不含 provider 原始正文的 `tracing::info!` 并发送 `SamplingEvent::Retrying { request_id, attempt: attempt + 1, max_retries: MAX_RETRIES, delay, reason }`，最后 `tokio::time::sleep_until(state.started_at + state.delay)`（可被 `cancel.cancelled()` 中断）。
     - 同步更新 `crates/sampler/src/{scripted.rs,delivery.rs,native_request_tests.rs}` 与 `crates/sampler/tests/{chat_completions_sse.rs,responses_sse.rs,messages_sse.rs,provider_errors.rs}` 中对 `SamplingEvent::Retrying` 的构造和匹配。
  2. 在 `crates/shell/src/session/{events.rs,turn.rs}`：
     - 更新 `SessionEvent::Retrying` 并新增 `SessionEvent::RetryAttemptStarted { request_id, attempt }`，在 `turn.rs` 透传两类事件。
     - 同步更新 `crates/shell/src/subagents/manager_tests.rs` 与 `crates/shell/tests/turn_loop.rs`。
  3. 在 `crates/acp/src/events/{v1.rs,v2.rs}`：更新第 395 / 559 行的 `SessionEvent::Retrying { attempt, .. }` 解构并忽略 `SessionEvent::RetryAttemptStarted { .. }`。
  4. 在 `crates/tandrio/src/tui/{turn_status.rs,transcript.rs}`：
     - 在 `turn_status.rs` 追踪 `latest_retry_request: Option<(String, u32)>`，按 `wait_started_at = now` 动态计算倒计时，处理 `RetryAttemptStarted` 立即切回 `WaitingForResponse`，并按 `(request_id, attempt)` 过滤过期事件。
     - 更新 `transcript.rs` 第 514、7304、7348 行的 `SessionEvent::Retrying` 匹配/测试构造，并忽略 `SessionEvent::RetryAttemptStarted { .. }`。
  5. 在 `crates/tandrio/src/headless.rs`：在 `write_headless_event` 中处理 `SessionEvent::Retrying`，每次安排重试向 `stderr` 写一行 `"{label} · retry {attempt}/{max_retries} in {secs}s"`（`delay.as_millis().div_ceil(1000)` 秒），不含原始正文。

- [ ] **Step 4: 验证**

  串行运行：
  - `cargo test -p sampler --message-format short`
  - `cargo test -p shell --lib --message-format short`
  - `cargo test -p shell --test turn_loop --message-format short`
  - `cargo test -p acp --lib events:: --message-format short`
  - `cargo test -p tandrio --lib turn_status::tests --message-format short`
  - `cargo test -p tandrio --lib transcript::tests --message-format short`
  - `cargo test -p tandrio --lib headless:: --message-format short`
  - `cargo clippy -p sampler -p shell -p acp -p tandrio --all-targets --message-format short -- -D warnings`
  - `cargo fmt --check`
  确认全部测试与 lint 通过。

- [ ] **Step 5: 提交**

  只暂存 Task 3 所列文件，提交 `feat(retry): surface retry countdown and attempt-start state across sampler, TUI, and -p`。
