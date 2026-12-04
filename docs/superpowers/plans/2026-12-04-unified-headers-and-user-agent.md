# 统一请求头与默认 User-Agent Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 用统一的 `headers`（Provider 级 + Model 级，支持字面量 / 环境变量 / `!命令`）取代 `extra_headers` + `env_http_headers`，并为采样和模型发现请求补默认 `User-Agent: tandrio/<version>`。

**Architecture:** 配置层保存原始头值并标记 `HeaderValues { Literal, Config }`，受信任的本地配置用 `Config`，ACP 端点覆盖用 `Literal`。Sampler 在请求边界求值，使用求值来源决定重定向限制，将实际配置头值并入请求脱敏器，并在请求头组装完成后补默认 UA。子代理快照在现有持久化边界保护可能含动态凭据的提示缓存字段。

**Tech Stack:** Rust 1.88（`rust-toolchain.toml` 固定）、tokio（含 `process`）、reqwest 0.12、wiremock、toml / toml_edit。

**Spec:** `docs/superpowers/specs/2026-12-04-unified-headers-design.md`

## Global Constraints

- Cargo 约束（`.agents/skills/rust-dev`）：在仓库根目录复用现有 `target`，同一时刻只跑一个 Cargo 进程。测试、检查与 Clippy 加 `--offline`，测试按 crate 和用例定向。避免 release 构建、全量清理及 workspace 全量测试。
- 默认 UA 字符串固定为 `concat!("tandrio/", env!("CARGO_PKG_VERSION"))`（当前 `tandrio/0.1.0`），常量名 `sampler::DEFAULT_USER_AGENT`。
- `!cmd` 参数：`/bin/sh -c`，10 秒超时，失败退避 30 秒；日志不得出现命令文本或输出。
- `HeaderValues` 默认值必须是 `Literal`；只有受信任的本地配置路径显式设为 `Config`。
- 原始配置中的旧键 `extra_headers` / `env_http_headers` 只产生迁移告警。Task 3 保留冷恢复仍引用的旧解析接口，Task 4 迁移调用方后删除。
- 新字段名统一：`headers`（配置键）、`header_values`（Rust 字段）、`HeaderValues`（类型）。
- 开发分支：执行前由用户指定（建议基于 `main` 新开分支，如 `feat/unified-headers`）；每个 Task 结束提交一次。

## Review Focus

- 命令等待者取消、超时或遇到缓存失效时，共享执行由独立任务管理，旧代次结果只交给旧等待者（Task 1）。
- 解析值非法时在发请求前结束，向调用方公开的错误已脱敏。实际携带动态头的请求只跟随同来源重定向（Task 2）。
- `Authorization` 的环境变量缺失或为空时发送变量名字面量。显式空值或未产生值的命令头保留生成的鉴权头。默认 UA 排在提示缓存会话头之后（Task 2）。
- 顶层和具名 Provider 的旧键均产生迁移告警，包括不会合成隐式 Provider 的混合配置（Task 3）。
- ACP 覆盖保留原始值和 `Literal` 模式。CLI 切换模型、小模型和冷恢复沿用同一头合并规则，快照省略可能含动态凭据的缓存字段。只在成功的 `/model` 目录替换或 `/reload` 资源重载结束时清空缓存（Task 2、Task 4）。

---

### Task 1: sampler 头值解析模块

**Files:**
- Create: `crates/sampler/src/headers.rs`
- Modify: `crates/sampler/src/lib.rs`（`mod headers;` 与 `pub use`）

**Interfaces:**
- Produces（`crates/sampler/src/headers.rs`）：
  - `pub const DEFAULT_USER_AGENT: &str`
  - `#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)] pub enum HeaderValues { #[default] Literal, Config }`
  - `pub struct ResolvedRequestHeaders { pub pairs: Vec<(String, String)>, pub has_dynamic_values: bool }`
  - `pub async fn resolve_request_headers(raw: &[(String, String)], mode: HeaderValues) -> ResolvedRequestHeaders`
  - `pub fn invalidate_header_commands()`
- `lib.rs` 导出：`pub use headers::{invalidate_header_commands, resolve_request_headers, HeaderValues, ResolvedRequestHeaders, DEFAULT_USER_AGENT};`

