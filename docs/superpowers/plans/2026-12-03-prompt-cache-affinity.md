# Prompt 缓存亲和性 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让主会话、历史 fork 和符合条件的兄弟会话在兼容端点上复用提示前缀，并能从服务商返回的用量验证压缩前后的命中。

**Architecture:** `tandrio` 在实际端点确定后解析策略，`protocol` 将策略编码到具体请求。`chat` 持有会话血统及用量，`shell` 在实际采样前选择 key，`sampler` 管理端点拒收与重试。TUI、Headless 和 ACP 从同一次已提交的用量更新读取统计。

**Tech Stack:** Rust 1.88.0、Cargo workspace、serde、serde_json、sha2 0.10、url、Tokio、reqwest、tracing、wiremock，以及现有 scripted sampler 和会话事务测试。

**Spec:** [Prompt 缓存亲和性设计文档](../specs/2026-12-03-prompt-cache-affinity-design.md)。源码定位以 `a937743a` 为基线，参考实现核对至 oh-my-pi `1263bcd`。

## Global Constraints

- 顶层 `prompt_cache = false` 优先于所有局部配置。保持现有 TOML、`.jsonl.meta.json`、ACP v1/v2 和默认 Headless 输出兼容。
- 自动 key 的原文为 `{lineage}:m:{model_id}`。去除首尾空白后，至多 64 字节的 `0x21..=0x7e` 原样发送，其余非空值取 SHA-256 前 16 字节，编码为 `pc_<32-hex>`。显式 key 直接归一化。
- 缓存元数据只作用于传输。保持角色、正文、工具声明和顺序、图片、工具调用配对及 `authoritative_context_total()` 的口径。兼容路径上的预算仍由 `ContentBudget`、`RequestBuilder` 和编码 reservation 管理。
- `prompt_cache_mode` 支持 `implicit`、`explicit`，TTL 支持 `30m`、`12h`，其中 `12h` 仅适用于支持断点的 Responses。Messages 侧路沿用 OneShot 单次发送。
- 串行运行下列 Cargo 命令，依照仓库 rust-dev 约定使用 `--offline` 和已有构建缓存。每条过滤命令须列出本任务命名的测试且执行数大于零。新增公开结构字段时，在所属任务内更新 workspace 中所有实际构造器、模式匹配和测试夹具，以 `cargo check --workspace --tests --offline` 验收可编译性。
- 本计划按任务顺序集成。每个提交只暂存已核对的本任务改动。设计和计划在基线中均为未跟踪文件，实施时将两份文档一并纳入交付。

## Review Focus

| 场景 | 预期行为与负责的任务 |
| --- | --- |
| 具名 provider 定义完全相同，只有根配置关闭了缓存 | 重启后旧子代理的首个 HTTP 请求服从新总开关。任务 3、5 |
| 同角色兄弟先共享，再切换到普通模型，并在该模型上 fork | 普通模型上两兄弟各用自己的 key。同进程 LRU 驱逐保留待用候选，历史 fork 继承已生效的两条血统。任务 4、5 |
| Responses 连续两个工具输出，末项带图片，另有顶层系统指令 | 只有指定的输出块带标记，`call_id`、图片及指令位置保持一致。任务 2 |
| Messages 降级后收到 200，但流失败、取消或在换端点后才成功结束 | 只有成功完成的请求可收紧它所绑定的端点状态。任务 6 |
| rewind 事务失败或完成后重启，同时路由刷新重发 usage | 已发生的消费只记一次，血统与计数取自同一已提交版本。任务 7、8 |
| 压缩缩短历史成功，但侧车写入失败，随后正常关闭并重开 | 仅使上下文基线失效；保留 schema 有效侧车中已保存的统计与两条血统。任务 4、7 |
| Messages 显式配置 OpenAI 专用选项，或覆盖端点后变成 Messages | 忽略选项但保留路由，在最终端点确定后产生可见 warning；目录与 ACP 路径均验收。任务 1、3 |

---

## 文件与执行顺序

下列路径相对仓库根目录。文件表列出生产改动，任务内另列测试入口。新文件仅三个，其他逻辑接入已有所有者。

| 任务 | 新建或修改的主要文件 | 交付边界 |
| --- | --- | --- |
| 1 | 新建 `crates/protocol/src/prompt_cache.rs`，修改 `crates/protocol/{Cargo.toml,src/lib.rs,src/conversation.rs}` | 公共策略类型、mode/TTL 校验和确定性 key |
| 2 | `crates/protocol/src/{types.rs,request_payload.rs,conversation.rs,conversation/responses.rs,conversation/chat_completions.rs,conversation/messages.rs}` | 三种请求格式、裸请求兼容和预算 |
| 3 | 新建 `crates/tandrio/src/config/prompt_cache.rs`，修改 `crates/protocol/src/prompt_cache.rs`、`crates/tandrio/src/{config.rs,lib.rs,acp_auth.rs,subagent_resolve.rs,session_ui/runtime.rs}`、`crates/sampler/src/{config.rs,handle.rs,actor.rs,access.rs}`、`crates/shell/src/{session/commands.rs,subagents/config.rs}` | 配置、路由快照、ACP 许可与冷恢复 |
| 4 | `crates/chat/src/{usage.rs,commands.rs,handle.rs,actor.rs,session_transactions.rs,lib.rs}` | 会话血统、候选提升、历史复制与回退事务 |
| 5 | 新建 `crates/shell/src/session/prompt_cache.rs`，修改 `crates/shell/src/{host.rs,session/mod.rs,session/turn.rs,session/compact.rs,session/commands.rs,session/actor.rs,subagents/manager.rs,subagents/factory.rs,subagents/tree.rs,aux_model/mod.rs}`、`crates/protocol/src/request_payload.rs`、`crates/sampler/src/{actor.rs,handle.rs,client.rs}`、`crates/tandrio/Cargo.toml`（测试依赖） | 真正的主请求、压缩、子代理和侧路装配 |
| 6 | `crates/sampler/src/actor.rs`、`crates/sampler/src/handle.rs` 中的 guarded 请求与许可交接 | Messages 的有界兼容性重试及 generation 隔离 |
| 7 | `crates/protocol/src/conversation.rs`、`crates/sampler/src/stream/{mod.rs,messages.rs,responses.rs,chat_completions.rs}`、`crates/chat/src/{usage.rs,handle.rs,actor.rs,session_transactions.rs}`、`crates/shell/src/session/rewind_cmd.rs` | 服务端缓存读写用量、同会话账本与压缩后侧车恢复 |
| 8 | `crates/shell/src/session/{mod.rs,events.rs,actor.rs,turn.rs,compact.rs}`、`crates/tandrio/src/{headless.rs,lib.rs,acp_factory.rs,session_ui/runtime.rs,session_ui/event_loop.rs,session_ui/mod.rs,session_ui/overlay_build.rs}`、`crates/acp/src/{observability.rs,events/v1.rs,events/v2.rs}` | 完整事件、回合日志、状态面板、ACP 内部快照 |
| 9 | 运行同一份实现及仓库已有测试，以本计划记录真实 provider 验收结果 | 自动化回归和真实命中证据 |

