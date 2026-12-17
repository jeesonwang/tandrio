# Prompt 缓存亲和性（Prompt Cache Affinity）设计文档

- **日期**：2026-12-03
- **需求来源**：`prompt-cache-affinity-requirement-2026-12-03.md`（todo 第 12 项）
- **参考实现**：`oh-my-pi`（本轮核对 `1263bcd`）
- **基线提交**：`tandrio` `main`（HEAD `a937743a`，已合入 `feat/multiagent-v2-delta`）
- **状态**：待用户确认

---

## 1. 背景与为什么现在做（Intent & Why）

MVP 设计文档（`docs/superpowers/specs/2026-08-18-tandrio-mvp-design.md`）最初刻意裁剪了 `prompt_cache_key` 路由能力，原因是当时“前缀稳定”的两个前提尚未补齐。目前这两个前置条件已经在 `main` 上落地：

1. **工具表稳定**：第 3 项 `tool_search` / `tool_call` 已落地，活跃工具表在会话内固定；
2. **`fork_turns=all` 前缀对齐**：`feat/multiagent-v2-delta` 已合入 `main`（`crates/shell/src/subagents/fork.rs`、`crates/shell/src/subagents/factory.rs`），`fork_turns=all` 通过 `ForkRequestSurface` 原样继承父会话的有效系统提示、工具声明与 `<environment_context>`，并将 `<fork_context>` 放到继承历史末尾；
3. **历史的稳定范围**：正常连续采样可复用未变的历史前缀。压缩会重写历史，用户 `/rewind` 会截断历史；两者都沿用原会话身份和已有缓存血统。

在此基础上，本特性补齐长会话（含 `/fork`、子代理与压缩）的 **提示缓存亲和性与观测链路**，让同一条上下文链路的请求被服务商路由到同一缓存节点并正确声明缓存断点，从而真正触发服务商侧的 `cached_tokens` 命中，降低首字延迟与输入 token 费用。

**核心机制认知**：
- 缓存由模型服务商自动维护，Tandrio 不在本地自建内容缓存；
- `prompt_cache_key` 与 `x-grok-conv-id` 等路由信号本身不建缓存，仅作为“尽量路由到同一缓存机器”的亲和提示；
- 缓存是否命中完全取决于请求前缀内容是否逐字一致；**key 相同不等于命中**，任何系统提示、工具定义或前缀消息的改动都会导致前缀断链；
- 验收以服务商返回的 `cached_tokens > 0` 为准，而不是只看请求体里有没有带 key（D5）。

---

## 2. 目标、非目标与反目标

### 2.1 目标（Goals）
1. **按 provider/模型兼容性 gating 发送路由信号（D1, D8）**：依据配置与 `api` + `base_url` 保守推断决定是否发送 `prompt_cache_key`（同时支持 OpenAI/xAI 的 Responses 与 Chat Completions）、是否附带会话路由头（如 xAI 的 `x-grok-conv-id`），以及是否发送 Messages `cache_control`；不支持的模型/路由静默无操作。
2. **总开关与一键回滚**：支持在全局、provider、model 层级配置 `prompt_cache = false`；关闭时请求体 `prompt_cache_key`、`prompt_cache_options` / `prompt_cache_breakpoint`、缓存会话头与 Messages `cache_control` 全部停发。
3. **会话级稳定 key 与 wire 归一化（D1, D2）**：区分 `session_id`（每个会话/fork 独立）与缓存亲和血统 `cache_lineage`；发送前归一化到 `<= 64` 字符（超长或含非安全字符确定性哈希为 `pc_<32-hex>`）。
4. **显式 key 与自动派生区分（D2）**：显式配置 `prompt_cache_key` 为 pinned，不随模型切换变化；自动派生 key 绑定模型维度，确保同会话同模型稳定，切换模型或角色后变化。
5. **Fork 继承与兄弟共享（D3, D4）**：
   - 用户 `/fork` 与 subagent `fork_turns=all` 继承父会话的缓存血统，同时拥有独立的新 `session_id`；
   - `fork_turns=none` 子会话在内存暂存候选血统。首次用到它的主请求将其持久化；之后每个请求都按当前模型的 `shared_prompt_cache` 决定使用共享血统或普通血统。
6. **压缩不换 key（§6）**：压缩（compaction）请求自身沿用会话当前 `prompt_cache_key`（与路由头），压缩完成后会话沿用同一 key，不换新 key。
7. **OpenAI GPT-5.6+ 断点与 Messages 拒收降级（一期一并完成）**：
   - 支持 OpenAI `prompt_cache_options { mode, ttl }` 与 `prompt_cache_breakpoint`（含 `12h` 仅限 Responses 校验）；
   - Messages 按实际请求内容处理 `cache_control` 拒收：基础断点被拒时直接移除断点，只有请求确实携带 `ttl` / `scope` 时才先移除选项。降级成功后按端点 generation 记住可用格式。
8. **全链路 `cached_tokens` 可观测（D5, D7）**：将服务端返回的 `cached_input_tokens` 持久化进 `.meta.json`，并透出到 `tracing` 回合日志、`SessionEvent::Usage`、`/status` 面板、headless 事件观察与 ACP observability。

### 2.2 非目标（Non-Goals）
- 不在 Tandrio 本地构建内容缓存，不修改发送给模型的系统提示、工具声明或历史正文；
- 不保证在短会话或内容频繁变动场景下的命中率；
- 不修改现有会话上下文长度估算与自动压缩阈值算法（`authoritative_context_total()` 计算口径保持不变）。

### 2.3 反目标（Anti-Goals）
- 禁止向未声明支持的第三方 Chat Completions 兼容端点硬发 `prompt_cache_key` 或 `prompt_cache_options` 导致 400 失败；
- 禁止将 `session_id` 与 `prompt_cache_key` 混用为一个值；
- 禁止把未消费的 `task_sibling_candidate` 提前落盘或传播进下级 fork、新窗口或无状态侧路请求（`aux_model` / `small_model`）；
- 禁止为了提高命中率去篡改或冻结正常的系统提示/工具更新；
- 禁止破坏已有 `config.toml`、`.meta.json` 与 ACP v1/v2 协议兼容。

---

## 3. 方案对比与选型（Approaches）

针对 Tandrio（纯 `config.toml` 配置驱动，无 OMP 式内置全量模型目录）如何落地 D1 兼容性 gating 与 D4 `shared_prompt_cache` opt-in，评估了三个方案：