- [x] **Step 1: 写失败测试（`headers.rs` 的 `#[cfg(test)] mod tests`，`#[tokio::test(flavor = "multi_thread", worker_threads = 4)]`）**

  用独立测试缓存实例隔离各用例，生产代码使用进程内共享实例。命令用例限定 Unix，使用独立临时目录和正确引用的路径。`counter_cmd` 先向 `count` 追加一行，再运行测试命令。`runs` 读取行数，文件尚未创建时返回零。通过受控 fixture 注入测试超时，环境变量名在各用例间唯一。

  - `hv_literal_mode_never_reads_env_or_runs_commands`：设置 `TANDRIO_HV_LITERAL=tok`，为第二个头配置计数命令。断言两项原样保留、计数为零、`has_dynamic_values == false`。
  - `hv_config_env_beats_literal_and_falls_back`：环境变量非空时返回值且标记为动态。分别用独立输入验证变量缺失和为空时返回变量名字面量，动态标记为假。
  - `hv_empty_values_are_omitted`：`("X-E","")` 与 `("X-F","!true")`（stdout 为空）都不出现在结果里。
  - `hv_command_stdout_is_trimmed_and_cached`：命令 `echo "  tok  "` 连续解析两次，值均为 `"tok"`、均标记为动态，`runs == 1`。
  - `hv_command_failure_omits_header_and_backs_off`：命令 `exit 1` 连续解析两次，头被省略，`runs == 1`。
  - `hv_command_timeout_omits_header_and_cleans_process_group`：短超时 fixture 启动带子进程的命令，先确认子进程已启动，再等待超时。断言省略头、直接子进程已被回收，组内子进程也终止。
  - `hv_concurrent_same_command_runs_once`：8 个并发 `resolve_request_headers` 调用同一命令，全部得到同一值，`runs == 1`。
  - `hv_invalidate_clears_cache_and_backoff`：成功命令缓存后 `invalidate_header_commands()`，再次解析 `runs == 2`；失败命令同理。
  - `hv_cancelled_waiter_leaves_shared_execution_running`：用同步点确认两名等待者共享同一命令后取消发起者，另一名仍收到值，`runs == 1`。两名都取消时，新等待者仍可接收同一次执行的结果。
  - `hv_invalidation_fences_in_flight_results`：保留旧执行等待者，推进代次后启动新执行。用同步点控制退出次序，验证旧等待者收到旧结果，后续请求只复用新结果，旧失败也无法为新代次写入退避。

- [x] **Step 2: 运行确认失败**

  Run: `cd /Users/wjs/work/ossp/tandrio && CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p sampler --offline hv_`
  Expected: 新增测试因解析接口或共享执行尚未实现而失败。确认过滤器命中新用例，避免零测试通过。

- [x] **Step 3: 实现 `crates/sampler/src/headers.rs`**

  按 spec §4–§5 解析和省略空值。以最终生效的同名头为准，实际使用命令输出或非空环境变量值时设置 `has_dynamic_values`，即使值恰好与变量名相同。返回的 `pairs` 只包含配置头，默认 UA 由 Task 2 在请求组装后补入。

  用进程级缓存记录当前代次、成功值、失败退避和执行中的共享结果。先登记共享结果再启动独立 Tokio 任务，任务持有子进程，调用方只等待结果。超时终止进程组并回收直接子进程，为运行时丢弃执行任务的路径保留进程组清理守卫。失效时切换代次并清空表，旧执行继续应答自己的等待者，写回缓存或退避前检查代次。按 spec 保持 Unix 平台限制和固定类别日志。

- [x] **Step 4: 运行确认通过**

  Run: `cd /Users/wjs/work/ossp/tandrio && CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p sampler --offline hv_`
  Expected: `hv_` 用例全部通过，Unix 上包含进程组、取消和代次用例。

- [x] **Step 5: Commit**

  ```bash
  git add crates/sampler/src/headers.rs crates/sampler/src/lib.rs
  git commit -m "feat(sampler): resolve dynamic request headers"
  ```

---

### Task 2: 请求组装、重定向与快照保护

**Files:**
- Modify: `crates/sampler/src/config.rs`（`SamplerConfig` 加字段，测试字面量）
- Modify: `crates/sampler/src/handle.rs`（`EndpointUpdate` 加字段、传递发现客户端、更新 `persistable_prompt_cache_overrides`）
- Modify: `crates/sampler/src/actor.rs`（EndpointUpdate→SamplerConfig 处约 L449；采样主循环约 L967；`do_attempt`；`send_encoded` 约 L1180）
- Modify: `crates/sampler/src/one_shot.rs`（约 L296、`run_single_attempt` 约 L371）
- Modify: `crates/sampler/src/models.rs`（配置发现约 L99；`discover_standard_models` 约 L249）
- Modify: `crates/sampler/src/client.rs`、`crates/sampler/src/access.rs`（默认 UA 与重定向受控客户端）
- Modify: `crates/sampler/src/redact.rs`
- Modify: `crates/acp/src/auth.rs`（授权字段比较、发现绑定、请求配置校验）
- Modify: `crates/shell/src/session/route_bind.rs`（`sampler_config_from_route`、`endpoint_from_sampler`）
- Modify: `crates/acp/src/factory.rs`（约 L380 `scope.header_values = endpoint.header_values;`）
- Modify（机械）：全部 `SamplerConfig { .. }` / `EndpointUpdate { .. }` 字面量补 `header_values: Default::default(),`，以编译器报错为准（`crates/shell`、`crates/acp`、`crates/tandrio`、`crates/sampler` 的 src 与 tests）。
- Test: `crates/sampler/tests/one_shot.rs`、`crates/sampler/src/native_request_tests.rs`、`crates/sampler/src/models.rs`、`crates/shell/src/subagents/config.rs`、`crates/acp/src/auth.rs` 的测试