### Task 1: 固定 key 和 OpenAI 配置的公共契约

**Files:** 文件表 1。测试放在新模块的 `#[cfg(test)]` 中。

**Interfaces:** 导出 `normalize_prompt_cache_key(raw: &str) -> Option<String>`、`resolve_openai_options(backend: ApiBackend, supported: bool, mode: Option<PromptCacheMode>, ttl: Option<PromptCacheTtl>, breakpoint: Option<PromptCacheBreakpoint>) -> Result<Option<OpenAiPromptCacheOptions>, ProviderStateError>`。后者返回已验证的 `{mode, ttl, breakpoint}`。导出 `PromptCachePolicy { enabled, supports_prompt_cache_key, shared_prompt_cache, pinned_key: Option<String>, session_header: Option<String>, openai_breakpoints: Option<OpenAiPromptCacheOptions> }`（前三项是 bool），及设计 §7.1 的 `PromptCacheWireOptions`。mode、TTL、breakpoint 枚举均以设计中的 TOML 字符串序列化。

- [x] 写 `pc_policy_normalize` 与 `pc_policy_options_matrix`。断言 `normalize_prompt_cache_key(" a ").as_deref() == Some("a")`、空白为 `None`、64 个 ASCII 保留、65 个 ASCII / 内部空格 / 中文 / 控制字符均得到固定的 35 字节值。锁定截断方向：`assert_eq!(normalize_prompt_cache_key(&"a".repeat(65)).as_deref(), Some("pc_635361c48bb9eab14198e76ea8ab7f1a"))`。把设计 §5.4 每行作为输入，包括仅配 breakpoint、无能力的 explicit、仅配 TTL 的两个后端、Chat 的 12h 和缺省 TTL。
- [x] 运行 `cargo test --offline -p protocol --lib pc_policy_`，确认缺失的函数或不符的判定导致失败。
- [x] 在 protocol 使用 `sha2.workspace = true`。增加 `ProviderStateError::InvalidPromptCacheOptions` 并接入现有错误格式化。按 §5.4 的优先顺序求值：Messages 忽略 OpenAI 专用选项并返回 None，能力关闭时仅 explicit 报错，支持断点的 Chat 拒收 12h，mode 和 TTL 均空返回 None，其余补齐 implicit 或 30m。即使发送总开关关闭也能独立调用该校验。Messages 上显式配置被忽略的告警由任务 3 在最终端点确定后收集；协议层不生成目录诊断。
- [x] 复跑两个测试并检查协议库全部原测试通过：`cargo test --offline -p protocol`。
- [x] 提交 `feat(protocol): define prompt cache policy and key normalization`。

### Task 2: 按真实请求形状编码缓存信号

**Files:** 文件表 2。测试用 `crates/protocol/tests/{responses.rs,chat_completions.rs,messages.rs}` 及 `request_payload.rs` 现有预算测试。

**Interfaces:** `ConversationRequest` 增加 `prompt_cache_session_id: Option<String>`、`prompt_cache_options: Option<PromptCacheWireOptions>`。在 `RequestBuilder` 增加 `set_prompt_cache(&mut self, key: Option<&str>, session_id: Option<&str>, options: PromptCacheWireOptions) -> Result<(), BudgetExceeded>`。协议编码函数的公共签名继续可用。

- [x] 写 `pc_wire_responses_boundaries`、`pc_wire_chat_boundaries`、`pc_wire_messages_gate`、`pc_wire_budget`。Responses 用生产 `encode_responses`，分别以纯文本与图片结束一组工具结果，断言 `assert_eq!(body["instructions"], baseline["instructions"])`、最后一项的 `output` 末块有 marker、前一项和所有 `call_id` 与基线相同。Chat 核对指令段、user/developer、连续 tool 末尾。新增 `pc_wire_stable_prefix_across_fork`，为两个编码器分别录制首轮长公共前缀、追加至少五组工具往返的历史、从同一前缀改写后缀的 fork。以实际编码的块作为断言，比较公共前缀及其早期 marker，确认 fork 只在自己现有的后缀上打点。比较开启/关闭的文本、图片、工具及顺序。裸请求三种旧默认、implicit、explicit+none、总开关关闭分别断言字段是否存在。预算失败时断言 builder 仍持有旧值且余额未泄漏。
- [x] 运行 `cargo test --offline -p protocol pc_wire_`，确认新增断言失败。
- [x] 采用任务 1 的已解析选项。Responses 在 `message.content` 和最后一个 `function_call_output.output` 上定位可缓存块，工具输出字符串只在实际标记时包装。Chat 根据实际角色和 `content` 编码。按设计 §7.2 在每个合格位置标记一次，重放时从当前历史确定性重建，包括早期的共同边界。OpenAI 单次最多写入四次缓存，显式模式可在最早两个和最近五十个标记查找。断言六个合格边界的用例在追加及 fork 后仍保有首个公共标记。Messages 通过 `apply_messages_cache_control` 调用已有四锚点逻辑。每个编码器在添加标记后再执行既有编码预算核算；公开入口收到非法手工组装的配置也按 §5.4 返回错误。保留 `with_prompt_cache_key` 与裸请求行为，澄清 `forwards_prompt_cache_key` 表示裸请求的默认规则。
- [x] 在 `request_bytes` 纳入新增堆分配。setter 先预留、再复制、最后释放被替换的容量。新传输选项默认跳过 serde；已有 key 的 DTO 兼容与实际提供商 body 分别测试。此任务保留现有文件名 key 生产者，待任务 5 接通上层时同一提交移除。运行 `cargo test --offline -p protocol`。
- [x] 提交 `feat(protocol): encode provider-specific prompt cache controls`。

