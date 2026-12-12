# Tandrio 配置、资源发现与 ACP 装配 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 拆分 Tandrio 配置，统一 TOML 与 `AGENTS.md` 发现入口，迁出 `agent` 的运行时 I/O，并收敛 ACP 公共装配和 MCP 测试入口。

**Architecture:** `tandrio::config` 按职责组织，启动、重载、ACP 和子代理恢复在单次操作内共享配置文档。`tools` 提供发现算法和格式化，`shell` 持有本地与授权远程适配器并把数据交给 `agent`。两个 ACP 工厂继续各自确定有效策略和后端，通过 `acp` 的公共装配函数创建会话。

**Tech Stack:** Rust `1.88.0`、Cargo resolver `2`、`toml 0.8`、`toml_edit 0.22`、Serde、Tokio、现有 `FileBackend` 与 `DiscoverySource`。

**Spec:** [本文件的已确认设计](#已确认的设计)记录本次对话确认的范围。现有行为参考 [动态 AGENTS.md 设计](../specs/2026-08-23-dynamic-agents-md-design.md)和[统一请求头设计](../specs/2026-12-04-unified-headers-design.md)，按当前实现核对。

## Global Constraints

- 保持现有配置键、默认值、CLI 和环境变量优先级、公开 `tandrio` 配置入口、错误类别和诊断脱敏。项目指令文件若与代码约定冲突，遵循现有代码并在交付时指出冲突。
- 子代理 `ConfigRef.revision` 继续使用选定定义的未展开原始字节的 SHA-256 小写十六进制。保持 selector、原数组位置及片段边界，现有记录可直接恢复。`DocumentMut` 写回保留注释和含密钥文件在 Unix 上的 `0600` 权限。
- 启动 `AGENTS.md` 内联预算为 `32 * 1024` 字节，远程启动单文件裁剪为 `256 * 1024` 字节。运行时向上发现最多检查 `10` 层。保留压缩阶段独立的 `16 * 1024` 内联字节、`64` 条路径、`4_096` 字节 manifest 限制。
- 远程发现保持现有授权根、后端身份验证、路径词法规范化和取消语义。启动尽力读，严格重扫失败保留已发布快照和重试状态。
- 沿用 `tandrio → acp → shell → agent` 和 `shell → tools` 的依赖方向。复用当前依赖和 `target`，从仓库根串行执行 Cargo 命令。保留工作区中既有变更，每个任务只提交所列范围。

## Review Focus

- 配置文件在 ACP 启动读取后被替换时，启动入口只读一次，本次 AppConfig 和 ACP limits 都来自读取到的原文。见 Task 2。
- 一个恢复请求引用同一路径上的 Provider、MCP 和凭据时，本次所有校验共享一次读取。下一次恢复重新读取并检查版本。见 Task 3。
- 远程严格重扫跳过重定向条目，仍发布其余成功结果。暂时读失败则保留整个旧快照和重试状态。见 Task 4。
- 同一工作目录的真实 `AGENTS.md` 或 Git `HEAD` 在两次纯编译间改变时，相同显式输入仍得到完全相同的 prompt。见 Task 5。
- ACP 的 manifest 已写入且 projection 构造返回错误时，两个工厂按现有方式接管或回收句柄。调用方和工厂都指定 `max_turns` 时也保留各自的优先级。见 Task 7。

---

## 已确认的设计

1. 先做机械配置模块重排，再迁移读路径和持久化来源校验。保留应用、目录、ACP 所选 Provider 和 MCP 各自的校验强度。用户文件、`/model` 和恢复流程在各自的操作边界读取，ACP overlay 使用独立的派生文档。
2. 使用同一套 `AGENTS.md` 目录遍历、候选路径和启动格式化。保留本地工作树、远程多授权根、启动、热重扫、工具调用发现及压缩恢复各自的语义。远程启动和手动重扫仍扫描附加授权根，自动重扫仍按现有用户目录和 `cwd` 祖先范围触发。`agent` 只使用显式传入的数据编译 prompt、解析和校验角色，角色发现及环境探测由 `shell` 负责。
3. 保留 `ShellSessionFactory` 与 `TandrioSessionFactory`。共享已求值参数的装配和会话收尾，工厂各自负责 profile、凭据、后端选择、路由与权限判断。
4. `mcp::fixture_fault_bin` 和共用同一构建器的 `fixture_server_bin` 通过 `test-support` 提供给测试。`mcp_fixture_server` 继续由 `fixture-server` 启用，`mcp_fixture_fault` 继续支持默认构建。

## 文件边界与执行顺序

| 工作线 | 主要文件 | 依赖与验收 |
| --- | --- | --- |
| 配置 | `crates/tandrio/src/config/`、`subagent_resolve.rs`、`acp_auth.rs`、`session_ui/overlay_build.rs` | Task 1 → 2 → 3。每次提交保留原有入口可用。 |
| 资源发现和纯 `agent` | `crates/tools/src/agents_md.rs`、`crates/shell/src/{agents_md,prompt_environment,role_discovery}.rs`、`crates/agent/src/{builder,prompt,roles_md}.rs` | Task 4 → 5 → 6。可作为独立工作线验收。 |
| ACP 装配 | `crates/acp/src/factory.rs`、`crates/tandrio/src/acp_factory.rs` | Task 7 放在两条主线之后，避免同时调整 ACP 启动和会话接线。 |
| MCP fixture | `crates/mcp/{Cargo.toml,src/lib.rs}` 及 `shell`、`tandrio` 的 dev-dependencies | Task 8 独立，可先实施。 |

### Task 1 — 重排 `tandrio::config` 模块

**Files**

- Move: `crates/tandrio/src/config.rs` → `crates/tandrio/src/config/mod.rs`。
- Create under `crates/tandrio/src/config/`: `schema.rs`（AppConfig、FileConfig、诊断和 UI 配置枚举）、`env.rs`（EnvSnapshot、ProcessEndpointInputs）、`providers.rs`（目录文件类型与装配、headers 合并）、`models.rs`（模型元数据、解析和启动选择）、`acp.rs`（profile 与 limits）、`subagents.rs`（角色、等待边界、输出 schema）、`small_model.rs`、`policy.rs`（权限与 writable roots）、`mcp_servers.rs`、`write.rs`（原子写回）。已有 `prompt_cache.rs` 保留。

**Interfaces**

- Consumes: `crate::cli::Cli` 和现有 `prompt_cache` 接口。
- Produces: 原 `config::` 路径上的公开和 crate 内导出。`mod.rs` 持有 `load_config*` 的编排，`providers.rs` 持有 `CatalogFile`、`ProviderFile`、`CredentialPolicy`，`schema.rs` 持有 `FileConfig` 和 `ConfigError`。

- [ ] **基线。** 逐个运行 `cargo test --offline -p tandrio --lib config::` 和 `cargo test --offline -p tandrio --test cli_config`，记录测试总数和已存在的失败。机械迁移以现有测试通过为基线。
- [ ] **迁移。** 按文件边界移动定义和对应单测。用窄可见性暴露跨模块调用，公共导出继续走 `config/mod.rs`。模块拆分与格式修改集中在已移动的代码。
- [ ] **验证。** 重跑两条基线命令，再跑 `cargo test --offline -p tandrio --test acp_entrypoints`。预期配置与 ACP 入口基线行为一致。
- [ ] **提交。** 仅暂存 `crates/tandrio/src/config.rs` 和 `crates/tandrio/src/config/`，提交 `refactor(config): split configuration modules`。

### Task 2 — 统一 TOML 文档和启动、目录、ACP 的读取

**Files**

- Create: `crates/tandrio/src/config/document.rs`。
- Modify: `crates/tandrio/src/config/{mod,schema,providers,models,acp,subagents}.rs`、`crates/tandrio/src/{lib,subagent_resolve,acp_auth,acp_factory}.rs`、`crates/tandrio/src/session_ui/overlay_build.rs`。
- Test: `crates/tandrio/src/subagent_resolve.rs`、`crates/tandrio/src/session_ui/mod.rs`、`crates/tandrio/tests/{cli_config,acp_credential_source,acp_entrypoints}.rs`。

**Interfaces**

- Produces in `config/document.rs`:
  - `ConfigDocument::parse(text: Option<&str>) -> Result<ConfigDocument, ConfigError>`
  - `ConfigDocument::source(&self) -> &toml_edit::ImDocument<String>`、`ConfigDocument::values(&self) -> &toml::Table`、`ConfigDocument::catalog_projection(&self) -> Result<&CatalogProjection, ConfigError>`
- Produces in `config/mod.rs`: `load_app_document(cli: &Cli, env: &EnvSnapshot, doc: &ConfigDocument, config_dir: Option<&Path>, policy: CredentialPolicy) -> Result<AppConfig, ConfigError>`。
- Produces in `config/providers.rs`: `CatalogProjection { file: CatalogFile, warnings: Vec<String> }`、`catalog_source(values: &toml::Table) -> Result<CatalogProjection, ConfigError>`、`load_process_catalog_document(doc: &ConfigDocument, cli: &Cli, env: &EnvSnapshot, policy: CredentialPolicy, selected_provider: Option<&str>) -> Result<ProviderCatalog, ConfigError>`。
- Produces in `config/acp.rs`: `load_acp_document(doc: &ConfigDocument, state_dir: &Path, config_dir: Option<&Path>) -> Result<AcpConfig, ConfigError>`。
- Produces in `config/subagents.rs`: `parse_toml_output_schema(schema: toml::Value, source: Option<&toml_edit::Item>, raw: &str) -> Result<RoleOutputSchema, String>`。
- Produces in `subagent_resolve.rs`: `load_startup_config_with_acp(cli: &Cli, env: &EnvSnapshot, state_dir: &Path) -> Result<(AppConfig, AcpConfig), ConfigError>`，委托给同签名加 `read: impl FnMut(&Path) -> std::io::Result<String>` 的私有 `load_startup_config_with_acp_using`。生产传入实际读文件函数，测试注入计数读函数并走同一启动流程。

- [ ] **写 ACP 启动入口的回归。** 在 `subagent_resolve.rs` 加入 `acp_startup_reads_config_once`。用 `--acp` 和 `EnvSnapshot::default()` 调用 `load_startup_config_with_acp_using`，计数 reader 先读取临时 `config.toml`，读完即覆写同一路径，再返回第一次读到的字符串。第一次文件有 `auth_scheme = "none"`、`model = "first"` 和 `[acp.limits]` 下的 `frame_bytes = 201326592`。替换文件改用 `model = "second"` 和 `frame_bytes = 268435456`。

  ```rust
  assert_eq!(reads, 1);
  assert_eq!(app.model, "first");
  assert_eq!(acp.limits.frame_bytes, 201_326_592);
  ```

- [ ] **确认基线。** 运行 `cargo test --offline -p tandrio --lib acp_startup_reads_config_once`，预期共享启动入口尚缺失。运行 `cargo test --offline -p tandrio --test cli_config regression_role_toml_preserves_schema_numbers`，预期现有实现拒绝低于嵌套 `minimum = +1.000_000_000_000_000_1` 的 JSON `1`，接受 `1.0000000000000001`。
- [ ] **建立文档入口。** 解析 `ImDocument<String>` 一次，从它的克隆经 `toml_edit::de::from_document` 派生 TOML 值，保留原始文档的 span。缺省文件用空文档表达，来源路径单独传递。用 `OnceLock<Result<CatalogProjection, ConfigError>>` 在文档内延迟缓存 lenient 投影及其告警，`ConfigError` 可派生 `Clone` 以保持现有返回类型。`FileConfig`、`[acp]` 和所选 Provider 的严格检查各自从共享文档投影。MCP 片段查询独立于目录投影的成败。
- [ ] **保留 schema 的数字原文。** 在 `config/subagents.rs` 将 `doc.source().raw()` 传到 `parse_toml_output_schema` 及递归恢复函数。`toml_edit::Value::Float(value)` 分支通过 `value.span().and_then(|span| raw.get(span))` 取字面量，再交给 `agent::schema_decimal`。缺失或无效 span 沿用角色输出 schema 的错误路径。覆盖递归数组、内联表和数组表的既有处理。
- [ ] **迁移全部读取入口。** `load_config`、`load_config_with_dir`、`load_config_with_dir_with_policy` 和启动路径复用 `load_app_document`。`load_acp_config` 复用 `load_acp_document` 并保留 `BadAcp` 映射。公开 `load_model_catalog` 使用共享文档做现有严格 `FileConfig` 投影，保持缺文件回退、重复模型和错误文本。`load_provider_catalog`、`load_process_catalog` 和 `load_process_catalog_with_policy` 共用 `catalog_projection`，现有 `cache_source` 暂作兼容入口，供 Task 3 迁移来源和恢复。保留 `write.rs` 的 `DocumentMut` 编辑路径。
- [ ] **接入应用入口。** `run_acp` 从 `load_startup_config_with_acp` 获得两份配置，保留原有错误类别和校验顺序。`/model` 与 `AppCredentialSource` 通过文档构建目录，原始所选 Provider 的严格校验在目录筛选前完成。ACP overlay 保持 `Literal`，修改后的 TOML 作为派生文档解析一次。Task 3 将 `/model` 和启动的来源生成也接到同一文档及目录投影。
- [ ] **验证。** 运行 `cargo test --offline -p tandrio --lib acp_startup_reads_config_once`、`cargo test --offline -p tandrio --lib session_ui::tests::model_catalog_reload_sees_new_toml_without_restart` 和 `cargo test --offline -p tandrio --test cli_config --test acp_credential_source --test acp_entrypoints`。预期启动一次读取、目录重载、数字精度、模型目录回退和 ACP 严格校验通过。
- [ ] **提交。** 仅暂存本任务列出的文件，提交 `refactor(config): share the parsed TOML document`。

### Task 3 — 收口来源片段、指纹及子代理恢复

**Files**

- Create: `crates/tandrio/src/config/source.rs`。
- Modify: `crates/tandrio/src/config/{mod,document,providers,mcp_servers}.rs`、`crates/tandrio/src/{lib,subagent_resolve,acp_factory}.rs`、`crates/tandrio/src/session_ui/overlay_build.rs`。
- Test: `crates/tandrio/src/config/source.rs`、`crates/tandrio/tests/subagent_config_recovery.rs`。

**Interfaces**

- Consumes: `ConfigDocument::{source,values,catalog_projection}`、`shell::definition_fingerprint` 及 `parse_one_mcp_server`。
- Produces: `ConfigSources::new(doc: &ConfigDocument) -> ConfigSources<'_>`，以及 `provider_origins(&self, path: Option<&Path>, catalog: &ProviderCatalog, env: &EnvSnapshot, cli: &Cli) -> BTreeMap<String, ProviderOrigin>`、`mcp_origin(&self, path: &Path, name: &str) -> Option<ConfigRef>`、`verify(&self, reference: &ConfigRef) -> Result<(), ReloadConfigError>`。
- Produces: `ConfigSources::provider_request(&self, provider_id: &str, model_id: &str) -> Result<ProviderRequest, ReloadConfigError>` 和 `ConfigSources::mcp_value(&self, name: &str) -> Result<toml::Value, ReloadConfigError>`。`ProviderRequest` 包含 `base_url`、`api_key`、`models_url`（`Option<String>`），合并后的 `headers` 和 `query_params`（`Vec<(String, String)>`），`models_inherit_request_config`（`bool`），以及 `prompt_cache_overrides`（`protocol::PromptCacheOverrides`）。`subagent_resolve.rs` 保留策略收紧、实时凭据校验与 `ChildSessionConfig` 编排。
- Produces: `RecoveryConfigFiles::default()` 和 `RecoveryConfigFiles::document(&mut self, source: &ConfigSourceRef) -> Result<&ConfigDocument, ReloadConfigError>`。每次 `ChildConfigResolver::resolve` 创建一个新实例。

- [ ] **锁定旧格式。** 在重构前用 `source` 相关旧单测生成并记录固定基线。对仅包含 `auth_scheme = "none"` 的隐式 Provider，断言 `revision == "3b4c5bc37be39510eeebd91933347204ceb742388db3dbeb0ae77e29ac9823f7"`。分别用普通表、数组表、内联表固定 Provider 和 MCP 的原片段；包含一个被跳过的前置 Provider，断言仍选择原来索引处的条目。复用 `headers_regression_recovery_verifies_the_selected_provider_definition` 检查无关项变更允许恢复、所选定义变更产生 `ConfigChanged`。
- [ ] **写真实恢复入口的回归。** 在 `subagent_resolve.rs` 的单测中，从同一个临时 `config.toml` 生成带文件来源的 `PersistedChildConfig`。沿用 `subagent_config_recovery.rs` 的 `disk_snapshot` 构造方式，使用 Provider `a`、模型 `a-model`、`auth_scheme = "bearer"`、文件 `api_key = "recovery-test-key"` 和 `[mcp_servers.probe] command = "mcp-recovery-probe"`。断言 Provider、MCP 及 `CredentialRef::ConfigEntry` 全部指向同一路径。仅在测试给 `SourceChildConfigResolver` 注入每实例 reader，统计恢复期间的读文件次数。通过 `ChildConfigResolver::resolve` 调用同一个 resolver 两次，第一次断言恢复的 MCP 包含 `probe`、恢复得到原凭据且 `reads == 1`。改写所选 Provider 的模型定义后，第二次断言返回 `ConfigChanged`、`reads == 2`，错误和诊断中没有 fixture 密钥。运行 `cargo test --offline -p tandrio --lib recovery_reads_each_path_once`，预期旧路径重复读取或 reader 接口尚缺失。
- [ ] **迁移片段提取。** 把 `ProviderView`、MCP 片段提取、span 处理和 selector 对应的摘要计算从 `subagent_resolve.rs` 移到 `source.rs`。保留旧的片段拼接、顺序和渲染 fallback。目录解析保留原始数组位置，恢复从共享 TOML 值取得 MCP 项并复用 schema 解码。启动和 `/model` 生成来源时传入已有文档，来源和路由沿用同一套 Provider 请求字段及 headers 语义。
- [ ] **迁移路径入口。** 将 `load_startup_config`、`load_config_from_path`、`load_startup_config_with_acp` 及其共有读取和 `acp_startup_reads_config_once` 测试从 `subagent_resolve.rs` 迁到 `config/mod.rs`。`lib.rs` 保留公开导出，`run_acp` 从配置模块调用内部入口。
- [ ] **复用 `/model` 投影。** 在 `session_ui/overlay_build.rs` 的文件分支读取并解析一份 `ConfigDocument`，用 `load_process_catalog_document` 生成路由及目录告警，再将同一文档传给 `ConfigSources::provider_origins`。两个调用从 `doc.catalog_projection()` 借用同一个 `CatalogProjection`，来源以同一 `CatalogFile` 的原数组索引选片段。移除 `provider_origins_from_catalog` 的文本重解析及已无调用方的 `cache_source` 文本入口。启动来源生成同样借用构建 AppConfig 的文档。
- [ ] **迁移恢复读取。** 按 `ConfigSourceRef::File` 中的路径缓存本次成功读取的文档。依原顺序校验 Provider、MCP 和凭据引用，每次校验结束后释放对文档的借用。校验完成后从本次缓存再借用 Provider 文档以构建路由。环境凭据仍在当前恢复请求中取值，保持 `SourceMissing`、`ConfigChanged`、`EphemeralConfig` 和 `CredentialMissing` 映射。持久化记录继续只保存原有的引用和非敏感配置字段。
- [ ] **验证。** 依次运行 `cargo test --offline -p tandrio --lib acp_startup_reads_config_once`、`cargo test --offline -p tandrio --lib config::source::`、`cargo test --offline -p tandrio --lib recovery_reads_each_path_once`、`cargo test --offline -p tandrio --lib session_ui::tests::model_catalog_reload_sees_new_toml_without_restart` 和 `cargo test --offline -p tandrio --test subagent_config_recovery`。检查 `subagent_resolve.rs` 中直接配置读和 TOML 解析已经迁出。沿 Task 2 的读取入口逐项检查 `ConfigDocument` 的入口，确认 `/model` 的两类产物共享一个目录投影。
- [ ] **提交。** 仅暂存本任务列出的文件，提交 `refactor(config): centralize verified config sources`。

### Task 4 — 统一本地和远程 `AGENTS.md` 发现

**Files**

- Create: `crates/shell/src/agents_md.rs`。
- Modify: `crates/tools/src/{agents_md,lib}.rs`、`crates/shell/src/{lib,host,discovery_backend}.rs`、`crates/shell/src/session/{reload,compact}.rs`。
- Test: `crates/tools/tests/agents_md.rs`、`crates/shell/tests/{agents_md_discovery,backend_wiring,reload_resources}.rs`。

**Interfaces**

- Produces in `tools::agents_md`: `ancestor_dirs(start: &Path, root: &Path, max_dirs: usize) -> Vec<PathBuf>`（叶到根）、`startup_candidate_paths(user_dir: Option<&Path>, dirs: &[PathBuf]) -> Vec<PathBuf>`（用户目录优先）、`FormattedStartupAgentsMd::initial_paths(&self) -> Vec<PathBuf>`（内联路径后接溢出路径）。
- Produces in `shell::agents_md`: `StartupAgentsSnapshot { formatted: tools::FormattedStartupAgentsMd, git_root: Option<PathBuf>, dirs: Vec<PathBuf> }`、`scan_local_startup(cwd: &Path, user_dir: Option<&Path>, home: Option<&Path>, git_root: Option<PathBuf>, mode: ScanMode) -> Result<StartupAgentsSnapshot, String>`，其中 `ScanMode::{BestEffort, Strict}`。调用方发现 Git 根或明确传入 `None`，远程适配器返回同一快照类型。

- [ ] **锁定扫描与触发范围。** `startup_candidates_keep_local_and_remote_scope` 断言本地 `user/AGENTS.md → repo/AGENTS.md → repo/pkg/AGENTS.md`，无 Git 时为用户目录和 `cwd`。对运行时 tracker 验证超过 10 层时保留离目标最近的检查范围。在 `backend_wiring` 加 `agents_md_remote_additional_root_requires_manual_reload`，设置 `cwd = /repo/pkg`、Git 根 `/repo`、附加授权根 `/other`。断言 `/other/AGENTS.md` 的 `OTHER_OLD` 出现在启动 prompt，成功的工具写入 `OTHER_NEW` 后下一轮仍用 `OTHER_OLD`，手动 `/reload` 后才使用 `OTHER_NEW`。同一用例确认 `cwd` 链上的写入仍能触发自动重扫。
- [ ] **单独验证重定向。** 在 `backend_wiring` 加 `agents_md_strict_rescan_skips_redirected_identity`。让原已内联的候选路径在严格重扫时解析为工作区外的身份，另一个候选正常读到 `AUTHORIZED_UPDATED`。确认重扫成功、发布正常候选的新内容，重定向条目未被读取，旧条目和目标均不在新路径种子中。
- [ ] **单独验证暂时读失败。** 在 `backend_wiring` 加 `agents_md_strict_rescan_preserves_snapshot_on_transient_error`。由成功编辑 `cwd` 链上的文件触发自动重扫，令有序候选中的第一项返回新正文，后一项返回暂时性读错误。断言此次 prompt 与路径种子均等于上次成功的快照。撤销故障后在下一轮重试，确认发布完整的新快照，无需再次编辑。
- [ ] **复用发现算法。** 将 `tools::startup_dir_chain`、`AgentsMdTracker` 的本地和逻辑路径祖先遍历及远程根到 cwd 的遍历复用 `ancestor_dirs`。远程按授权根过滤并维持现有附加根顺序；本地保留隐式探测、显式 Git 根、显式无 Git 根三种启动情况。字节预算和转义继续调用现有 formatter。
- [ ] **接入启动和重扫。** 用 `StartupAgentsSnapshot` 接入 `host` 和 `reload`。扫描成功后从内联和溢出路径生成种子。授权远程继续通过 `FileBackend::resolve`、后端身份校验、`read_text` 和取消令牌读取。`DisallowedOrRedirected` 跳过单项，`TransientErr` 在严格模式中终止整次扫描。`path_in_startup_agents_scope` 继续按用户目录和 Git 根到 `cwd` 的链触发，无 Git 时匹配 `cwd`。附加授权根仍属于启动和手动扫描范围。保留本地严格重扫的阻塞线程边界和远程单文件裁剪。
- [ ] **接入压缩和运行时。** `compact` 的本地种子回退使用同一候选路径函数，恢复校验、gitignore、去重和独立压缩预算保留现有规则。运行时提醒继续只注入路径，已内联或因预算溢出的启动文件都加入排除集合。
- [ ] **验证。** 依次运行 `cargo test --offline -p tools --test agents_md`、`cargo test --offline -p shell --test agents_md_discovery`、`cargo test --offline -p shell --test backend_wiring agents_md`、`cargo test --offline -p shell --test reload_resources agents`、`cargo test --offline -p shell --lib compact_`、`cargo test --offline -p shell --lib resume_after_compaction_preserves_subdirectory_agents_md_and_suppresses_duplicate_discovery`。确认远程、无 Git、溢出和压缩恢复用例实际命中并通过。
- [ ] **提交。** 仅暂存本任务列出的文件，提交 `refactor(shell): share AGENTS.md discovery`。

### Task 5 — 把 prompt 的运行时探测迁到 `shell`

**Files**

- Create: `crates/shell/src/prompt_environment.rs`。
- Modify: `crates/agent/src/{lib,builder,prompt}.rs`、`crates/shell/src/{lib,host}.rs`、`crates/shell/src/session/{compact,reload,tool_calls}.rs`、`crates/shell/src/subagents/manager_tests.rs`。
- Test: `crates/agent/tests/{prompt,skills_prompt}.rs`、`crates/shell/tests/{agents_md_discovery,prompt_acceptance}.rs`。

**Interfaces**

- Consumes: Task 4 的 `StartupAgentsSnapshot` 和现有后端 `BackendShell`。
- Produces: `agent::PromptEnvironment<'a> { cwd: &'a Path, date: NaiveDate, shell: &'a BackendShell, os: &'a str, git_branch: Option<&'a str>, is_git_repo: bool }` 及 `agent::render_environment_context(environment: &PromptEnvironment<'_>) -> String`。
- Produces: `agent::render_system_prompt(profile: &PromptProfile, is_git_repo: bool, agents: &str) -> String`、`agent::render_system_prompt_with_capabilities_and_agents_and_git(profile: &PromptProfile, capabilities: Option<&AgentCapabilities>, agents: &str, is_git_repo: bool) -> String`。`PromptCompiler::{new,with_agents_text,compile}` 继续承接显式输入，缺省指令文本的行为等同空文本。
- Produces in `shell`: `resolve_prompt_environment(cwd: &Path, date: NaiveDate, shell: &BackendShell, is_git_repo: bool, remote: bool) -> String` 用于压缩旧会话的环境回退；与会话启动共用本模块的环境采集，用户目录解析 `tandrio_user_dir() -> Option<PathBuf>` 由 `shell` 持有。

- [ ] **先写缺省路径回归。** `compiler_only_uses_explicit_environment_and_instructions` 以固定日期 `2026-12-09`、分支 `provided-branch`、指令 `PROVIDED_RULE` 编译。向同一 cwd 写入 `ON_DISK_RULE`、改写 `HEAD` 后再次编译，断言两个 `PromptBundle` 相同、只有显式指令和分支出现在输出中。另以未传 `with_agents_text` 的 compiler 断言只呈现现有发现提示。原先测试目录发现的用例移到 `shell` 并验证正常入口仍自动发现。
- [ ] **迁移探测和渲染。** 把 cwd 规范化、Git worktree 的 `.git` 文件和 `HEAD` 处理、系统与 shell 探测、时钟、用户目录读取迁到 `shell`。远程由 host 提供词法路径、`os = "unknown"` 与无分支，保持后端 shell 能力来源。删除 `agent` 中有 I/O 的 convenience wrapper 和间接 fallback，更新工作区内的生产及测试调用方。
- [ ] **保持会话行为。** 启动给 root、恢复和 child 的 compiler 传入 Task 4 的启动内容与明确 Git 状态。重扫改用纯渲染接口，压缩旧记录通过 `shell` 采集环境。保留 disabled 与 enabled-but-empty 的不同 prompt 行为。
- [ ] **验证。** 运行 `cargo test --offline -p agent --test prompt --test skills_prompt`、`cargo test --offline -p shell --test prompt_acceptance` 和 `cargo test --offline -p shell --test agents_md_discovery`。快照中现有指令顺序、环境标签和 shell 能力保持一致。
- [ ] **提交。** 仅暂存本任务列出的文件，提交 `refactor(agent): compile prompts from explicit inputs`。

### Task 6 — 把角色发现迁到 `shell`，完成 `agent` I/O 清理

**Files**

- Create: `crates/shell/src/role_discovery.rs`。
- Modify: `crates/agent/{Cargo.toml,src/lib.rs,src/roles_md.rs}`、`crates/shell/src/{lib,host}.rs`、`crates/shell/src/session/reload.rs`。
- Test: `crates/agent/src/roles_md.rs`、`crates/shell/src/role_discovery.rs`、`crates/shell/tests/{reload_resources,backend_wiring}.rs`。

**Interfaces**

- Produces: `agent::ingest_role_bytes(path: &Path, bytes: &[u8], catalog: &mut RoleCatalog, outcome: &mut RoleDiscoveryOutcome)`，复用纯解析、诊断和注册。保留 `agent::parse_agent_role_markdown`。
- Produces in `shell::role_discovery`: `discover_custom_roles_local(roots: &DiscoveryRoots, catalog: &mut RoleCatalog) -> RoleDiscoveryOutcome`、`discover_custom_roles_with(source: &dyn DiscoverySource, roots: &DiscoveryRoots, catalog: &mut RoleCatalog) -> Result<RoleDiscoveryOutcome, SkillSourceError>`（async）、`discover_roles_with_precedence(toml_roles: &[AgentRole], roots: &DiscoveryRoots) -> Result<(RoleCatalog, RoleDiscoveryOutcome), String>`。

- [ ] **固定角色层级和错误状态。** 迁移 `roles_md_validation_caps_symlink_escape_multiline_desc_and_bash_disallowed`、`discover_custom_roles_local_rejects_reserved_root_bad_model_and_non_regular_files`、`oversized_local_role_override_reports_effective_fallback_layer` 及内存授权源测试。断言超出 `64 * 1024` 字节的项目覆盖文件留下低优先级角色，工作区外的符号链接内容不出现在角色目录，远程取消仍传播。
- [ ] **迁移扫描和聚合。** 在 `shell` 保留 built-ins → TOML → 用户 `~/.agents/agents` → `$TANDRIO_HOME/agents` → 项目 `.agents/agents` → 项目 `.tandrio/agents` 的覆盖顺序、每目录 `64` 个文件限制、排序和权限边界。读出的文件交给 `ingest_role_bytes`，保留角色读失败造成的重扫重试。`agent` 保留 Markdown 和 schema 的纯函数及单元测试。
- [ ] **核对 I/O。** 从 `agent` 移除失去调用方的 `dirs` 依赖和探测导出。检查 `crates/agent/src` 的非测试调用链，覆盖文件打开、目录扫描、canonicalize、Git/Home/env/时钟探测和通过依赖间接执行的 I/O。`include_str!` 编译期模板和测试 fixture 保留。
- [ ] **验证。** 运行 `cargo test --offline -p agent --lib`、`cargo test --offline -p shell --lib role_discovery::`、`cargo test --offline -p shell --test reload_resources role`、`cargo test --offline -p shell --test backend_wiring agents_md`，再运行 `cargo check --offline -p tandrio --all-targets --message-format short` 以验证生产及直接消费者。
- [ ] **提交。** 仅暂存本任务列出的文件及必要的 `Cargo.lock` 变更，提交 `refactor(shell): own role filesystem discovery`。

### Task 7 — 提取 ACP 工厂公共装配

**Files**

- Modify: `crates/acp/src/{factory,lib}.rs`、`crates/tandrio/src/acp_factory.rs`。
- Test: 两个 `factory` 模块内的单测、`crates/acp/tests/{sessions,session_transaction_faults}.rs`、`crates/tandrio/tests/acp_stdio.rs`。

**Interfaces**

- Consumes: 现有 `SessionStart`、`SessionBindings`、`SessionWiring`、`SessionHandle` 和 `RuntimeSession`。
- Produces: `SessionBindings::apply_to_wiring(&mut self, wiring: SessionWiring, storage: &SessionStorageLayout) -> SessionWiring`，共用 storage、delivery、MCP runtime bindings、两类 interaction 和 resident budget。
- Produces in `acp`: `persist_session_manifest(handle: &SessionHandle, workspace: &WorkspaceIdentity) -> AcpResult<()>`（async）和 `project_runtime_session(handle: SessionHandle, workspace: WorkspaceIdentity) -> Result<RuntimeSession, (SessionHandle, ProtocolError)>`，后者在 journal 打开失败时把句柄交回工厂处理。

- [ ] **先记录两种行为。** 在两个模块分别添加 `factory_max_turns_precedence`，用调用方 `Some(3)` 和工厂 `Some(7)`，在传入 `AgentHost` 的有效值上断言 `ShellSessionFactory` 选 `7`、`TandrioSessionFactory` 选 `3`。保留 `idle_v1_consumer_faults_on_corrupt_journal` 和 `idle_v2_consumer_faults_on_corrupt_journal` 作为真实 journal 故障测试。
- [ ] **抽公共装配。** 用 `apply_to_wiring` 传递两套工厂相同的字段，MCP runtime bindings 只移动一次。用公共的 manifest 写入和 projection 构造函数承接 `AgentHost` 产出的句柄。各调用方继续处理 profile 选择、文件/发现后端、scope、路由、策略和其现有错误补偿。
- [ ] **覆盖 projection 错误交接。** 当前 `ProjectionJournal::open` 只构造路径，磁盘损坏在后续读取时才返回错误。给收尾函数的私有实现传入可注入的 open/project 函数，在单元测试 `factory_projection_failure_returns_owned_handle` 注入 `ProtocolError::internal("journal open failed")`，断言返回原错误和原句柄。在 Tandrio 的 `factory_projection_failure_closes_actor_and_history` 注入相同结果，断言补偿后历史可重新取得写租约且没有留下活动会话。
- [ ] **验证。** 运行 `cargo test --offline -p acp --lib factory`、`cargo test --offline -p acp --test sessions --test session_transaction_faults`、`cargo test --offline -p tandrio --lib acp_factory`、`cargo test --offline -p tandrio --test acp_stdio`。确认两套 precedence 和 journal 故障回归通过，`prepare` 与已有 resume/fork 事务测试结果一致。
- [ ] **提交。** 仅暂存本任务列出的文件，提交 `refactor(acp): share session factory assembly`。

### Task 8 — 门控 MCP fixture 测试入口

**Files**

- Modify: `crates/mcp/{Cargo.toml,src/lib.rs}`、`crates/shell/Cargo.toml`、`crates/tandrio/Cargo.toml`。
- Test: `crates/mcp/tests/{runtime,stdio_client}.rs`、`crates/shell/tests/extensions_e2e.rs`、`crates/tandrio/tests/mcp_config.rs`。

**Interfaces**

- Produces: `mcp` 的 `test-support = []` 及该 feature 下的 `pub fn fixture_fault_bin() -> PathBuf`、`pub fn fixture_server_bin() -> PathBuf`。`mcp_fixture_server` 保有 `required-features = ["fixture-server"]`，`mcp_fixture_fault` 保有现有的默认构建行为。

- [ ] **先核对消费者。** 定位两个 fixture 函数的 workspace 调用。记录 `cargo metadata --offline --no-deps --format-version 1` 中本任务前的 `required-features`，并验证 `cargo test --offline -p mcp --test stdio_client` 能发现实际 fixture 测试。
- [ ] **实现门控。** 用 `#[cfg(any(test, feature = "test-support"))]` 统一门控 fixture helper、imports 和实现。`mcp` 自身以及 `shell`、`tandrio` 的 dev-dependencies 启用 `mcp/test-support`。保持 fixture 环境变量入口和自动构建命令 `--bins --features fixture-server --offline --locked`。
- [ ] **验证。** 运行 `cargo check --offline -p mcp --no-default-features --lib --bin mcp_fixture_fault --message-format short`，预期无测试 feature 时生产库及 fault bin 均能检查，并用 metadata 确认只有 server bin 要求 `fixture-server`。分别运行 `cargo test --offline -p mcp --test runtime --test stdio_client`、`cargo test --offline -p shell --test extensions_e2e`、`cargo test --offline -p tandrio --test mcp_config`，确认三个包的测试消费者均能使用 fixture。
- [ ] **提交。** 仅暂存本任务列出的文件及必要的 `Cargo.lock` 变更，提交 `refactor(mcp): gate fixture helpers behind test support`。

## 整体验证

- [ ] 在全部任务完成后，串行运行 `cargo fmt --all -- --check` 和 `cargo clippy --offline -p agent -p tools -p shell -p acp -p tandrio -p mcp --all-targets --message-format short -- -D warnings`。记录执行开始时的提交为 `<base>`，运行 `git diff --check <base>..HEAD` 检查整批提交，报告实际运行的用例和结果。
- [ ] 审查最终提交范围，确认新增的读取边界都走正常入口，旧子代理记录、远程授权、重扫失败回滚及两个 ACP 工厂分流均有覆盖。确认无额外的 crate 依赖、配置格式或协议变更。