| 方案 | 描述 | 优点 | 缺点 / 权衡 | 结论 |
| --- | --- | --- | --- | --- |
| **方案 A（选定）** | 按 `api` + `base_url` 做保守默认推断 + `config.toml` 全局 / provider / model 三层显式覆写 + 一期同步支持 OpenAI GPT-5.6+ 断点 | 官方 OpenAI / Azure OpenAI / xAI 开箱即用；OpenRouter 与未知第三方 `chat_completions` 默认不发 key，防 400；无需维护静态模型目录 | 未识别的兼容 OpenAI 网关或 OpenRouter 上游 OpenAI 模型若支持 key/breakpoints，需用户在 `config.toml` 显式打开 | **采用**（用户已确认） |
| **方案 B** | 纯显式配置，不做任何 `base_url` 推断 | 零隐式规则，完全显式 | 官方 OpenAI / Azure OpenAI / OpenRouter / xAI 也要求用户额外写开关才生效，开箱体验差 | 放弃 |
| **方案 C** | 内置一份按模型名/provider 匹配的能力规则表（类似 OMP KDL） | 细粒度最高 | 与 Tandrio 纯配置定位冲突，后续新模型需要持续发版更新表项 | 放弃 |

关于断点层范围：用户已确认 **一期同步完成 OpenAI GPT-5.6+ 断点机制**（`prompt_cache_options` + `prompt_cache_breakpoint` + `12h` 仅限 Responses 校验）。

---

## 4. 架构总览与四层设计

设计严格遵守 workspace crate 依赖方向（DAG）：
`protocol -> sampler / tools -> {agent, chat} -> shell -> acp -> tandrio`

整体分为四层：
1. **Layer 1 — 配置与策略解析层**：`config.rs` -> `ModelCapabilities` -> `RouteSnapshot` -> `EndpointUpdate` -> `SamplerConfig` / `PersistedRouteSettings`；
2. **Layer 2 — Key 生命周期与派生层**：`crates/protocol` 归一化函数 + `crates/chat` `SessionMeta` 持久化字段 + `crates/shell` 血统继承、stash/promote 与请求装配；
3. **Layer 3 — Wire 编码与传输/降级层**：`crates/protocol/src/conversation/{responses,chat_completions,messages}.rs` + `crates/sampler/src/actor.rs`；
4. **Layer 4 — `cached_tokens` 观测层**：`crates/sampler/src/stream/*` -> `crates/chat/src/usage.rs` -> `crates/shell/src/session/{turn,events}.rs` -> `crates/acp` & `crates/tandrio`。

---

## 5. Layer 1：配置模型与兼容性 Gating

### 5.1 配置层优先级与继承链
顶层 `prompt_cache` 是全局总开关。每条路由先取模型配置（`[[providers.models]]` 或 `[[models]]`），缺失时继承 provider 配置，再用 §5.3 的端点默认值补齐能力。局部开关缺省为开启。最终 `enabled = global_enabled && local_enabled`；启动、切换模型和恢复旧会话均使用当前生效的全局值。成功热重载后，根会话和常驻 native 子代理的新主请求、压缩与辅助请求也使用最新总开关。已绑定的请求及其重试沿用绑定时的策略。

### 5.2 新增配置字段（`crates/tandrio/src/config.rs`）

所有字段均使用 `#[serde(default)]`，保持老配置文件完全兼容。

#### 全局顶层（`CatalogFile` / `FileConfig` / `AppConfig`）
- `prompt_cache: Option<bool>`：全局缓存总开关，默认 `true`。**设计决定（严格总闸语义）**：只要顶层显式设为 `Some(false)`，即作为紧急一键回滚总闸强制关闭所有路由 key、会话缓存头、OpenAI 断点与 Messages `cache_control`（不可被下级 provider/model 的 `true` 重新打开）；仅当顶层未配置或为 `true` 时，下级 provider/model 的 `prompt_cache = false` 可做局部关闭。同时明确：`prompt_cache` **不加入** `CONNECTION_KEYS`，仅配置顶层总开关时不会意外触发合成隐式 `default` provider。

#### Provider 级（`ProviderFile` / `ProviderDefinition`）与 Model 级（`ModelFileEntry` / `ModelCapabilities`）
| 字段名 | 类型 | 默认值（未配置时） | 说明 |
| --- | --- | --- | --- |
| `prompt_cache` | `Option<bool>` | 继承上级（顶层默认 `true`） | 当前 provider/model 的局部缓存开关（顶层为 `false` 时强制关闭） |
| `prompt_cache_key` | `Option<String>` | `None` | 显式 pinned 缓存 key；空白字符串等价于 `None` |
| `supports_prompt_cache_key` | `Option<bool>` | 见 §5.3 推断表 | 是否在 OpenAI-family 请求体发送 `prompt_cache_key` |
| `prompt_cache_session_header` | `Option<String>` | 见 §5.3 推断表 | 会话亲和头名称（如 `"x-grok-conv-id"`）；显式设为空串 `""` 表示禁用自动推断的请求头 |
| `shared_prompt_cache` | `Option<bool>` | `Some(false)` | 每次请求按当前模型决定是否使用兄弟会话的共享血统，包括已保存的 family key |
| `supports_prompt_cache_breakpoints` | `Option<bool>` | `None`（按官方 host + 模型名推断） | 断点能力覆写口：未配置时按官方 host（`api.openai.com` / Azure）+ 模型 id 符合 gpt-5.6+ 形状推断（抄 Qwen 模型名正则）；显式 `true` 强制开启（如 Azure 自定义部署名），显式 `false` 强制关闭 |
| `prompt_cache_mode` | `Option<PromptCacheMode>` | `None` | 可取 `implicit` 或 `explicit`。支持断点的路由仅配 TTL 时取 `implicit`；mode 和 TTL 均缺省时省略 `prompt_cache_options`。 |
| `prompt_cache_ttl` | `Option<PromptCacheTtl>` | `None` | 可取 `30m` 或 `12h`。仅配 mode 时取 `30m`；`12h` 的后端限制见 §5.4。 |
| `prompt_cache_breakpoint` | `Option<PromptCacheBreakpoint>` | `None` | `"auto"` \| `"none"`；仅在 `mode = "explicit"` 且断点能力为 true 时生效，未配默认 `"auto"`（多边界标记，见 §7.2） |

### 5.3 按 `api` + `base_url` 的保守默认推断规则

从 `base_url` 解析 `Url::host_str()`（转小写并去掉末尾点号、忽略端口与路径前缀，非标路径如代理挂载仍匹配主机名）。子域名匹配采用严格的域名后缀校验（精确等于目标域或以 `.` 开头后缀匹配，例如 `host == domain || host.ends_with(&format!(".{domain}"))`，禁止裸子串匹配如 `evilopenai.azure.com`）：