**Interfaces:**
- Consumes（Task 1）：`HeaderValues`、`ResolvedRequestHeaders`、`resolve_request_headers`、`DEFAULT_USER_AGENT`。
- Produces：
  - `SamplerConfig.header_values: HeaderValues`、`EndpointUpdate.header_values: HeaderValues`。后者的派生相等比较包含字段，ACP 手写比较同步加入。
  - `ErrorRedactor::add_header_values(&mut self, headers: &[(String, String)])`；复用已有的原值、鉴权凭据与编码形式收集逻辑，并维持最长优先、去重。
  - `pub(crate) fn ensure_default_user_agent(headers: &mut reqwest::header::HeaderMap)`（`client.rs`）。
  - `send_encoded`、`do_attempt` 和 `run_single_attempt` 增加 `headers: &ResolvedRequestHeaders` 参数。

- [x] **Step 1: 写失败测试**

  `crates/sampler/tests/one_shot.rs`（复用本文件 `config_for` 与 `complete_once` 的既有调用方式，wiremock 用 `header("user-agent", ..)` 匹配）：
  - `headers_one_shot_sends_default_user_agent`：mock 匹配 `user-agent = sampler::DEFAULT_USER_AGENT` 返回正常响应，调用成功。
  - `headers_one_shot_configured_user_agent_wins`：`headers = [("user-agent","custom/1")]`，mock 匹配 `custom/1`。
  - `headers_one_shot_config_mode_resolves_env_and_redacts_errors`：`header_values = Config`，`headers = [("X-Secret","TANDRIO_HV_ONESHOT")]`，环境变量值 `dyn-secret-value`；mock 匹配 `x-secret = dyn-secret-value` 并返回 400，响应体含 `dyn-secret-value`；断言返回的错误 `format!("{err:?}")` 不含 `dyn-secret-value`。
  - `headers_one_shot_literal_mode_does_not_expand_env`：默认 `Literal`，同上环境变量，mock 匹配 `x-secret = TANDRIO_HV_ONESHOT`（字面量原样）。
  - `headers_one_shot_invalid_dynamic_value_is_config_error`：`Config`，`!printf 'a\nb'`，期望 `OneShotSamplingError::Sampling(SamplingError::Config { .. })`，mock 收到 0 次请求。
  - `headers_one_shot_authorization_fallback_and_omission`：在生成 Bearer 鉴权的配置下，环境变量缺失和为空分别断言发出变量名字面量，显式空字符串和 Unix 空输出命令分别断言保留生成的鉴权头。
  - `headers_one_shot_dynamic_redirect_stays_on_origin`：同来源重定向携带动态头并完成，跨来源重定向在原来源结束且目标收到零请求。用自建的裸 `reqwest::Client` 再断言动态头请求返回配置错误且两个目标都收到零请求。

  `crates/sampler/src/native_request_tests.rs`：
  - `headers_native_request_user_agent_precedence`：对三个采样后端断言缺省 UA；另测已设置的大小写混合配置 UA，以及名为 `User-Agent` 的提示缓存会话头。最后验证配置 UA 优先于提示缓存会话头。
  - `headers_native_request_config_header_is_redacted_in_events`：通过 `run_request` 或采样公开入口发请求，mock 断言已收到展开值并回显，在 `SamplingEvent::Error` 及发生重试时的 `SamplingEvent::Retrying` 中断言凭据已脱敏。再用非法动态值断言只发布配置错误，mock 收到零请求，且无重试事件。
  - `headers_native_request_dynamic_redirect_stays_on_origin`：与一次性请求同样验证两个来源，关闭提示缓存以独立验证动态头触发的限制。

  `crates/sampler/src/models.rs`：配置型发现分别测试继承与隔离，均发送默认 UA，显式继承时允许已配置 UA 覆盖。隔离分支用计数命令证明跳过求值。用两个来源验证动态头跟随同来源重定向、拦截跨来源重定向并保留发现回退，另验证标准发现的默认 UA、显式 UA 和禁止重定向。

  `crates/shell/src/subagents/config.rs`：将缓存键设为与动态环境变量头相同的值，并配置带可观测副作用的命令头。序列化 `PersistedRouteSettings`，断言整组提示缓存覆盖缺省，JSON 中无凭据，命令执行计数为零。再覆盖 `Literal` 路由沿用现有精确比对规则。

  `crates/acp/src/auth.rs`：使用相同头字节构造 `Literal` 与 `Config`，断言授权比较判定不同，发现绑定拒绝收到 `Config` 的 ACP 覆盖，发现后的回调也无法把已绑定的 `Literal` 改成 `Config`。验证 `Config` 只提前校验头名，`Literal` 保持现有值校验。