### Task 3: 在最终端点解析策略，并让旧快照服从当前总开关

**Files:** 文件表 3。测试优先扩展 `crates/tandrio/tests/{cli_config.rs,acp_credential_source.rs,subagent_config_recovery.rs}`；单元判定放在新配置模块。

**Interfaces:** 定义可 serde 的 `PromptCacheOverrides`，其可选布尔字段为 `prompt_cache`、`supports_prompt_cache_key`、`shared_prompt_cache`、`supports_prompt_cache_breakpoints`，字符串为 `prompt_cache_key`、`prompt_cache_session_header`，其余三个字段 `prompt_cache_mode`、`prompt_cache_ttl`、`prompt_cache_breakpoint` 分别使用任务 1 的对应枚举。由 protocol 提供该数据类型以便 shell 持久化，TOML 合并与 URL 推断留在 tandrio。配置模块提供 `resolve_prompt_cache(global: bool, local: &PromptCacheOverrides, api: ApiBackend, base_url: &str, model: &str, warnings: &mut Vec<String>) -> Result<PromptCachePolicy, ConfigError>`，诊断通过调用方的集合返回，不改变合法路由的成功结果。每个 `EndpointUpdate` 与 `SamplerConfig` 携带 `prompt_cache: PromptCachePolicy`。保留每条路由的局部覆写来源，`PersistedRouteSettings.prompt_cache_overrides: Option<PromptCacheOverrides>` 区分旧快照与新快照中的空配置。增加 `SamplingPermit::prompt_cache_policy(&self) -> &PromptCachePolicy`。

- [x] 写 `pc_route_defaults`、`pc_route_final_endpoint`、`pc_route_acp_overlay`、`pc_route_cold_reload`。遍历 §5.3 全表、大小写、尾点、端口、伪造 Azure 后缀、GPT-5.5/5.6/6 与自定义部署；验证 model > provider、空 header 禁用、空白 pinned 值、显式 false、非法 header 的目录 warning。未知 host 的 Responses 默认发 key、Chat 默认省略，OpenRouter 的两种后端按 Tandrio 自身的策略默认省略，显式开启后发送。分别用 `--base-url` 和 `TANDRIO_BASE_URL` 使 xAI Chat ⇄ 普通网关，断言 `(supports_prompt_cache_key, session_header)` 在 `(true, Some("x-grok-conv-id"))` 和 `(false, None)` 间变化。仅顶层总开关加具名 provider 时目录不多出 default。覆盖旧端点非法、新端点合法的逆向例，以及两种最终 Chat+12h 错误路径。
- [x] 写 `pc_route_messages_ignored_options`。将 `prompt_cache_mode`、`prompt_cache_ttl`、`prompt_cache_breakpoint` 分别单独配置及组合配置，覆盖 provider 继承、model 覆写、总开关关闭、直接选择 Messages，以及经 CLI 的 `--api` 或 ACP 覆盖从 Responses 切到 Messages。断言路由仍可用、OpenAI 选项为空、诊断列出被忽略的字段并标识对应路由；目录结果包含 `catalog.warnings`，ACP 返回配置保留同一诊断且发出脱敏 warning，不返回 `InvalidConfiguration`。未配置这些字段、最终端点不是 Messages 时不产生该告警；目录重载重复执行不累积重复项。
- [x] 运行 `cargo test --offline -p tandrio pc_route_`。确认失败涉及最终端点、总开关或旧快照。
- [x] 模型和 provider 局部字段以显式值优先合并，顶层总开关单独解析，避开 `CONNECTION_KEYS`。复用 `url::Url`、`sampler::validate_header` 和任务 1 判定。启动、目录重载均在进程覆盖完成后做依赖端点的校验。检查 `AppCredentialSource::reload_with_overlay` 中构造 config 后再次写入的实际 API/URL，返回配置前用同一解析函数重算。最终后端为 Messages 且合并后的 mode、TTL 或 breakpoint 任一显式配置时，将被忽略字段的诊断加入本次加载的 warning 集合；调用方补齐 provider/model 标识并纳入 `catalog.warnings`，ACP 覆盖也须在返回配置前保留并发出这些脱敏诊断。诊断不包含配置值或凭据，不剔除合法路由；根据最终端点生成，避免覆盖前误报与同次解析重复记录。保留宽松目录 warning、选中项失效时的现有错误路径和 ACP 对真正无效配置的 `InvalidConfiguration`。将同一策略结果传给启动 sampler、模型选择器、small_model、许可和 `route_snapshots_eq`。
- [x] 恢复时通过现有来源校验再取局部配置，按实际端点推断，用**当前根配置**计算 `global && local`，在 `route_from_parts` 的结果覆盖目录条目前完成。让 resolver 在创建和目录同步时都能取得这个根值，即使活动子路由不在候选列表中。默认 provider 的局部字段纳入对应来源定义，单改顶层总开关应可即时收紧。旧快照缺字段时回到已验证的 provider/model 来源。以具名 provider 指纹未变的重启夹具验证新旧快照的 sampler 策略。任务 5 从 HTTP 层再验首个请求。
- [x] 复跑 `cargo test --offline -p tandrio pc_route_` 和 workspace 编译检查，确认预期成功和失败路由均正确，然后提交 `feat(config): resolve cache policy against the effective endpoint`。