| `api` | `base_url` host | `supports_prompt_cache_key` 默认 | `prompt_cache_session_header` 默认 | `shared_prompt_cache` 默认 | `supports_prompt_cache_breakpoints` 默认 | Messages `cache_control` |
| --- | --- | --- | --- | --- | --- | --- |
| `responses` | `api.openai.com` | `true` | `None` | `false` | 按模型名推断（gpt-5.6+ 为 true） | N/A |
| `chat_completions` | `api.openai.com` | `true` | `None` | `false` | 按模型名推断（gpt-5.6+ 为 true） | N/A |
| `responses` | Azure OpenAI（`*.openai.azure.com`、`*.cognitiveservices.azure.com`、`*.services.ai.azure.com`） | `true` | `None` | `false` | 按模型名推断（gpt-5.6+ 为 true） | N/A |
| `chat_completions` | Azure OpenAI（`*.openai.azure.com`、`*.cognitiveservices.azure.com`、`*.services.ai.azure.com`） | `true` | `None` | `false` | 按模型名推断（gpt-5.6+ 为 true） | N/A |
| `responses` | OpenRouter（`openrouter.ai`、`*.openrouter.ai`） | `false`（默认不发，需显式打开） | `None` | `false` | `false` | N/A |
| `chat_completions` | OpenRouter（`openrouter.ai`、`*.openrouter.ai`） | `false`（默认不发，需显式打开） | `None` | `false` | `false` | N/A |
| `responses` | `api.x.ai` | `true` | `Some("x-grok-conv-id")` | `false` | `false` | N/A |
| `chat_completions` | `api.x.ai` | `true` | `Some("x-grok-conv-id")` | `false` | `false` | N/A |
| `responses` | 其它 host | `true`（保持现有兼容，可显式设 `false`） | `None` | `false` | `false` | N/A |
| `chat_completions` | 其它 host | `false`（防止第三方网关报 400） | `None` | `false` | `false` | N/A |
| `messages` | 任意 host | `false` | `None` | `false` | `false` | 随实际路由的有效开关启用。主 sampler 的拒收降级见 §7.4，侧路见 §6.4。 |