- [x] **Step 2: 运行确认失败**

  Run: `cd /Users/wjs/work/ossp/tandrio && CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p sampler --offline headers_`
  Expected: 编译失败（`header_values` 字段不存在）。

- [x] **Step 3: 加字段并让 workspace 重新编译**

  给 `SamplerConfig` 与 `EndpointUpdate` 加 `pub header_values: HeaderValues`。在 `from_config`、`actor.rs` 的 update→config、`route_bind.rs` 两个转换、`acp/src/factory.rs` 的 scope 拷贝处原样传递字段，其余字面量先补 `Default::default()`。在 ACP 的 `same_authorization_fields` 纳入该字段，`validate_discovery_binding` 要求覆盖配置为 `Literal`，`validate_config` 按模式选择只校验头名或同时校验头值。
  Run: `cd /Users/wjs/work/ossp/tandrio && CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo check --workspace --tests --offline`
  Expected: 退出 0（此时行为不变，所有现有调用方仍是 `Literal`）。

- [x] **Step 4: 在请求边界接入解析**

  - 在流式重试循环之前及一次性请求的发送之前各解析一次。在现有 `select!` 约定下监听取消，一次性请求还监听 deadline。将解析出的 `pairs` 加入本请求脱敏器，沿原有终止和重试事件边界发布错误。非法头值沿现有 `SamplingError::Config` 路径结束，发送计数为零。
  - 按 spec §4 的顺序应用鉴权、已解析配置头和适用的提示缓存会话头。构造 `reqwest::Request` 后用 `ensure_default_user_agent(request.headers_mut())` 补默认 UA。覆盖了鉴权头的配置值和已存在的 UA 按原有优先级保留。
  - 将 `has_dynamic_values` 与现有提示缓存重定向限制合并传给 `execute_tracked`。流式和配置型发现使用具备该策略的采样客户端，在 `handle.rs` 与 `access.rs` 保留其类型或已受控的不变量。一次性请求沿用 `tracks_redirects()` 的发送前保护，动态头也纳入此检查。拦截重定向时发布固定、适用的错误文案，保留现有提示缓存请求的错误契约。
  - 配置型模型发现只在 `inherit_request_config` 为真时解析与应用配置头，随后构造请求并补 UA。从 `access.rs` 和 `handle.rs` 传递受控客户端，使用 `execute_tracked`，保留现有 HTTP 超时和受控发现的总等待上限。跨来源重定向或非法头回退到已有窗口和能力。标准发现始终以 `Literal` 解析，在发送前补 UA，并保留其禁用重定向的客户端。
  - 在 `EndpointUpdate::persistable_prompt_cache_overrides` 实施 spec §6 的保守保护。对于带非空原始头值、且含自定义提示缓存键或会话头名的 `Config` 路由返回 `None`，让 `PersistedRouteSettings::from_route` 省略整组并在冷恢复时回读配置。其余路由继续用已有脱敏器比较端点值，整个路径不执行头命令。

- [x] **Step 5: 运行确认通过**

  Run: `cd /Users/wjs/work/ossp/tandrio && CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p sampler --offline headers_ && CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p sampler --offline`
  再运行 `cargo test -p shell --offline --lib subagents::config::` 和 `cargo test -p acp --offline --lib auth::`。
  Expected: 新增的 HTTP、快照和授权用例及相应既有用例通过。

- [x] **Step 6: Commit**

  ```bash
  git add -u crates
  git commit -m "feat(sampler): resolve headers at the request boundary and send default user agent"
  ```

---

### Task 3: tandrio 配置迁移、校验与合并

**Files:**
- Modify: `crates/tandrio/src/config.rs`（`CatalogFile`、`ProviderFile`、`ModelFileEntry`、`FileConfig`、`ProviderParts`、`ModelCapabilities`、`CONNECTION_KEYS`、配置解析与路由装配）
- Test: `crates/tandrio/tests/cli_config.rs`（重写 L320–403 一带）、`crates/tandrio/src/config.rs` 内联测试（约 L5289、L5679、L6659）、`crates/tandrio/tests/acp_credential_source.rs` L270、`crates/tandrio/tests/acp_stdio.rs` L328、`crates/tandrio/tests/cli_config.rs` L1017 / L1658（夹具里的 `extra_headers` / `env_http_headers` 改为 `headers`）