### Task 4: 将已生效血统纳入现有会话事务

**Files:** 文件表 4。测试接入 `crates/chat/src/{handle.rs,actor.rs,session_transactions.rs,rewind.rs}` 现有临时会话与故障注入夹具。

**Interfaces:** 在 chat 定义 `CacheLineage { inherited_prompt_cache_key: Option<String>, task_prompt_cache_key: Option<String> }`。磁盘上保持设计 §6.5 的两个顶层字段。提供 `CacheLineage::for_history_fork(&self, source_id: Option<&str>) -> CacheLineage`。新增 `ChatStateHandle::cache_lineage(&self) -> ChatResult<CacheLineage>`、`init_cache_lineage(&self, inherited: CacheLineage, candidate: Option<PendingTaskCacheKey>) -> ChatResult<()>`、`resolve_cache_lineage(&self, shared: bool, promote: bool) -> ChatResult<Option<String>>`（均为 async）。`PendingTaskCacheKey::new(raw: String) -> Self` 创建一个可克隆的进程内句柄，内部共享 `Arc<Mutex<Option<String>>>`。仅 chat actor 在成功提升后清空。另提供 `ChatStateHandle::attach_pending_task_cache_key(&self, candidate: PendingTaskCacheKey) -> ChatResult<()>`，供同一子会话热恢复时接回句柄，保留从侧车载入的两条血统。公开 fork 快照只返回已保存血统。

- [x] 写 `pc_lineage_old_meta`、`pc_lineage_promote_retry`、`pc_lineage_history_fork`。为只含旧字段的侧车、无侧车、已保存两条血统建夹具。断言 `resolve_cache_lineage(false, false)` 选择普通血统，`resolve_cache_lineage(true, false)` 可读已保存共享值，只有 `(true, true)` 能提升候选。让一次侧车写入失败，验证重试仍能消费同一候选。fork 暂存结果中检查两个顶层字段和清空的 notice receipts。
- [x] 写 `pc_lineage_compaction_meta_failure`。先保存普通血统并提升共享候选，随后让压缩成功缩短历史、仅其侧车写入失败；不再触发其他成功持久化，正常关闭再重开。断言即使侧车的 `jsonl_item_count` 或 usage anchor 超前，两条已保存血统仍与压缩前相同，候选仍为空，过期的上下文权威基线不被恢复。复用现有故障注入而非要求崩溃；侧车缺失、不可读和未知 schema 的回退另作对照。
- [x] 运行 `cargo test --offline -p chat --lib pc_lineage_`，确认现有实现无法通过。
- [x] 按现有 `ChatCommand`/oneshot 路径实现上述接口。普通血统回退至实际会话 id，缺少真实 id 的内存会话返回 None；测试可显式提供会话 id。全新子会话安装初始值，恢复从可读且 schema 有效的侧车加载已保存血统；将血统恢复与上下文基线的历史计数校验分离。`load_validated_ledger` 遇到仅 `jsonl_item_count` 或 usage anchor 超前时，可使上下文基线失效，但不得连带丢弃两条血统；缺失、不可读或未知 schema 仍沿用既有安全回退。任务 7 在同一恢复分支保留缓存统计。仅有候选时不写盘。actor 读取槽值后释放锁，再写包含原用量和通知状态的新元数据，成功后安装共享值并清空该槽；重复请求复用已安装值。普通持久化、启动修复、compact、prepare/commit/abort rewind 统一从 actor 的已提交血统构造侧车。
- [x] 在 `prepare_history_copy` 的既有 staged 写入中使用 `for_history_fork`。普通字段继承源普通血统或文件 stem，共享字段同名复制。源侧车缺失时建立与复制历史一致的元数据与用量基线；沿用现有未知 schema、失败恢复、历史前缀及子树复制约定。测试按“提升 → 普通写入 → 压缩或回退 → 重开”确认持久字段仍相同，进程重启后未消费候选为空。
- [x] 复跑 `cargo test --offline -p chat --lib pc_lineage_` 及 `cargo test --offline -p chat --lib v4_fork`。提交 `feat(chat): persist cache lineage across session transactions`。

### Task 5: 给主采样、压缩、子代理和 OneShot 装配实际身份

**Files:** 文件表 5。测试放在 `crates/shell/src/{session/turn.rs,session/compact.rs,subagents/factory.rs}`、`crates/shell/tests/aux_model.rs` 和任务 3 的恢复夹具。shell 端 HTTP 断言使用已有的 wiremock；在 `crates/tandrio/Cargo.toml` 的 dev-dependencies 中复用 `wiremock.workspace = true` 给冷恢复测试录包。端点默认值测试传入真实 host 字符串，独立的本机录包测试显式配置相同能力与头名。

**Interfaces:** 使用任务 2 的 setter、任务 3 的当前策略和任务 4 的 chat 接口。shell 新模块定义 `enum CacheRequestKind { Main, Compaction }` 和 `async fn stamp_prompt_cache(ctx: &TurnCtx, req: &mut RequestBuilder, policy: &PromptCachePolicy, kind: CacheRequestKind) -> chat::ChatResult<()>`。通过 `ForkSnapshot` 与 `SpawnRequest` 传递 `CacheLineage` 及计算候选所需的父有效血统；均排除内存候选。OneShot 从实际路由生成显式 wire options。
native 主请求与压缩共用 `SamplerHandle::bind_native_turn(&self) -> Result<NativeTurnBinding, SamplingAccessError>`（async）。actor 处理绑定命令时固定该次执行配置。`NativeTurnBinding` 对 shell 只暴露 generation、replay scope 和策略，其内部持有 sampler 使用的不可变执行快照。`submit_bound_turn` 消费此绑定，沿用 `submit_for_turn` 的 request id、payload 和 token estimate；guarded 继续传 `SamplingPermit`。