**设计决定**：`shared_prompt_cache` 采取保守默认 `false`，只在配置文件显式开启时激活，避免误将不同系统提示/网关模型并入共享桶。`supports_prompt_cache_breakpoints` 不做必开的第二开关：默认按官方 host（`api.openai.com` / Azure）+ 模型 id 符合 gpt-5.6+ 形状推断（抄 Qwen 模型名正则 `/^gpt-(\d+)(?:\.(\d+))?(?:[-.]|$)/i`，major > 5 或 major == 5 且 minor >= 6）；仅在模型 id 不符合正则但实际支持时（如 Azure 自定义部署名）由用户显式覆写。Tandrio 对 OpenRouter 的 Responses 和 Chat Completions 都默认省略 body key，支持该字段的路由可显式启用。此项是 Tandrio 的兼容策略。oh-my-pi 的 OpenRouter Responses 在缓存开启时可同时发送 `session_id` 与 `prompt_cache_key`，省略显式 key 时会从会话 ID 派生。[oh-my-pi 请求录制测试](https://github.com/can1357/oh-my-pi/blob/1263bcd83293946b445e0561fc49a464366f0ead/packages/ai/test/openai-responses-cache-affinity.test.ts#L745-L779)

### 5.4 配置校验规则（Fast-fail 与静默无操作区分）
1. **HTTP 头名称校验**：非空 `prompt_cache_session_header` 在配置加载阶段必须通过 `sampler::validate_header(name, "probe")`（即合法 `HeaderName`），非法值按现有 `provider`/`model` 宽松目录约定记入 `catalog.warnings` 并丢弃该出错条目（若当前选中的路由/模型被丢弃或目录为空，则 `load_config` 返回 `ConfigError`）。
2. **用最终端点解析策略**。目录读取时保留 provider/model 的显式配置（包括显式 `false` 和空 header）及其缺省状态。启动和 `/model` 重载须在 `apply_process_endpoint` 应用 CLI 的 `--api`、`--base-url` 及环境变量的 URL 覆盖之后，按最终 `(api_backend, base_url, model_id)` 做 §5.3 推断并校验。ACP 在 `reload_with_overlay` 应用 `ProviderEndpointOverride` 后调用同一解析逻辑。仅依赖最终端点的校验推迟到覆盖完成，避免合法路由因文件中的旧 host/API 被提前丢弃。切换端点时重新推断所有缺省项，继续尊重显式覆写。
3. **OpenAI 断点判定表**。以下输入均为继承后的值，按行从上往下匹配。配置校验和协议编码共用此规则。即使总开关关闭也校验配置；通过校验后，只有 `enabled` 为真才发送表中列出的字段。

| 最终后端与断点能力 | mode | TTL | 结果 |
| --- | --- | --- | --- |
| Messages | 任意 | 任意 | 忽略 OpenAI 专用配置；显式配置这些字段时记录 warning。Messages 断点见 §7.4。 |
| Responses / Chat Completions，能力关闭 | `explicit` | 任意 | 配置错误 |
| Responses / Chat Completions，能力关闭 | 缺省或 `implicit` | 任意 | 忽略选项，包含仅配 TTL 的情况 |
| Chat Completions，能力开启 | 任意 | `12h` | 配置错误，包含仅配 TTL 的情况 |
| Responses / Chat Completions，能力开启 | 缺省 | 缺省 | 省略 `prompt_cache_options` |
| Responses / Chat Completions，能力开启 | 缺省 | 当前后端支持的 TTL | 发送 `{mode: "implicit", ttl: 配置值}` |
| Responses / Chat Completions，能力开启 | `implicit` 或 `explicit` | 缺省或当前后端支持的 TTL | 发送配置的 mode，TTL 缺省取 `30m` |

   `prompt_cache_breakpoint` 仅控制显式模式下是否标记内容块，单独配置该字段不会启动显式模式。目录对最终无效的条目沿用 `catalog.warnings` 和条目剔除约定；选中路由失效或目录为空时返回 `ConfigError`。ACP 无效覆盖返回 `AuthError::InvalidConfiguration`，协议层直接调用遇到非法组合返回 `ProviderStateError`。

4. **路由快照与子代理冷恢复**。`ModelCapabilities` 保留配置来源，`RouteSnapshot` / `EndpointUpdate` / `SamplerConfig` 携带最终的 `PromptCachePolicy`。`PersistedRouteSettings` 保存恢复所需的局部配置，新增字段用 `#[serde(default)]`。现有来源和指纹校验继续执行。旧快照缺少策略字段时，使用通过校验的当前 provider/model 配置与端点推断值。

   `SourceChildConfigResolver::resolve` 用 `saved.route` 重建路由后会替换目录中的同名条目。恢复时先按实际端点解析局部策略，再用当前根配置计算 `enabled = global_enabled && local_enabled`，最后才替换目录条目并发布 sampler 端点。持久化时的全局值不能决定本次发送；具名 provider 指纹未变也必须执行这一步。后续切换至候选路由时同样应用当前总开关。`route_snapshots_eq` 及运行时、持久化路由的相等性比较纳入对应策略，确保配置刷新能传递到发送端。

5. **native 请求与端点版本绑定**。主采样和每阶段压缩在选择血统前，由 sampler actor 按队列顺序为该次请求固定实际执行端点，包括 generation、重放范围、模型与策略。装配、HTTP 发送和重试使用这一次绑定。若更新先被处理，使用新端点规则，原请求上下文与新范围不兼容时须在提升候选和发送前返回路由已变。若绑定先完成，此请求在已绑定端点执行，下一请求重新绑定。guarded 路径使用已验证的 `SamplingPermit`。

---

## 6. Layer 2：Key 派生、归一化与生命周期

### 6.1 两个正交身份（绝不混用）
1. **`session_id`（会话身份）**：
   - 每个会话（主会话、用户 `/fork` 会话、`fork_turns=all`/`none` 子会话）均有唯一且独立的 UUID v7 `session_id`（来源于持久化路径文件名 stem，或测试内存会话的随机 ID）；
   - 仅用于会话存储以及支持会话级路由头的端点（如 xAI 的 `x-grok-conv-id`）；
   - 发送进 HTTP 头前同样执行 §6.3 的 wire 归一化（上限 64 字符）。
2. **`cache_lineage`（缓存亲和血统）**：
   - 决定请求体中 `prompt_cache_key` 的基础血统，可跨 `/fork` 或在同父同角色兄弟之间共享，独立于 `session_id`。

### 6.2 `cache_lineage` 解析优先级与派生公式

每个会话保留两条可以同时存在的血统。**普通血统**取 `inherited_prompt_cache_key`，缺省取自身 `session_id`。**共享血统**取持久化的 `task_prompt_cache_key`，仅供开启 `shared_prompt_cache` 的模型使用。两者都保存拼接模型名之前的值。

每次主请求和压缩请求按当前路由重新选择 body key：

1. `enabled` 或 `supports_prompt_cache_key` 为假时省略 body key，保留会话已有血统和内存候选。header 按 §7.3 单独判断。
2. 有非空显式 `prompt_cache_key` 时直接归一化该值（pinned）。相同的显式配置在不同模型上得到相同的 key。
3. 当前模型开启 `shared_prompt_cache` 时优先选已保存的 `task_prompt_cache_key`。若只有内存中的 `task_sibling_candidate`，仅主请求可将其原子写入本会话的 `.meta.json`，写入成功才清空候选并用该值发请求。写入失败沿用会话持久化错误处理，保留候选供重试。压缩请求只读已保存的血统。
4. 其余情况使用普通血统。模型关闭共享时，已保存的共享血统和待用候选都保留。选中的血统非空时，发送 `format!("{lineage}:m:{model_id}")` 经 `normalize_prompt_cache_key` 归一化后的值，其中 `model_id` 为本次实际请求模型；没有可用血统时省略 body key。

**派生与继承**

- `fork_turns=none` 从独立普通血统开始。父会话有有效血统时，`crates/shell` 将 `{父血统}:{role.name}` 作为子会话的内存候选。父血统依次考虑父路由的显式 pinned 值、父模型允许使用的已保存共享血统、父普通血统。父会话尚未消费的候选不能用于派生；父血统为空时不生成候选。子会话自身配置的 pinned 值仍优先。候选只属于创建它的逻辑会话。LRU 在同一进程内驱逐 runtime 时，子代理管理器按 session id 在内存保留候选；原会话恢复后可在首次符合条件的主请求上提升。进程重启、新窗口和下级 fork 都从各自的会话状态初始化。
- 用户 `/fork` 与 `fork_turns=all` 拥有独立的新 `session_id`，继承父普通血统，并按原字段复制父已保存的共享血统。这样父子在相同路由上解析到相同的 body key，切到关闭共享的模型时仍有正确的普通血统可用。父路由显式配置的 pinned 值由子路由自行读取；历史复制只使用会话元数据。
- 例如同父同角色的两个 `fork_turns=none` 子会话在模型 A 首次使用共享血统后，切到关闭共享的模型 B 时分别用各自 `session_id` 派生 key。切回 A 时两者恢复此前同一个 family key。若其中一个会话在 B 上做历史 fork，新 fork 在 B 上沿用该父会话的普通血统，切回 A 时仍可使用已保存的共享血统。

### 6.3 Wire 归一化规则（`crates/protocol`）

新增公共纯函数 `normalize_prompt_cache_key(raw: &str) -> Option<String>`：
1. `let trimmed = raw.trim();` 若为空返回 `None`；
2. 若 `trimmed.len() <= 64` 且所有字节满足可打印非空白 ASCII（`b'!'..=b'~'`，即 `0x21..=0x7e`）：直接返回 `Some(trimmed.to_string())`；
3. 否则计算 `Sha256::digest(trimmed.as_bytes())`，取前 16 字节编码为 32 位小写十六进制，返回 `Some(format!("pc_{hex}"))`（总长 35 字符 `<= 64`，确定性、安全、跨进程稳定，不泄露原始长 ID 或路径）。

> 注：相比 OMP 使用的 `Bun.hash` Base36，Tandrio 已有 `sha2` workspace 依赖，使用 SHA-256 截断 128-bit 在 Rust 生态零新依赖且跨平台确定性更强，同样符合 64 字符 + `pc_` 前缀上限规范。

### 6.4 压缩请求与侧路请求规则
- **压缩请求（`crates/shell/src/session/compact.rs`）**：
  - `compact_full_replace` 构造 summarizer 请求时，通过同一套 session cache identity 解析方法填充 `prompt_cache_key` 与 `prompt_cache_session_id`（以及对应的 `prompt_cache_options`），但**不触发** `task_sibling_candidate` 的首次提升写盘（压缩前通常已有主请求；即使极少数情况先压缩，也不应由一次性 summarizer 固化 sibling key）；
  - 压缩结束后，`SessionMeta` 的 `inherited_prompt_cache_key` 与 `task_prompt_cache_key` 原样保留，不轮换 key（§6）；
  - **设计决定（观测记账分离）**：压缩 summarizer 响应的 `input_tokens` / `cached_input_tokens` 通过结构化日志 `tracing::info!(target: "tandrio::prompt_cache", kind = "compaction", ...)` 记录用于可观测排查，但**不写入** `TokenLedger`（既不覆盖 `authoritative_total`，也不修改 `last_*` / `total_*`），保持 `/status` 与 `SessionEvent::Usage` 专注于主对话轮次的上下文与命中统计。
- **侧路小模型请求**。自动标题仅在配置且可用 `small_model` 时调用（未配置时不调用任何模型、不回退主路由），Auto 审批分类在 `AuxModelRouter::complete_on_route` 得到本次实际路由，包括指定 `small_model` 和回退主路由两种情况。构造请求时显式传 `Some(PromptCacheWireOptions)`，`enabled` 取该路由经全局总开关裁决后的值。Messages 仅在 `enabled` 为真时沿用已有的基础 `cache_control`，关闭时省略所有断点。侧路的 `send_prompt_cache_key` 为 `false`，`openai_breakpoints`、body key 和 session id 均为空，因此不会注入主会话的路由头。侧路不消费候选或更新会话账本。`OneShotSampler` 保持单次发送；若网关拒收则沿用现有侧路错误处理，§7.4 的兼容性重试和锁存属于主 sampler。

### 6.5 `SessionMeta` 持久化与 `/fork` 事务调整（`crates/chat`）
- 在 `crates/chat/src/usage.rs` 的 `SessionMeta` 增加两个可选字段：
  ```rust
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub inherited_prompt_cache_key: Option<String>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub task_prompt_cache_key: Option<String>,
  ```
- `ChatCommand` / `ChatStateHandle` 负责查询和更新血统。chat actor 从侧车载入这两个字段并持有当前值；普通 `persist_meta`、采样、压缩以及重建 `SessionMeta` 的事务都要写回它们。提升共享候选时通过 `write_meta_atomic` 提交新的元数据。
- 子代理树中按 session id 存活的节点与该节点当前 chat actor 共用一个仅在内存中的候选槽。驱逐 runtime 保留槽，恢复同一节点复用它；提升成功后清空，写盘失败或恢复失败可重试。节点永久移除时释放槽。磁盘恢复只读已保存的两条血统，fork 快照只携带已生效的血统。
- 用户 `/fork` 在 `prepare_history_copy` 中读取源元数据。目标的 `inherited_prompt_cache_key` 取源的 `inherited_prompt_cache_key`，缺省时取源路径的 `file_stem()`；目标的 `task_prompt_cache_key` 原样取源的同名字段，保持其逐模型启用的语义。源侧车缺失时仍可用源文件名建立普通血统。将目标元数据写入 fork 的暂存事务，同时清空 `notice_receipts` 并按 §8.2 初始化目标用量。`fork_turns=all` 使用相同的字段映射。
- `/rewind` 在原会话事务中保留两条血统；准备、提交和恢复的账本与侧车约定见 §8.2。

---

## 7. Layer 3：Wire 编码、HTTP 请求头与断点/降级机制

### 7.1 `ConversationRequest` 与 `RequestBuilder`（`crates/protocol`）
- **移除隐式文件名硬编码**：`RequestBuilder::copy_model_context`（`crates/protocol/src/request_payload.rs:144-182`）不再擅自把 `session` 的 `file_stem` 写入 `request.prompt_cache_key`，而是默认留空（或单独放入不进 body 的 `prompt_cache_session_id`），由上层（`crates/shell`）在解析完 `PromptCachePolicy` 与会话血统后显式写入归一化后的 `prompt_cache_key`。
  - *兼容保障*：检查所有依赖 `copy_model_context` 预填 `prompt_cache_key` 的现有单测并同步迁移到显式测试。
- **扩展 `ConversationRequest` 传输选项**（所有非持久化字段均标注 `#[serde(default, skip_serializing, skip_deserializing)]`，且同步计入 `request_bytes` 预算核算）：
  - `prompt_cache_key: Option<String>`（已有字段，仅在允许发送且非空时放进 JSON body）；
  - `prompt_cache_session_id: Option<String>`（新增，用于 HTTP session header 如 `x-grok-conv-id`，不写入 JSON body，不落盘）；
  - `prompt_cache_options: Option<PromptCacheWireOptions>`（新增，控制 OpenAI 断点与 Messages `cache_control` 开关）。
    ```rust
    pub struct PromptCacheWireOptions {
        pub enabled: bool,
        pub send_prompt_cache_key: bool,
        pub apply_messages_cache_control: bool,
        pub openai_breakpoints: Option<OpenAiPromptCacheOptions>,
    }
    ```
  - 协议库直接编码裸 `ConversationRequest` 时沿用既有默认值：Responses 可转发已有的 key，Chat Completions 省略 key，Messages 默认添加 `cache_control`。应用内主请求、压缩和侧路请求须显式传 `Some(PromptCacheWireOptions)`，使关闭策略在真实发送路径上生效。
- 更新 `ApiBackend::forwards_prompt_cache_key(self)` 的文档说明或替换为 `supports_prompt_cache_key_field()`，明确 `ChatCompletions` 与 `Responses` 均可在策略启用时携带 `prompt_cache_key`。

### 7.2 Responses 与 Chat Completions 编码（`responses.rs` & `chat_completions.rs`）

1. **`prompt_cache_key` 字段**：
   - 当 `enabled && send_prompt_cache_key` 且归一化后 `key` 非空：写入 `body["prompt_cache_key"] = json!(key)`。
2. **OpenAI GPT-5.6+ 断点**。编码器按 §5.4 的同一判定表得到已校验的 `{mode, ttl}` 或省略选项。`enabled` 为真且存在选项时写入 `body["prompt_cache_options"]`。仅在该请求实际发送 `prompt_cache_options`、mode 为 `explicit` 且 `prompt_cache_breakpoint` 取 `auto`（默认）时标记下列稳定边界，使后续轮次仍携带前面轮次的标记。

   | 后端 | 可放置 `prompt_cache_breakpoint: {"mode":"explicit"}` 的位置 |
   | --- | --- |
   | Responses | 保留现有顶层 `instructions` 字符串。对 `input` 中已有的 user/developer 消息，标记 `content` 的最后一个可缓存块。对连续的 `function_call_output`，只标记该组最后一项的 **`output`**。纯文本 `output` 原地转为单个 `input_text` 块的数组；多模态 `output` 在原数组最后一个 `input_text`、`input_image` 或 `input_file` 块上打点。保留 `call_id`、块顺序与文本。 |
   | Chat Completions | 在 `messages` 领头的指令段末尾、每条 user/developer 消息末尾及连续 tool 消息的最后一条，在其 `content` 的最后一个可缓存块打点。字符串转为单个 `text` 块，数组使用最后一个 `text`、`image_url` 或 `file` 块。 |

   Responses 顶层 `instructions` 沿用原有字符串。显式模式对上述合格位置按历史顺序去重并保留标记。OpenAI 每次请求最多产生四次缓存写入，显式模式会从最早两个和最近五十个显式断点查找已有前缀。编码器在追加历史和 fork 改写后缀时，按同一规则重建共同前缀的标记，使早期边界仍可参与查找。实际命中以该请求的服务端 usage 为准。[OpenAI Prompt caching](https://developers.openai.com/api/docs/guides/prompt-caching#how-prefix-matching-works)

### 7.3 HTTP Session Header 注入（`crates/sampler/src/actor.rs`）
在 `do_attempt` 组装 `reqwest::Request` 后、交给客户端执行前，按以下规则处理本次请求头。
- 当 `config.prompt_cache.enabled == true`，`config.prompt_cache.session_header` 为 `Some(header_name)`，且 `request.prompt_cache_session_id` 经 `normalize_prompt_cache_key` 后非空：
  - 将认证、显式配置和请求体生成的头先装入最终 `HeaderMap`，以 `HeaderName` 做大小写无关的查找。
  - 仅向空条目插入归一化的 session id。Bearer 的 `Authorization`、`XApiKey` 的 `x-api-key`、JSON 的 `Content-Type` 和同名自定义头均保留原值及数量。
- 当 `config.prompt_cache.enabled == false` 时，不附加该头。
- 实际发送 body key 或注入缓存会话头的请求只跟随同源重定向。遇到跨源跳转时，客户端按原端点的重定向状态终止此次请求。

### 7.4 Messages `cache_control` 开关与端点拒收降级（`messages.rs` & `sampler/src/actor.rs`）
主请求和压缩请求在有效策略允许时沿用现有四个锚点：最后一个活跃工具、系统提示、上一轮和当前轮的消息边界。策略关闭或当前端点已确认拒收全部断点时，编码阶段直接跳过 `apply_cache_control`。侧路按 §6.4 执行。

对确实含断点的 Messages 请求，只有在流开始前收到 HTTP 400、错误体含 `cache_control` 且含拒收特征词时才降级。匹配忽略大小写，特征词沿用 `unsupported`、`not supported`、`not_supported`、`not allowed`、`extra_forbidden`、`unknown`、`unrecognized`、`invalid`、`unexpected`、`disallowed`。每次降级前记录不含请求正文的 warning，并检查本次实际发送的断点：

| 被拒收的请求体 | 本请求下一次发送 | 降级后的 SSE 成功完成时写入端点状态 |
| --- | --- | --- |
| 至少一个断点含 `ttl` 或 `scope` | 移除所有断点中的这些选项，保留基础断点 | 当前 generation 仅禁用扩展选项 |
| 只有基础断点 `{"type":"ephemeral"}` | 移除全部 `cache_control` | 当前 generation 禁用全部断点 |
| 已无断点，或错误与断点无关 | 将错误交回原有处理路径 | 不更新状态 |

当前 `ephemeral_cache_control()` 只生成基础断点，单个逻辑请求至多降级一次。带 `ttl` / `scope` 的请求最多降两档。每次兼容重试都实际改变 body，且独立于 `MAX_RETRIES`。用同一个 `request_id` 保存本请求已尝试的格式；若降级后遇到 503，普通瞬态重试从该格式继续。已有应用层输出的流沿用原有终止路径。

HTTP 200 表示可以开始读流。仅在 `finish_session` 返回 `AttemptOutcome::Success` 且本请求实际降级时，对其原端点 generation 单调收紧共享策略。SSE 错误、无有效结束事件的断流或取消均保留此前已证实的格式。`UpdateEndpoint` 为新 generation 创建独立状态。旧请求迟到的成功只更新原实例。

---

## 8. Layer 4：`cached_tokens` 全链路可观测性

### 8.1 流式解析层（`crates/sampler/src/stream/*` & `crates/protocol/src/conversation.rs`）
- 核验各接口响应解析（以下均为 `crates/sampler/src/stream/` 目录下的流式解析文件，不是 `crates/protocol/src/conversation/` 下的同名编码文件）：
  - **Responses** 读取 `usage.input_tokens_details.cached_tokens` 和 `usage.input_tokens_details.cache_write_tokens`，分别映射为缓存读取量和写入量。
  - **Chat Completions** 保留 `prompt_tokens_details.cached_tokens`、`prompt_cache_hit_tokens`、`cached_tokens` 的读取兼容路径，从 `usage.prompt_tokens_details.cache_write_tokens` 取写入量。
  - **Messages**（`stream/messages.rs:87-122`）：已提取 `cache_read_input_tokens` -> `TokenUsage.cached_input_tokens`，并已将 `uncached + cache_read + cache_creation` 计入 `input_tokens`。
- 在 `TokenUsage`（`crates/protocol/src/conversation.rs`）增加跨后端的可选写入量字段。
  ```rust
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub cache_creation_input_tokens: Option<u64>,
  ```
  三种后端均保留缺失与显式零的区别。Responses 和 Chat 的总输入已经包含缓存读写，直接采用上游输入总数。Messages 按未缓存输入、读取和创建三项求和一次。`authoritative_context_total()` 继续沿用现有口径。

### 8.2 会话持久化账本（`crates/chat/src/usage.rs`）
在 `TokenLedger` 增加向后兼容字段（全部 `#[serde(default)]`）：
```rust
#[serde(default)]
pub last_input_tokens: Option<u64>,
#[serde(default)]
pub last_cached_input_tokens: Option<u64>,
#[serde(default)]
pub total_input_tokens: u64,
#[serde(default)]
pub total_cached_input_tokens: u64,
```
- **记账逻辑 (`TokenLedger::record_usage`)**：
  - 每次**主会话轮次**模型响应带来 `TokenUsage`（包含 `Complete` 与携带有效输入的 `Partial`）时（压缩 summarizer 与 `aux_model` 不调此路径，见 §6.4）：
    - 更新 `last_input_tokens = usage.input_tokens` 与 `last_cached_input_tokens = usage.cached_input_tokens`；
    - 累加 `total_input_tokens = total_input_tokens.saturating_add(usage.input_tokens.unwrap_or(0))`；
    - 累加 `total_cached_input_tokens = total_cached_input_tokens.saturating_add(usage.cached_input_tokens.unwrap_or(0))`。
  - `last_*` 表示最近一次带有效输入的主响应。后续请求缺少 usage 时，账本保留该值。单次请求的命中证据取自 §8.3 的响应记录。
  - **压缩与上下文基线失效**。`clear_authoritative()` 及 `reseed_after_compaction()` 沿用原有上下文估算，保留两个 `total_*` 和两个 `last_*`。压缩 summarizer 的用量单独记日志，下一次主响应更新账本。
  - **同会话 `/rewind`**。`run_rewind` 用 `TokenLedger::reseeded_for_items` 为保留的历史重算上下文基线。在准备 rewind 事务时，从当前 actor 的账本复制 `total_input_tokens` 和 `total_cached_input_tokens`，将 `last_input_tokens` 和 `last_cached_input_tokens` 置为 `None`。累计值代表真实发生的主请求消费；最近一轮在新历史上收到主响应后重新显示。`prepare_rewind` 把该账本、原有两条缓存血统及新的 `history_epoch` 一并写入暂存 `SessionMeta`，提交后才发布到内存；回滚保留原来的账本和血统。重开后从同一已提交侧车恢复，下一次主响应只累加一次。
  - **新会话 `/fork`**。新会话的两个 `total_*` 初始化为 0，两个 `last_*` 初始化为 `None`。缓存血统按 §6.5 继承，累计用量从该 fork 自己的首个主请求起算。

### 8.3 回合日志、事件、UI、Headless 与 ACP 透出
1. **结构化回合日志（`crates/shell/src/session/turn.rs`）**：
   - 每次主采样提交成功后，以 sampler 的 `request_id` 发一条 `target = "tandrio::prompt_cache"`、`kind = "main"` 的完成记录。直接取本次响应的可选 `TokenUsage`，即使整份 usage 缺失也发记录。压缩按各自 `request_id` 记录 `kind = "compaction"`。
   - 记录 `session_id`、`model`、`backend`、`prompt_cache_key`、`input_tokens`、`cached_input_tokens`、`cache_hit_percent` 与 `cache_creation_input_tokens`。缺失数值省略，真实零记为 0。普通归一化 key 可用于跨请求比较；在发出 tracing 事件前用实际端点的凭据做值脱敏，命中凭据时输出 `<redacted>`。在该 target 下对这个字符串字段和指定的数值统计放行，其余敏感字段沿用现有脱敏规则。独立 CLI 的 TUI 和 Headless 均可用 `RUST_LOG=tandrio::prompt_cache=info` 将记录写到 stderr。
2. **`SessionEvent::Usage` 扩展（`crates/shell/src/session/events.rs`）**：
   - 将 `SessionEvent::Usage` 扩展为同时携带上下文占用与缓存命中统计：
     ```rust
     Usage {
         used_tokens: u64,
         last_input_tokens: Option<u64>,
         last_cached_input_tokens: Option<u64>,
         total_input_tokens: u64,
         total_cached_input_tokens: u64,
     }
     ```
   - 同步更新 `crates/shell/src/session/actor.rs`（包括 restore/resume 时从 `.meta.json` 恢复发射 usage 事件）、`crates/shell/src/session/turn.rs` 与 `event_payload_bytes`（注：新增定长标量字段不增加堆内存，只需保持事件构造与模式匹配同步）。
3. **TUI `/status` 面板（`crates/tandrio/src/session_ui/{runtime,mod,overlay_build}.rs`）**：
   - `StatusSnapshot` 记录最近一轮与会话累计 `input_tokens` / `cached_input_tokens` 以及当前 `prompt_cache` 状态；
   - `status_overlay_from` 新增 `"cache"` 展示行：
     - 有命中/输入统计时：`last <cached>/<input> (<pct>%) · total <cached>/<input> (<pct>%)`（复用已有 `fmt_tokens` 格式化）；
     - `/rewind` 后已有累计值且 `last_*` 为空时显示 `last —` 及原累计值；尚无用量时显示 `—`，当前配置关闭时显示 `off`。
4. **Headless 模式（`crates/tandrio/src/headless.rs`）**：
   - 保持 `stdout` 仅输出最终响应文本的契约不变；
   - 通过现有 `on_event` 回调（`run_headless_with_event_observer`）暴露包含缓存命中字段的 `SessionEvent::Usage`，并在 `tracing` 日志中可查；同时在 `headless.rs` 可按需向 `stderr` 输出诊断或保持静默——**设计决定**：不在默认 headless `stderr` 新增未请求的噪声行，通过结构化 `tracing`（`RUST_LOG`）与 `SessionEvent::Usage` 观察器提供完整可观测性，以免破坏现有 headless 输出测试。
5. **ACP（`crates/acp/src/observability.rs`）**：
   - **设计决定**：在 `SessionObservability` 中更新并保留最近一轮与累计 `cached_input_tokens` 供内部可观测快照查询；暂不修改 ACP 协议线上的 `UsageUpdate` 载荷或 `NegotiatedExtensions`（`version: 1`）能力表，避免无需求依据的协议字段变更（D7/§8.6 的可观测要求已由 `.meta.json`、`tracing`、`SessionEvent::Usage` 与 `/status` 完整覆盖）。

---

## 9. 验收标准与测试矩阵（对应需求 §8）

录制 wiremock 的 HTTP 请求以核对字段、头和请求次数。真实服务商验收按 `session_id`、`kind = "main"` 和唯一 `request_id` 读取该请求自身的用量。每次追加一个短问题，并等待该次完成记录，分别标为 pre1、pre2、pre3、post1、post2。侧车仅用于核对累计值。缺少当前请求的记录或必需读数，将该项标为待验。

| 验收项 | 场景与通过条件 |
| --- | --- |
| §8.1 长会话真实命中 | 在支持缓存的真实 provider 上固定路由、工具表和系统提示，使可缓存前缀超过该模型最低长度，在 TTL 内连续跑至少三轮；保存每轮服务端返回的 `input_tokens` 与 `cached_input_tokens`，pre2 和 pre3 各自的 `cached_input_tokens` 都须大于零。另验 pre2 命中、pre3 缺 usage 时，pre3 仍待验。流解析测试另验 Responses 的 `input_tokens_details.cached_tokens`、Chat Completions 的 `prompt_tokens_details.cached_tokens` 及兼容字段、Messages 的 `cache_read_input_tokens`。 |
| §8.2 稳定 key、归一化与历史 fork | 同会话同模型多轮使用相同 key，自动 key 随模型变化，相同显式 pinned key 跨模型保持一致。测试空白、恰好 64 字节、超长、内部空格、中文和控制字符。用户 `/fork`、`fork_turns=all` 在相同路由上与父请求 body key 相同，xAI header 仍使用各自独立的 session id。 |
| §8.2 兄弟共享、切换与重开 | 两个同父同角色的 `fork_turns=none` 子会话走 **A → B → A**。A 开启共享，两个 key 相同；B 关闭共享但支持 body key，两个 key 均发出且不同；重开后切回 A，两者都恢复最初的 key。不同角色在 A 上也应不同。检查候选在首次符合条件的主请求之前仅存在于内存；压缩、侧路及下级 fork 均不会提前消费它。另验首次用普通模型后被 LRU 驱逐的兄弟在同进程恢复后切到 A，与常驻兄弟使用同一 key；进程重启后未提升候选为空。在 B 上创建历史 fork，分别验证其 B 上普通血统和切回 A 后的共享血统。 |
| §8.3 压缩身份与实际重新命中 | 集成测试核对压缩前、`compact_full_replace` summarizer 和压缩后的请求沿用同一个 key，启用的 session header 也稳定。**真实 provider 验收**：在已观测到命中的长会话中执行一次压缩，确保压缩后两轮共有的可缓存前缀仍超过最低长度；在同一模型、工具表和 TTL 内追加两轮，按不同的 `request_id` 分别保存 post1 和 post2 的主响应 usage。压缩后第一轮允许 miss；第二轮要求 `cached_input_tokens > 0`。缺少服务端 usage 时该项仍待验收。 |
| §8.4 默认能力与端点覆盖 | 验证 §5.3 的 OpenAI、三类 Azure host、xAI、OpenRouter 和未知端点规则，包含 `evilopenai.azure.com` 反例。分别经 CLI 和环境变量将 xAI Chat 路由的 URL 改为普通网关，首个请求应省略推断得到的 key 和 `x-grok-conv-id`；反向覆盖应恢复 xAI 默认值。分别经 `--api` 与 ACP 覆盖将支持断点且配置 `12h` 的 Responses 路由改为支持断点的 Chat，最终配置应报错。显式能力覆写随配置保留。 |
| §8.4 提交与请求头 | 在 native 端点绑定与主请求或压缩提交之间，将 A 切为关闭缓存的 B。已绑定 A 的请求只抵达 A，新绑定 B 的请求省略缓存字段和自动头。令自动头与认证、JSON 或自定义头同名，检查最终 HTTP 报文中该头只有一个且值正确。 |
| §8.4 跨源重定向 | 带 body key 的请求遇到跨源 307，或带自动会话头的请求遇到跨源 303 时，在原端点结束。同源跳转和未发送上述缓存标识的请求保留既有重定向行为。 |
| §8.4 总开关热重载 | 只打开 `/model` 重载目录，从开切到关并切回。对同一常驻子代理重复发起请求，核对新主请求和辅助请求使用热重载后的总开关，局部关闭保持生效。`/status` 反映当前实际路由，已绑定的请求各自保留原策略。 |
| §8.4 全局总开关与子代理冷恢复 | 在开启缓存时创建使用具名 provider 的子代理并保存快照，仅把顶层改为 `prompt_cache = false`，重启、恢复并发送首个请求。即使局部显式为真、provider 指纹未变，也应省略该后端的 body key、自动 session header 和全部断点。分别覆盖 xAI 路由、带 options 的 OpenAI 路由和 Messages 路由，并用缺少新字段的旧快照重复恢复。 |
| §8.4 Messages 侧路 | 自动标题（仅显式且可用的 `small_model`，未配置时跳过、不回退主路由）和 Auto 审批（覆盖显式 `small_model` 及回退主路由）各自通过实际的 `AuxModelRouter` 与 `OneShotSampler` 发送：全局关闭时，即使所选路由局部开启，实际 HTTP body 也没有 `cache_control`；全局开启时，选择局部关闭的路由仍省略断点，选择已启用的 Messages 路由则带基础断点。三种情况均无会话 key、会话头或 OpenAI options，主会话用量和候选保持原值。400 时只发送一次。 |
| §8.4 TTL 与显式模式 | 对 §5.4 判定表做表驱动测试，同时断言配置解析和编码结果。仅配 `30m` 在支持的两个后端均发 `implicit/30m`；仅配 `12h` 在支持的 Responses 发 `implicit/12h`，在支持断点的 Chat 报错。能力关闭时仅配 TTL 静默忽略、配置 `explicit` 报错。mode 和 TTL 均缺省时省略 options；仅配 mode 时 TTL 为 `30m`。 |
| §8.4 Messages 拒收降级 | 当前基础断点收到匹配的 400 后，第二个请求直接移除所有断点。若成功，同 generation 下一请求直接发无断点 body；若仍失败则不锁存。用含 `ttl` / `scope` 的测试输入覆盖“去选项成功”和“去选项仍被拒，再去断点成功”；纯兼容降级序列最多发送三次。`400 → 200 → SSE 错误或取消` 后下一请求仍用原格式；`400 → 503 → 200` 的最后两次使用同一已降级格式，流成功完成后下一请求继承该格式。另验无关 400 和旧 generation 的迟到结果。 |
| §8.5 编码后的正文与标记 | 用生产编码器编码同一组系统指令、工具、用户消息和连续两项工具输出，分别让末项为纯文本和多模态。Responses 始终保留同一个顶层 `instructions` 字符串；显式模式只在目标消息的 `content` 和最后一个 `function_call_output.output` 的合格块打点。核对 `call_id`、块序、文本、图片均一致。Chat 单独核对指令段、用户消息和工具结果组的末尾标记。`implicit` 和 `explicit + none` 均不产生显式标记。比较开关两侧的角色、工具声明、系统指令及历史正文，允许协议要求的块包装与断点元数据。将首轮长前缀后追加至少五组独立工具结果，再让 fork 改写后缀，验证三次编码的共同前缀中仍有相同的早期标记。 |
| §8.6 用量、rewind 与恢复 | 已有共享血统的会话产生已知用量后执行 `/rewind`、重开并发送一个主请求。核对提交后的侧车和恢复事件：两条血统与累计值保留，两个 `last_*` 为空；下一请求使用预期 key，更新最近值并只累加这一次用量。另验普通血统、回滚恢复原状态、`/fork` 从零累计、压缩与侧路不记入账本。检查 `SessionEvent::Usage`、headless 观察器、`/status`、ACP 内部快照及 `tracing` 字段。 |
| §8.6 缓存写入量与日志脱敏 | 对三种后端分别输入写入量缺失、零和正数，核对本次日志及输入总数。开启目标日志后可按普通 key 关联两次请求，key 与实际凭据重合时被遮蔽，自定义认证头和其他 target 的敏感字段同样脱敏。 |

---

## 10. 留给实现规划阶段决定的细节（What's Left to the Builder）

以下实现细节由后续 implementation plan（`writing-plans`）按各 crate 既有约定敲定：
1. `crates/protocol` 中 `PromptCachePolicy` / `PromptCacheWireOptions` / `OpenAiPromptCacheOptions` / `normalize_prompt_cache_key` 的精确类型与模块划分；
2. `crates/shell/src/subagents/` 与 `crates/shell/src/session/` 中如何在不违反锁序与预算预留规则（`ContentBudget`）的前提下，将 `task_sibling_candidate`、parent effective lineage 与 `SamplerHandle` / `ChatStateHandle` 衔接；
3. `crates/sampler/src/actor.rs` 中如何在 `SamplerCommand` 或已有共享状态里记录 §7.4 的成功降级格式与 generation；
4. `crates/tandrio/src/config.rs` 中配置类型的组织与单元测试拆分；现有 CLI/环境变量对端点的覆盖必须执行 §5.4 的最终解析；
5. 具体分步提交计划与每个 crate 的定向测试指令（遵循 `.agents/skills/rust-dev/SKILL.md` 资源预算与 `--offline` 约束）。