**Interfaces:**
- Produces（`config.rs`）：
  - `pub(crate) fn headers_from_map(map: &BTreeMap<String, String>) -> Result<Vec<(String, String)>, ConfigError>`。按 `BTreeMap` 键序用 `sampler::validate_header(name, "")` 校验头名，再用 `upsert_header` 保留最后一个同名键及其原始值。非法头名返回 `BadHeader`。
  - `pub(crate) fn merge_headers(base: &[(String, String)], overlay: &[(String, String)]) -> Vec<(String, String)>`：同名（ASCII 大小写不敏感）以 overlay 覆盖并采用 overlay 的拼写（沿用现有 `upsert_header` 语义）。
  - `ModelCapabilities.headers: Vec<(String, String)>`（仅模型级、未合并）；`ProviderDefinition.headers` 仍为 provider 级。
  - `AppConfig.headers` = `merge_headers(provider.headers, selected_model.headers)`。
- 迁移告警文案（逐字）：`provider {route_name}: extra_headers is no longer supported; use headers` 与 `provider {route_name}: env_http_headers is no longer supported; use headers with an environment variable name as the value`。顶层用 `default`，无法读取 Provider ID 时用 `<unknown>`。告警只使用配置键及路由标识。

- [x] **Step 1: 写失败测试（`cli_config.rs`，沿用该文件的 `load_config` / `empty_cli` / `EnvSnapshot::default()` 写法）**

  - `headers_top_level_are_parsed_unresolved`：顶层配置包含普通字面量、环境变量名、会创建计数文件的命令。断言 `cfg.headers` 保留原始字符串，计数文件不存在。另测未选 Provider 的头保持原始值。
  - `headers_model_level_overrides_provider_level_case_insensitively`：provider `headers = { "X-Tenant" = "p", "X-Only" = "p" }`，model `headers = { "x-tenant" = "m" }` → 选中该模型的 `cfg.headers` 含 `("x-tenant","m")` 与 `("X-Only","p")`，且不含 `X-Tenant`。
  - `headers_model_level_applies_only_to_that_model`：同 provider 两个模型，仅其一有 `headers`；`catalog` 中两个 `ModelCapabilities.headers` 分别为 `[("x-m","1")]` 与 `[]`。
  - `headers_duplicate_case_variants_follow_key_order`：用同一表内的 `X-Tenant` 和 `x-tenant` 锁定最后键及其拼写，并覆盖顶层 `[[models]]`。
  - `headers_invalid_name_at_provider_is_config_error`：`headers = { "bad name" = "v" }` → `Err(ConfigError::BadHeader(_))`。
  - `headers_invalid_name_at_model_drops_model_with_warning`：model 的 `headers = { "bad name" = "v" }`，provider 另有一个合法模型 → 该模型被丢弃，`catalog.warnings` 含 `invalid header for model`。
  - `headers_legacy_keys_warn_and_are_ignored`：具名 Provider 含两个旧键以及一个新头，断言旧值未读入，每个旧键恰有一条告警。
  - `headers_legacy_top_level_warns_without_default_provider`：顶层只含旧头键，旁边有有效的 `[[providers]]`。断言目录只有具名 Provider，顶层两条告警仍各出现一次。再加入字段校验失败的具名 Provider，断言其旧键仍告警。
  - 删除 `env_http_headers_resolves_from_environment`、`env_http_headers_missing_env_var_is_config_error`、`env_http_headers_empty_env_var_is_config_error`；把 `explicit_anthropic_version_is_preserved`、`extra_headers_and_query_params_are_parsed`、`invalid_header_name_is_config_error` 改写为使用 `headers`。

- [x] **Step 2: 运行确认失败**

  Run: `cd /Users/wjs/work/ossp/tandrio && CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio --offline --test cli_config headers_`
  Expected: 新增测试因字段或行为缺失而失败，尤其检查过滤器命中了两条迁移告警用例。