- [x] 写 `pc_request_switch_and_fork`、`pc_request_compaction`、`pc_request_cold_first_http`、`pc_request_aux_gate`。从两个同父同角色的子会话录制 `[A1,B1,A1′]` 和 `[A2,B2,A2′]`，断言 `A1 == A2 && B1 != B2 && A1 == A1′ && A2 == A2′`，模型 B 上两个子会话的请求体都带非空的 `prompt_cache_key`。另验不同角色、pinned、嵌套历史 fork、未消费时先压缩、重开后切回、同路由父子 body key 相同而 xAI 头不同。恢复已关闭的具名 provider 的旧/新快照，按设计 §9 捕获 xAI/OpenAI/Messages 首包。
- [x] 写 `pc_request_warm_eviction`。两个同角色兄弟先用普通模型，将其中一个经 LRU 驱逐再恢复，切到共享模型验证二者首个共享 key 相同。另验失败恢复后重试、已提升后再驱逐、未提升时进程重启和下级 fork。写 `pc_request_native_endpoint_race`，以测试屏障在绑定 A 后、提交前将共享 sampler 更新至关闭缓存的 B。分别对主请求和压缩断言 A 仅收到 A 的请求、B 的首包无缓存字段和自动头。交换绑定与更新顺序，核对新模型及候选状态。
- [x] 运行 `cargo test --offline -p shell pc_request_` 及恢复夹具所在 crate 的同名过滤，记录缺失字段、旧文件名 key 或错误的 family key。
- [x] 在 `turn.rs` 的压缩决策之后绑定实际采样端点。native 按 actor 的命令顺序固定 generation，使用该绑定装配并提交到同一配置，普通重试沿用它。若端点更新在先，先核对新 replay scope；旧上下文不兼容时在提升候选前返回路由变更。guarded 使用本回合 permit。用绑定范围设置 `req.model`，先检查 enabled/body 能力，再选 pinned 或解析血统。删除 `copy_model_context` 的文件名 key 预填，保留图片所需的文件路径。
- [x] 在 `do_attempt` 先应用认证、JSON 和显式头，构建最终 `reqwest::Request`，在 `headers_mut().entry(name)` 的空条目上插入归一化 session id，再通过同一 client 执行。测试 `pc_request_header_collision` 录制实际 HTTP 头，分别与 Bearer 的 `Authorization`、`x-api-key`、`Content-Type`、大小写不同的自定义头冲突，断言各自只出现一次且保留原值。另验允许时注入和关闭时省略。
- [x] 在 `compact_full_replace` 的每阶段实际提交前使用当次 native 绑定或 guarded permit，并以 `Compaction` 只读血统。重试复用同一冻结请求。子代理用 `answer_fork_snapshot → manager → factory → load_child_chat` 的既有路径，在子会话首个任务可执行前安装血统。历史 fork 调用任务 4 的映射。全新角色子会话按父路由 pinned 值、父模型可用的已保存共享血统、父普通血统依次选择；选到非空值时，拼接 `:` 和实际角色名作为候选。初始化失败沿用 staged spawn 清理，冷恢复不重新安装候选。避免跨 chat await 持有树锁、路由锁或阻塞预算借用。
- [x] 子代理管理器在按 session id 保留的树节点和该会话 chat actor 间共享任务 4 的候选句柄。`unload_runtime` 只卸载 runtime；`ReloadRequest` 仅在同节点、同进程恢复时传回句柄，factory 在开放采样前调用 `attach_pending_task_cache_key`。沿用每节点 reload 锁和 runtime generation 检查，确认上一代已停止才交接。失败重试保留节点和槽；永久移除节点时释放它。fork、会话快照和磁盘记录均只携带已保存血统。
- [x] 在 `AuxModelRouter::complete_on_route` 显式设置 wire options，基础 Messages 断点跟随该路由的 enabled，清空 body key/session id/OpenAI 选项。guarded 的 `SamplerAuxClient::complete` 获取 permit 后再核对实际后端和开关。对 title 与 approval 分别用 small_model 和回退主路由录制请求，校验开关、无会话头、400 只发一次、候选和账本无变化。
- [x] 运行 `cargo test --offline -p shell pc_request_`、`cargo test --offline -p tandrio pc_request_`、`cargo test --offline -p sampler pc_request_` 和 `cargo test --offline -p sampler --test one_shot`，确认所有命名场景实际运行。提交 `feat(shell): attach cache identity to real session requests`。

### Task 6: 让 Messages 只重试真正改变过的请求

**Files:** 文件表 6，测试放入 `crates/sampler/tests/{messages_sse.rs,access.rs}` 和 actor 单元测试。

**Interfaces:** sampler 内定义有序枚举 `MessagesCacheFormat { Full, Basic, Disabled }`。在编码后的合法锚点上识别本次格式，`fn next_cache_format(sent: MessagesCacheFormat, status: u16, error_body: &str) -> Option<MessagesCacheFormat>` 返回下一档。普通错误仍走既有分类、脱敏及终止事件。为一个实际端点 generation 持有共享的 `Arc<AtomicU8>`，共享值只记录成功完成的格式。每个 `run_request` 另存当前请求使用的格式和是否因匹配的 400 降过级，两者跨瞬态重试保留。

- [x] 写 `pc_fallback_basic_then_off`、`pc_fallback_options_then_basic`、`pc_fallback_race_and_cancel`。wiremock 记录 body 向量。现有基础断点返回匹配 400 后成功，应为 `[Basic, Disabled]`，同代下一请求直接 Disabled。带扩展选项的编码体用测试夹具驱动相同的生产降级逻辑，分别期待 `[Full, Basic]` 和 `[Full, Basic, Disabled]`。再覆盖三次都失败、无关 400、无断点 400、瞬态错误、取消、旧端点晚结束 SSE、同代并发收紧。工具 schema 内含名为 `cache_control` 的属性必须逐字保留。
- [x] 写 `pc_fallback_stream_terminal` 和 `pc_fallback_transient_keeps_format`。`Basic → 400 → Disabled → 200` 后分别返回 SSE 错误、未正常结束的断流和取消；最终失败或取消时，下一请求首包应为 Basic。`400 → 503 → 200` 并正常结束时，三次 body 应为 `[Basic, Disabled, Disabled]`，只有成功后的下一请求才从 Disabled 开始。
- [x] 运行 `cargo test --offline -p sampler pc_fallback_`，确认请求次数、字段或下一轮初始格式不符。
- [x] 在 `run_request/do_attempt` 的普通瞬态重试预算内侧做有界兼容重试。只检查 HTTP 400 和实际附带的断点，错误体须同时命中 `cache_control` 与设计 §7.4 的任一拒收关键词，匹配忽略大小写。每次兼容重试前记录已脱敏的 warning，不占用 `MAX_RETRIES`。只改工具声明、system 块和消息块上由 encoder 写入的断点，按真实 body 选择下一档。重建/降级后的 body 服从现有 encode budget、图片准备、timeout/cancel 与诊断脱敏；无格式变化即返回原错误。各次尝试共用 `request_id`；HTTP 200 后进入既有 `StreamStarted` 路径。`run_request` 持有本请求格式，503 等瞬态错误重试该格式。只在获得 `AttemptOutcome::Success` 且本次发生兼容降级时，才向原 generation 原子回写最终格式。保留原有取消及已输出流的终止处理。
- [x] 将 latch 实例绑定到 sampler 实际执行的端点。native 的 UpdateEndpoint 创建新实例，旧请求只持有原 Arc。guarded 同时区分 actor 提交时的 endpoint generation、许可 auth_generation 与 replay scope；不能直接以许可 config 中初始化为 0 的 generation 复用状态。延迟的 GuardedReady 仅能使用其所属代的状态。用单调原子更新避免迟到的 Basic 覆盖 Disabled。
- [x] 复跑 `cargo test --offline -p sampler pc_fallback_`、`cargo test --offline -p sampler --test provider_errors` 和 `cargo test --offline -p sampler --test access`。提交 `feat(sampler): downgrade rejected Messages cache controls per endpoint`。

### Task 7: 在采样提交事务中维护最近及累计用量

**Files:** 文件表 7。测试放入 `crates/sampler/tests/{responses_sse.rs,chat_completions_sse.rs,messages_sse.rs}`、`crates/chat/src/{usage.rs,handle.rs,actor.rs,session_transactions.rs}` 和 `crates/shell/src/session/rewind_cmd.rs`。

**Interfaces:** `TokenUsage.cache_creation_input_tokens: Option<u64>` 作为可选上游写入量。沿用 `TokenLedger::record_usage(&mut self, usage: &TokenUsage, current_estimate: u64, current_item_count: u64)`。新增 `last_input_tokens, last_cached_input_tokens: Option<u64>` 及 `total_input_tokens, total_cached_input_tokens: u64`，均 serde default。增加 `TokenLedger::for_rewind(&self, items: &[ConversationItem]) -> TokenLedger` 与 `reset_cache_usage_for_fork(&mut self)`。

- [x] 写 `pc_usage_stream_fields`（三个后端各一例）、`pc_usage_ledger_transactions` 和 `pc_usage_rewind_restart`。两个主响应依次得到 (100,40)、(80,20)，总量 (180,60)，最近 (80,20)；回退后最近为 (None,None)，重开后再来 (30,5)，总量应为 (210,65)。缺失读量必须能与零区分，带有效输入的 Partial 应计入，累加接近 u64 上限时饱和。用失效/回滚夹具验证失败提交没有重复消费。Messages 示例 10 未缓存 + 5 读取 + 3 创建，应得到 input=18、cached=5、creation=3。每个后端将写入量参数化为缺失、0、3。Responses 和 Chat 固定总输入 18，三组解析结果均为 `input_tokens == Some(18)`，写入量分别为 `None`、`Some(0)`、`Some(3)`。
- [x] 写 `pc_usage_compaction_meta_failure`，复用任务 4 的压缩侧车失败夹具。在侧车已保存 total=(180,60)、last=(80,20) 及两条血统后，执行“压缩缩短历史成功 → 侧车写入失败 → 无其他成功持久化 → 正常关闭 → 重开”。分别覆盖侧车历史计数超前及 usage anchor 超前，断言四个统计字段与血统保留，而权威上下文基线失效并由当前历史估算。重开后提交 (30,5)，断言 total=(210,65)、last=(30,5)，下一次成功持久化修正侧车历史计数；再次重开不得重记消费。对缺失、不可读及未知 schema 侧车确认仍走原回退，不恢复不可信统计。
- [x] 运行 `cargo test --offline -p sampler -p chat -p shell pc_usage_`，确认解析、重开和回退的预期差异。
- [x] 保留现有 Responses/Chat 读量兼容字段和 Messages 流内合并语义。分别将 Responses 的 `usage.input_tokens_details.cache_write_tokens`、Chat 的 `usage.prompt_tokens_details.cache_write_tokens` 和 Messages 的 `cache_creation_input_tokens` 映射到同一可选字段。前两者直接沿用上游输入总数，Messages 维持现有三项加总。写入量缺失时省略字段，显式零保留。沿用 `commit_sample` 内部的既有账本更新与 persist/rollback 位置，按每次真正提交的主响应更新一次，绝不在事件投递或重载时重记。Missing 及无有效输入的 Partial 沿用上下文基线更新行为，保留缓存统计；有效输入时按本次可选读数更新 last，累计按 saturating_add。
- [x] `for_rewind` 复用 `reseeded_for_items` 生成上下文估算，然后从当前已提交账本复制总量，清空两个 last。由 chat actor 在 prepare 的同一事务快照取这些值，消除 shell 提前读账本再发送 prepare 的竞态。两条血统走任务 4 的暂存元数据，commit 成功才切换，abort 恢复原账本。用户历史 fork 单独清零两个累计并将 last 置 None；compact/reseed、clear_authoritative、重开保留统计。
- [x] 修改 `handle.rs::load_validated_ledger` 的恢复分支，将 schema/可读性校验与上下文基线有效性分离。可读且 schema 有效、仅因历史计数或 usage anchor 超前而不能恢复上下文基线时，从侧车保留两个 `total_*` 和两个 `last_*`，与任务 4 的两条血统一同恢复；仅清除上下文权威基线及其关联锚点、增量，按当前历史重算估算，沿用通知回执对账。不得在该分支直接以整本 `TokenLedger::default()` 覆盖已保存统计。侧车缺失、不可读或未知 schema 的回退不放宽。故障用例不得通过正常关闭前额外保存侧车来掩盖现有“压缩已提交但 `persist_meta` 失败、关闭只 flush 历史”的路径。
- [x] 复跑上述测试及 `cargo test --offline -p chat --lib rewind`。确认原上下文基线断言仍通过，提交 `feat(chat): account for cached input across commits and rewind`。