- [x] **Step 3: 实现解析与合并**

  给顶层、Provider 和 Model 的文件结构加入 `#[serde(default)] headers: BTreeMap<String, String>`，并在 `FileConfig`、`ProviderParts` 和装配函数传递该字段。在 `catalog_file_lenient` 的原始顶层表及 `provider_entries` 的原始 Provider 表上检测并移除旧键，早于类型转换、隐式 Provider 合成和 Provider 选择。每次读取由正式目录解析收集一次告警，辅助解析的内部告警不重复发布。`CONNECTION_KEYS` 用 `headers` 替换旧键。

  用 `headers_from_map` 替换 Provider 与隐式默认路由原有的头解析，保留 Provider 非法头名的告警和丢弃行为。在 `model_from_entry` 复用头名校验，错误时告警 `invalid header for model {provider}/{id}: {detail}` 并丢弃该项。给显式、合成和兜底模型构造点填充 `ModelCapabilities.headers`。`AppConfig` 通过 `merge_headers` 得到选中模型的头。

  此时冷恢复仍调用 `resolve_header_maps`。保留该函数、其底层实现、`ConfigError::MissingEnvVar` 及编译所需的匹配分支。目录装配已切换到新接口，删除目录专用的旧缺失环境变量告警转换。Task 4 删除最后的兼容代码。

- [x] **Step 4: 迁移其余夹具并运行**

  把 `config.rs` 与 `cli_config.rs` 里的正常配置夹具迁移为 `headers`。用于验证丢弃无效 Provider 的旧缺失变量夹具改用非法头名，用于验证缺失变量配置错误的断言改为验证新告警或保留原始值。ACP wire 夹具在 Task 4 随信任模式接入迁移，保留新增的旧键告警夹具。
  Run: `cd /Users/wjs/work/ossp/tandrio && CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio --offline --test cli_config && CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio --offline config::`
  Expected: PASS。

- [x] **Step 5: Commit**

  ```bash
  git add -u crates
  git commit -m "feat(config): replace extra_headers and env_http_headers with unified headers"
  ```

---

### Task 4: 信任边界、子代理恢复与重载失效

**Files:**
- Modify: `crates/tandrio/src/lib.rs`（`route_snapshot_for_model`、`catalog_route_snapshot`、`startup_route_from_config`、`run` 构造 `SamplerConfig`）
- Modify: `crates/tandrio/src/acp_auth.rs`（本地路由、覆盖、`SelectedSource::replace` 和旧错误分支）
- Modify: `crates/tandrio/src/acp_factory.rs`（`apply_overlay`、旧错误分支）
- Modify: `crates/acp/src/factory.rs`（`route_snapshot_for` 约 L681）、`crates/acp/src/auth.rs`（约 L159）
- Modify: `crates/tandrio/src/subagent_resolve.rs`（`TOP_LEVEL_DEFINITION_KEYS`、`resolved_headers`、`route_from_parts`）
- Modify: `crates/tandrio/src/config.rs`（冷恢复复用模型解析、删除旧接口）
- Modify: `crates/tandrio/src/session_ui/overlay_build.rs`（`/model` 目录替换与兜底）
- Modify: `crates/shell/src/session/actor.rs`（`apply_resources_reload_completed`）
- Test: `crates/tandrio/src/acp_factory.rs`、`crates/tandrio/src/session_ui/mod.rs`、`crates/tandrio/src/config.rs` 的测试，及 `crates/tandrio/tests/{subagent_config_recovery,acp_credential_source,acp_stdio}.rs`

**Interfaces:**
- Consumes（Task 1–3）：`sampler::HeaderValues`、`sampler::invalidate_header_commands`、`config::merge_headers`、`ModelCapabilities.headers`。
- Produces：`fn resolved_headers(source: &CatalogFile, view: ProviderView<'_>, provider_id: &str, model_id: &str) -> Result<Vec<(String, String)>, ReloadConfigError>`（无效原始配置映射为 `ConfigChanged`）。

- [x] **Step 1: 写失败测试**

  - `headers_acp_overlay_stays_literal`：先用本地配置生成 `Config` 路由，再经 ACP 应用含计数命令和同名环境变量的覆盖。检查路由及实际请求保持原始字节、模式为 `Literal`，命令计数为零。另测原有模型级头不会被带入覆盖端点。
  - `headers_catalog_and_small_model_routes_merge_config`：以两模型配置对比启动、`/model` 重建后切换的路由和 `[small_model]` 路由。断言各自使用正确的模型级覆盖值和 `Config` 模式。补卸载配置后的目录兜底用例，确认沿用当前路由的头和模式。
  - `headers_reload_invalidates_committed_changes_only`：用同一个 Unix 用例串行预热命令缓存和失败退避，走实际 `/model` 与 `/reload` 入口并等各自完成。成功操作后重新求值，`/settings`、ACP Provider 枚举、无效目录及失败或部分失败的资源重载保持原计数。标记该用例需要独立进程，用下列 `--ignored` 测试调用单独运行，隔离其他测试引发的全局失效。
  - `headers_subagent_recovery_matches_catalog`：使用带空白与重复 ID 的具名模型、顶层模型及合成模型覆盖冷恢复。比对正常目录的合并结果与恢复路由，末尾无效同名项不遮蔽前一个有效项。将含动态凭据的提示缓存键以 Task 2 的规则落盘为缺省，断言冷恢复从已验证的配置源重建且恢复阶段命令计数为零。

- [x] **Step 2: 运行确认失败**

  Run: `cargo test -p tandrio --offline --lib headers_`、`cargo test -p tandrio --offline --lib headers_reload_invalidates_committed_changes_only -- --ignored` 和 `cargo test -p tandrio --offline --test subagent_config_recovery headers_`。
  Expected: 新增的路由、重载和冷恢复测试在未接入处失败。

- [x] **Step 3: 实现**

  - 在 `route_snapshot_for_model` 和 `catalog_route_snapshot` 合并 Provider 与 Model 头并设为 `Config`，覆盖目录重建和 `[small_model]`。`startup_route_from_config`、`run`、`acp_auth` 的本地配置路由和已验证配置的冷恢复路由同样用 `Config`。`/model` 的 current-only 兜底保留当前路由的原始头和模式。
  - `acp_auth`、`acp_factory::apply_overlay`、`acp::factory::route_snapshot_for` 和 `acp/src/auth.rs` 中所有替换头的覆盖分支都同时替换端点头和模式。覆盖使用 `Literal`。内存 TOML 改写移除原 Provider 的 `headers` 与旧头键，再写入覆盖的 `headers` 表。最终采样配置只使用覆盖头。迁移 `acp_credential_source.rs`、`acp_stdio.rs` 原有配置夹具。
  - 在冷恢复读取已校验的配置文本时复用 `CatalogFile` 和 `parse_provider_models`。按 Provider ID 获取同一组类型化模型项，用目录相同的有效性规则、ID 修剪、最后一个有效重复项和合成条件选择保存的模型，再将其模型头与 Provider 原始头合并。保留现有提示缓存源回读。将 `headers` 加入 `TOP_LEVEL_DEFINITION_KEYS`，旧键只参与历史引用的指纹校验。
  - 冷恢复完成迁移后，删除 `resolve_header_maps`、`resolve_header_maps_with_policy`、`ConfigError::MissingEnvVar` 和剩余旧匹配分支，包括 `print_config_error`、`acp_auth::config_error`、`acp_factory.rs` 的错误映射。以 `rg 'resolve_header_maps|MissingEnvVar' crates/tandrio` 及 workspace 编译确认无遗留引用。
  - 在 `handle_model_command` 的目录替换成功分支、发布新目录前调用 `invalidate_header_commands()`。在 `apply_resources_reload_completed` 中仅当 `report.errors.is_empty()` 时失效，位置在发送完成通知和恢复队列之前。纯解析路径和失败回退保留缓存。

- [x] **Step 4: 运行确认通过**

  依次运行 `cargo check --workspace --tests --offline`、`cargo test -p tandrio --offline --lib headers_`、`cargo test -p tandrio --offline --lib headers_reload_invalidates_committed_changes_only -- --ignored`、`cargo test -p tandrio --offline --test subagent_config_recovery`、`cargo test -p tandrio --offline --test acp_credential_source` 和 `cargo test -p tandrio --offline --test acp_stdio`。
  Expected: 每条命令退出 0，确认路由切换、小模型、ACP 覆盖、缓存失效和冷恢复的新增用例都实际运行。

- [x] **Step 5: Commit**

  ```bash
  git add -u crates
  git commit -m "feat(config): trust local headers, keep ACP overlays literal, merge model headers on recovery"
  ```

---

### Task 5: 文档与整体验证

**Files:**
- Modify: `docs/configuration.md`（约 L25–26 示例块与 L118 段落）
- Commit: `docs/superpowers/specs/2026-12-04-unified-headers-design.md`
- Modify: `docs/superpowers/plans/2026-12-04-unified-headers-and-user-agent.md`（勾选并追加验收记录）

**Interfaces:** 无。

- [x] **Step 1: 更新 `docs/configuration.md`**

  把示例里的 `extra_headers` / `env_http_headers` 换成 `headers = { "x-tenant" = "acme", "x-token" = "TENANT_TOKEN", "x-dyn" = "!pass show tenant" }`。说明 Provider / Model 覆盖顺序、变量缺失或为空时发送变量名、显式空值和命令失败时省略头，以及迁移鉴权头时对生成鉴权的影响。说明命令的共享、超时和退避，区分 `/model` 目录刷新与 `/reload` 资源重载的失效时点。补上动态凭据的重定向规则、ACP 字面量模式、默认 UA 的插入顺序和旧键的告警。