### Task 8: 将同一份用量送到日志、事件、状态面板和 ACP

**Files:** 文件表 8。测试放在 `crates/shell/src/session/{mod.rs,events.rs,turn.rs,compact.rs}`、`crates/tandrio/src/session_ui/mod.rs`、`crates/tandrio/tests/headless.rs`、`crates/acp/src/events/{v1.rs,v2.rs}`。更新已有事件字面量与穷举匹配。

**Interfaces:** `SessionEvent::Usage { used_tokens: u64, last_input_tokens: Option<u64>, last_cached_input_tokens: Option<u64>, total_input_tokens: u64, total_cached_input_tokens: u64 }`。在 shell 定义轻量可复制的 `CacheUsageSnapshot`，包含上述四个缓存统计字段（不含上下文 used），由同一份 `TokenLedger` 投影。ACP 提供 `SessionObservability::cache_usage(&self) -> CacheUsageSnapshot`；TUI 提供 `format_cache_usage(enabled: bool, usage: CacheUsageSnapshot) -> String`。

- [x] 写 `pc_observe_route_roundtrip`、`pc_observe_overlay`、`pc_observe_headless`、`pc_observe_acp` 和 `pc_observe_trace`。普通事件、路由保留队列、恢复首帧应携带完全相同的四个值。UI 用 last=(100,25)、total=(400,100) 验证两处均为 25%，另验 `off`、`—`、rewind 后 `last —`、已知零命中、缺失读数、零分母。ACP v1/v2 的 wire JSON 与原 golden 相等，同时从持久的 translator 状态取到统计；失败的 prepare 不抢先发布新值。Headless 的 observer 能取到实际事件，默认 stdout 只有最终文本。
- [x] 增加 `pc_observe_missing_usage_after_hit`，连续提交两个不同 `request_id` 的主响应。前者 `(100,25)`，后者缺整份 usage；即使侧车仍为 `(100,25)`，后者也须有自己的完成记录，读取量和命中率为空。另测读数为零时记录 0，以及 compaction 有正读数时不能用它判定主请求。
- [x] 运行 `cargo test --offline -p shell -p tandrio -p acp pc_observe_`，确认真实消费者的断言失败。
- [x] `TurnCtx::emit_usage_with_route_origin` 用同一个 `model_context_usage_snapshot` 计算 used 与四个字段；在 `session/actor.rs` 的路由变更预提交、恢复/重放路径上同样用已准备或已提交的账本。修改 `events.rs` 中 RouteUsage 的打包、解包、预留 outbox、预算估算及取消/回滚路径，防止从单个 used 值重建事件时丢字段。新增四个数值只占固定存储。TUI 的 event loop 和 status snapshot 一起接收，替换会话时清空旧快照，从当前路由读 enabled；有数据时用现有 `fmt_tokens` 输出设计 §8.3 的格式，未知或分母为零时百分比显示 `—`。
- [x] ACP 的 v1/v2 译码器各自持有长期存活的 `SessionObservability`，把现有 `UsagePair` 和新快照纳入该对象。普通 root usage 在交付路径更新，route usage 随原 prepare/commit 和 snapshot/restore 一起提交，child usage 继续隔离。保留现有 `UsageUpdate`、协商版本和配对规则。Headless 沿用 `run_headless_with_event_observer` 回调。
- [x] `turn.rs` 在主采样提交成功后，用该次 sampler `request_id` 和**该响应自身**的 `TokenUsage` 发一条 `kind = "main"` 的完成记录；compact 的每个 summarizer 请求用自己的 ID 和 `kind = "compaction"`。包含 session_id、绑定的模型/后端、实际发送的归一化 key、input_tokens、cached_input_tokens、cache_hit_percent、cache_creation_input_tokens。缺整份 usage 也发带 ID 的记录；缺数值时省略，对真实零输出 0，缺分母或分母为零时省略百分比。
- [x] 在 `tandrio::prompt_cache` 的事件发出前，对归一化 key 做实际执行端点的凭据值检查；包含凭据则整值输出 `<redacted>`。具体由 sampler 从绑定配置提供可记录的 key，shell 只保存这一小段日志上下文。subscriber 针对该 target 和精确字段 `prompt_cache_key` 使用值脱敏，对列出的数值字段按数值类型记录；其他 key/token/header 等字段走既有脱敏路径。测试普通 key 在两次输出中一致可见、pinned key 等于端点凭据时已遮蔽、其他敏感头值及其他 target 的敏感字段仍被遮蔽。
- [x] 在独立 CLI 的 TUI/Headless 分流前按 `RUST_LOG=tandrio::prompt_cache=info` 安装目标 stderr subscriber，使交互式 `/compact` 可以录制本次用量。默认运行沿用原输出，嵌入调用尊重现有 subscriber。子进程测试覆盖日志开关、请求 ID、普通 key、凭据脱敏及 Headless stdout。
- [x] 复跑上述过滤测试，再运行 `cargo test --offline -p tandrio --test headless` 和 `cargo test --offline -p acp --test replay`。提交 `feat(observability): surface prompt cache usage across sessions`。

### Task 9: 回归与真实服务商验收

**Files:** 运行任务 1–8 的现有入口。证据写入实施交付记录，包括程序提交、provider/model、模式、时间与服务端计数；不记录凭据、HTTP 头值或会话正文。

**Interfaces:** 使用正常 TUI 的 `/compact`、`/status`、会话侧车和任务 8 可按 `request_id` 区分的完成日志。通过条件采用设计 §9。此任务同时验收主路径、压缩重建的前缀、实际服务端计数。

- [ ] 在同一次 checkout 串行运行以下检查。定向测试需要列出前述命名用例，workspace tests 与 Clippy 应退出 0；失败时在对应任务的代码和回归用例修复后再验。

  ```bash
  cargo fmt --all -- --check
  cargo check --workspace --tests --offline
  cargo test --workspace --offline
  cargo clippy --workspace --all-targets --offline -- -D warnings
  ```

- [ ] 在有凭据的真实端点固定模型、工具表、推理设置和 TTL。将 `model` 设为测试用 `provider/model`，`log_path` 指向本次新日志，运行 `RUST_LOG=tandrio::prompt_cache=info cargo run --offline -p tandrio --bin tandrio -- --model "$model" 2>"$log_path"`，保留 stdin/stdout 的 TTY。Chat Completions 须启用该 provider 支持的流式 usage。先发送一条超过模型最低可缓存长度的稳定 user 消息，再逐次追加两个短问题，均要求简答、不调用工具。每轮等待完成，记录该 session 对应的 `kind = "main"`、`request_id`、`input_tokens` 和 `cached_input_tokens` 为 pre1、pre2、pre3。pre2 与 pre3 各自的读数须大于零。
- [ ] 在同一 TUI 中执行 `/compact` 并确认成功。压缩后第一轮放入两轮共有且超过门槛的稳定前缀，第二轮追加短问题，按同一方式记录 post1、post2。post1 允许零，要求 `post2.cached_input_tokens > 0`。按 ID 排除 `kind = "compaction"` 的记录。读取会话侧车 `.usage.total_input_tokens` 和 `.usage.total_cached_input_tokens`，将压缩前后差额与 post1、post2 的有效输入和读取量之和核对。单独验收显式模式的实际命中，implicit 模式复跑普通多轮用例。
- [ ] 在交付记录中逐行填写模式、阶段、`request_id` 和本次服务端原始计数。所需请求无唯一匹配完成记录或缺 usage/必需读数时，将相应项标为待验；有确切零但要求正数时，记录该轮未命中。侧车 `last_*` 只表示最近有效用量。以 `pc_observe_missing_usage_after_hit` 的两轮记录复核判定：前轮命中、后轮缺 usage 时，后轮仍待验。记录真实端点权限、前缀长度及观测结果，离线录包单列。
- [x] 汇总各任务提交及真实验收结果；若验收暴露缺陷，修复提交须包含相应回归。仅执行验收时无需空提交。

## 实施交付记录

| 任务 | 提交 |
| --- | --- |
| 1. 公共策略和 key 归一化 | `8fdc1ffa` |
| 2. 后端编码和预算 | `7a4b94b9` |
| 3. 生效端点和配置重载 | `6d0fa431`、`999e24f9`、`8916807e` |
| 4. 会话血统事务 | `f6f4a72b`、`ff22ee8f` |
| 5. 请求身份与实际端点 | `7694c8da`、`889d15b6` |
| 6. Messages 降级 | `af51a241`、`a4fa9751` |
| 7. 会话用量账本 | `5fb5dde4`、`3eb9434d`、`d7f826e4` |
| 8. 日志和事件 | `c61a75c2`、`3b10c9f7` |
| 整分支审查修复 | `6e3115b6` |

### 固定工具链回归

验证对象为代码提交 `6e3115b6`。Cargo、rustc 和 Clippy 均使用仓库固定的 1.88 工具链。较早的定向 RED/GREEN 用同一个 Homebrew rustc 1.98.1 成对运行。

| 检查 | 结果 |
| --- | --- |
| `cargo check --workspace --tests --offline` | 退出 0 |
| `cargo test --workspace --offline` | 退出 0。6,051 项通过，11 项跳过，38 个计划命名用例均有通过记录 |
| `cargo fmt --all -- --check` | 退出 1。功能分支与基线 `a937743a` 有完全相同的 18 个文件、52 处差异 |
| `cargo clippy --workspace --all-targets --offline -- -D warnings` | 退出 101。基线现有的 `crates/tools/tests/bash.rs:2355` 告警被提升为错误 |
| `cargo clippy --workspace --all-targets --offline` | 退出 0。对比基线与功能分支，各有 5 条相同告警 |
| 代码提交范围 `git diff --check` | 退出 0 |

整库测试于北京时间 2026-12-04 00:36:49 开始，01:09:40 结束。使用 `--test-threads=1` 和 `RUST_MIN_STACK=16777216`，保留原有忽略标记。早期使用同一 Homebrew rustc 1.98.1 的对照中，默认测试线程栈溢出在请求身份改动前后的两个提交均曾复现。

### 真实服务商验收

现有接口配置使用非本机 HTTP。对同一主机进行无凭据的 HTTPS 检查，TLS 验证未成功。记录日期为 2026-12-04（北京时间）。等待可用的 HTTPS 服务商和支持所测模式的模型，以下阶段尚无服务端读数。

| 模式 | 阶段 | request_id | input_tokens | cached_input_tokens | 结果 |
| --- | --- | --- | ---: | ---: | --- |
| explicit | pre1 | — | — | — | 待验 |
| explicit | pre2 | — | — | — | 待验 |
| explicit | pre3 | — | — | — | 待验 |
| explicit | post1 | — | — | — | 待验 |
| explicit | post2 | — | — | — | 待验 |
| implicit | pre1 | — | — | — | 待验 |
| implicit | pre2 | — | — | — | 待验 |
| implicit | pre3 | — | — | — | 待验 |

本机 HTTP 录包验证了首请求、后续请求、压缩、用量有无、重试和日志关联。真实命中保留为待验项。