- [x] **Step 2: 整体验证（逐条运行，同一时刻一个 cargo）**

  ```bash
  cd /Users/wjs/work/ossp/tandrio
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo check --workspace --tests --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p sampler --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio --offline --test cli_config
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio --offline --test subagent_config_recovery
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio --offline --test acp_credential_source
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio --offline --test acp_stdio
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio --offline --lib headers_
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio --offline --lib headers_reload_invalidates_committed_changes_only -- --ignored
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline --lib subagents::config::
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p acp --offline --lib auth::
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo clippy -p sampler -p tandrio -p shell -p acp --all-targets --offline
  cargo fmt --all -- --check
  git diff --check
  ```
  Expected: 全部退出 0；若基线本身有 clippy / fmt 差异，对比 `main` 确认本分支新增为 0。

- [ ] **Step 3: 本机复验 User-Agent（可选的手工验收）**

  配置指向可返回有效采样响应的本地 wiremock 端点，运行 `tandrio -p "ok"`，确认请求头含 `User-Agent: tandrio/0.1.0`。再给 Provider 加 `headers = { "User-Agent" = "my-harness/2.0" }`，确认请求头变为 `my-harness/2.0`。

- [ ] **Step 4: Commit**

  ```bash
  git add docs/configuration.md docs/superpowers/specs/2026-12-04-unified-headers-design.md docs/superpowers/plans/2026-12-04-unified-headers-and-user-agent.md
  git commit -m "docs: document unified headers and default user agent"
  ```

---

## Verification Record

执行时间：2026-12-05（worktree：`/Users/wjs/work/ossp/tandrio/.worktrees/feat-unified-headers`，分支：`feat/unified-headers`，`CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target`）

| 检查项 | 命令 | 结果 |
| --- | --- | --- |
| Workspace check | `cargo check --workspace --tests --offline` | 退出 0（0.33s） |
| `sampler` 全套测试 | `cargo test -p sampler --offline`（回环 HTTP 测试需放行沙箱） | 退出 0：lib 176 passed、`access` 20 passed、`chat_completions_sse` 53 passed、`messages_sse` 33 passed、`one_shot` 18 passed、`provider_error_logs` 1 passed、`provider_errors` 21 passed、`responses_sse` 41 passed（共 363 passed, 0 failed） |
| `cli_config` 集成测试 | `cargo test -p tandrio --offline --test cli_config` | 退出 0：71 passed, 0 failed |
| `subagent_config_recovery` 集成测试 | `cargo test -p tandrio --offline --test subagent_config_recovery`（回环 HTTP 测试需放行沙箱） | 退出 0：16 passed, 0 failed, 3 ignored（子进程探针） |
| `acp_credential_source` 集成测试 | `cargo test -p tandrio --offline --test acp_credential_source`（回环 HTTP 测试需放行沙箱） | 退出 0：27 passed, 0 failed |
| `acp_stdio` 集成测试 | `cargo test -p tandrio --offline --test acp_stdio`（回环 HTTP / 嵌套沙箱测试需放行沙箱） | 退出 0：11 passed, 0 failed, 3 ignored（需 Linux Docker 命名空间） |
| `tandrio` `headers_` 单元测试 | `cargo test -p tandrio --offline --lib headers_`（`headers_acp_overlay_stays_literal` 需放行沙箱） | 退出 0：9 passed, 0 failed, 1 ignored（`headers_reload_invalidates_committed_changes_only`）, 1785 filtered out |
| `tandrio` 隔离重载缓存测试 | `cargo test -p tandrio --offline --lib headers_reload_invalidates_committed_changes_only -- --ignored` | 退出 0：1 passed, 0 failed, 1794 filtered out |
| `shell` `subagents::config::` 测试 | `cargo test -p shell --offline --lib subagents::config::` | 退出 0：5 passed, 0 failed, 526 filtered out |
| `acp` `auth::` 测试 | `cargo test -p acp --offline --lib auth::` | 退出 0：1 passed, 0 failed, 227 filtered out |
| Clippy | `cargo clippy -p sampler -p tandrio -p shell -p acp --all-targets --offline` | 退出 0；`sampler` / `shell` / `acp` 零告警；`tandrio` 4 条告警（1 duplicate）均位于 `main` 基线已有代码（`ui/snapshots.rs:108`、`session_ui/session_ops.rs:1495,1571`、`session_ui_tests.rs:11327`），本分支新增告警为 0 |
| 格式检查 | `cargo fmt --all -- --check` | 退出 0 |
| Diff 空白检查 | `git diff --check` | 退出 0 |
| Task 5 Step 3（可选手工 UA 复验） | 未执行（可选；已由 `headers_one_shot_sends_default_user_agent`、`headers_one_shot_configured_user_agent_wins` 与 `headers_native_request_user_agent_precedence` 自动化覆盖） | 跳过 |
