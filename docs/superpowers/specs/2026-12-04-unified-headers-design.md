# 统一请求头与默认 User-Agent 设计

日期：2026-12-04（2026-12-12 修订拍板）　基线：`main`（`fc281801`，已含 `codex/prompt-cache-affinity`）
参考实现：`pi`（`packages/coding-agent/src/core/resolve-config-value.ts`）、`oh-my-pi`（`packages/coding-agent/src/config/resolve-config-value.ts`、`packages/ai/src/providers/inference-headers.ts`）

## 1. 目标

1. 用单一的 `headers` 表取代 `extra_headers` + `env_http_headers`（保留短兼容期），支持 Provider 级与 Model 级，Model 级覆盖 Provider 级。
2. 每个 header 值支持三种写法：字面量、`!shell命令` 输出、`$NAME` / `${NAME}` 环境变量模板（`$$` / `$!` 转义）；空值或缺失/空环境变量省略该头（模型级空值表现为删除父级同名头）。
3. 三个采样后端及模型发现请求在请求组装阶段默认发送 `User-Agent: tandrio/<version>`。请求中已有任意大小写的 `User-Agent` 时保留其值；默认 UA 有意不可抑制。

## 2. 决策

| 项 | 决定 |
| --- | --- |
| 旧字段 | 保留短兼容期。读入原始配置时，每处出现的旧键 `extra_headers` / `env_http_headers` 各产生一条迁移告警，包括顶层隐式 Provider 与具名 Provider，且告警生成独立于 Provider 是否合成、通过校验或被选中。旧键作为低优先级层合并到 `headers` 之下：`extra_headers`（值转义为模板字面量）→ `env_http_headers`（转为 `${VAR}` 缺失跳过语义）→ `headers`。告警出口：headless 输出到 `stderr`；TUI 启动、`/model`、`/settings` 对同一告警文本在会话内去重；ACP 经 `CredentialState.warnings` 透传。 |
| 值解析 | 采用 `pi` 式显式模板规则。以 `!` 开头执行命令；其余按 `$NAME` / `${NAME}` 模板展开（`NAME` 匹配 `[A-Za-z_][A-Za-z0-9_]*`），`$$` 转义为 `$`，`$!` 转义为 `!`。裸字符串永远是字面量（不再用裸名查找环境变量）。任一引用的环境变量缺失或为空时省略该头（不发送变量名文本，不覆盖已生成的鉴权头）。 |
| 鉴权与受保护头 | 配置头可覆盖鉴权头（`Authorization`、`x-api-key`）。HTTP 传输/帧头与 `Content-Type` 为受保护集合（`content-type`、`host`、`content-length`、`transfer-encoding`、`connection`、`te`、`trailer`、`upgrade`、`expect`、`proxy-connection`、`proxy-authorization`），配置加载期拒绝，请求组装期防御性拒绝。Tandrio 不自动注入 `anthropic-version` / `anthropic-beta`，暂不做合并规则。 |
| 信任边界 | 只有来自受信任本地配置的头使用 `HeaderValues::Config`。ACP 动态端点覆盖使用默认的 `HeaderValues::Literal`，非空值原样发送。ACP 的授权等价比较和发现绑定检查都必须包含该模式。 |
| UA 优先级 | 三个后端（responses / chat_completions / messages）及 `/models` 发现请求使用内置默认客户端上的默认 `User-Agent: tandrio/<version>`（以及 `discover_standard_models` 客户端上的默认 UA）。请求中已有任意大小写的配置 `User-Agent` 或提示缓存会话头 `User-Agent` 时保留其值；调用方显式传入的自建 `reqwest::Client` 保留其自身默认 UA。默认 UA 不可通过 `User-Agent = ""` 抑制。 |
| 开发分支 | 已基于 `main` 开发，按本修订增量更新 spec、代码与验收测试。 |

## 3. 配置语法

```toml
headers = { "X-Tenant" = "acme", "X-Literal-Bang" = "$!not-a-cmd", "X-Dollar" = "$$100" }  # 顶层（隐式 default provider）

[[providers]]
id = "relay"
headers = { "User-Agent" = "my-harness/2.0", "Authorization" = "Bearer $RELAY_TOKEN", "X-Token" = "${RELAY_TOKEN}", "X-Dyn" = "!pass show relay" }

[[providers.models]]
id = "gpt-x"
headers = { "X-Tenant" = "" }  # 删除 Semantics：空字符串删除 provider 级同名头（大小写不敏感）
```

- `[[models]]`（隐式 provider 的模型表）同样支持 `headers`。
- `[small_model]` 只接受 `provider` 和 `model` 两个引用键，不单独定义 `headers`，直接复用所引用 provider 与 model 合并后的请求头及 `HeaderValues::Config` 模式。
- **空值删除语义**：模型级显式 `""` 表示删除 provider 级同名头；模型级引用的 `$VAR` 缺失/为空，或 `!cmd` 失败/超时/输出为空时，同样省略该头（不会静默回退发送 provider 级同名头）。
- 迁移 `env_http_headers` 时，将原变量名改写为 `$NAME` 或 `${NAME}`（如 `Authorization = "Bearer $RELAY_TOKEN"` 或 `"$RELAY_TOKEN"`）。当变量缺失或为空时，该头被省略并保留生成的鉴权头，不再把变量名当成字面量发送。

## 4. 合并与请求期顺序

1. 兼容层与配置合并按 `extra_headers` → `env_http_headers` → `provider.headers` → `model.headers` 进行。同名以 ASCII 大小写不敏感比较，后者覆盖前者并保留后者的拼写。同一张表内禁止仅大小写不同的重复键，发现即报配置错误（`ConfigError::BadHeader`）。先合并原始值再在请求边界解析，模型级覆盖项为 `""` 或求值为空时省略该配置头。
2. 启动、切换模型、重载目录后的路由、`[small_model]` 与子代理冷恢复统一使用此合并规则。冷恢复沿用目录对模型 ID 的修剪、最后一个有效同名定义优先以及合成模型的规则，从已验证的本地配置（含兼容层旧键）恢复原始头。顶层 `headers`、`extra_headers`、`env_http_headers` 仍参与已有配置源指纹的计算。
3. 请求头按以下顺序组装：先应用鉴权，再应用解析后的配置头（拒绝任何受保护头），再按缺省填入适用的提示缓存会话头；最终未包含 `User-Agent` 时由默认客户端（`default_sampling_client` / `discover_standard_models`）发送 `tandrio/<version>`（调用方传入的自定义 `reqwest::Client` 保留其自身默认 UA）。已有配置 UA 或名为 `User-Agent` 的提示缓存会话头保留其值；配置 UA 为 `""`、变量缺失或 `!cmd` 失败省略时，回退默认 UA。
4. 每次逻辑采样、一次性请求、模型发现各解析一次，采样重试复用同一批值（发生 401 命令失效重试时按 §5 重新求值一次）。配置加载期校验头名、受保护头与同表大小写重复键；未选择和未发起请求的路由保持未求值。多条 `!cmd` 并行求值，总等待受单条 10 秒上限约束。
5. `/model` 选择器只读本地配置文件，不触发远程 `/models` 发现或 `!cmd`。配置型发现沿用 `models_url` 的来源与显式继承规则，禁止继承时只补默认 UA，跳过配置头求值。ACP 标准发现按 `Literal` 处理、补默认 UA 并沿用禁止重定向的规则。
6. 实际携带动态展开值（`$NAME`/`${NAME}`/`!cmd`）或字面量敏感头（如 `Authorization`、`Proxy-Authorization`、`x-api-key`、`Cookie`、`Set-Cookie` 或头名含 `token`/`secret`/`key`/`auth`/`private`/`credential`/`password`）的请求只允许同来源重定向，适用于流式采样、一次性请求和配置型模型发现。请求起点仍按现有端点与 `models_url` 继承规则选择。需同来源保护的一次性请求必须具备同来源重定向控制的 `SamplingHttpClient`，否则发请求前返回配置错误。

## 5. 命令求值（`!cmd`）

- 命令文本为 `value[1..].trim()`。Unix 上用 `/bin/sh -c` 在关联工作区根目录（`command_cwd`；无工作区时回退进程当前目录）执行，执行前检查目录存在且可访问，stdin 为空，stderr 丢弃。每次执行最多 10 秒，超时终止进程组并回收直接子进程，stdout 上限 64 KiB。
- 非 Unix 平台在配置加载期对包含 `!cmd` 的路由发出平台不支持告警，运行时按 `unsupported_platform` 省略。
- 进程内共享执行任务按 `(command_cwd, cmd_text)` 和缓存代次合并并发求值，跨工作区隔离缓存结果。单个请求取消或到达 deadline 只结束自己的等待，执行任务继续为其他请求或后续缓存提供结果，仍受 10 秒上限约束。执行任务被运行时丢弃时清理进程组。
- 成功且 `stdout.trim()` 非空时缓存该值。失败、超时、目录不可访问或输出为空时省略该头，记录 30 秒失败退避。日志只记录失败类别，不记录命令文本或输出。
- **401 失效与单次重试**：携带 `!cmd` 结果（或尝试了 `!cmd`）的流式采样 / 一次性请求收到 HTTP `401` 时，按本次请求用到的命令键集合失效对应缓存条目和退避，并在当前逻辑请求内重新求值所有请求头后最多重试 1 次（不消耗普通瞬态重试次数）；重试仍返回 `401` 时按 `FatalAuth` 结束。
- `/model` 成功替换路由目录后清空全量命令缓存与退避。现有 `/reload` 重载 agents、roles 和 skills，完成且无资源错误时也清空全量命令缓存，Provider 配置仍由 `/model` 刷新。`/settings`、ACP Provider 枚举以及失败或部分失败的重载保留当前缓存。
- 失效推进代次（全局或按命令键）。旧执行可向已经等待它的请求返回结果，发布到缓存的结果和退避只属于当前代次。新请求使用新代次。
- 解析值含非法字符时，流式采样和一次性请求以脱敏的 `SamplingError::Config` 结束，无 HTTP 请求或重试。模型发现沿用原有失败语义，配置型发现回退到原有模型窗口与能力，ACP 标准发现返回校验失败。

## 6. 脱敏

1. `ErrorRedactor` 仅收录**动态展开的配置头值**（`$NAME`/`${NAME}`/`!cmd` 的非空输出）以及**敏感头名**对应的字面量头值，避免 `X-Tenant = "acme"` 或 `"1"` 等普通非敏感头误伤正常错误文本。自动剥离 `Bearer` / `Basic` 凭据并覆盖 URL 编码与多层 JSON 转义匹配。对外发布流式终止错误、重试原因和一次性请求错误前执行脱敏；模型发现只发布脱敏或固定文案；`SamplerConfig`、`EndpointUpdate`、`ResolvedRequestHeaders`、`ErrorRedactor` 的 `Debug` 实现均不输出原始头值。
2. 带非空原始头值的 `Config` 路由可能在以后解析出凭据。只要这类路由设置了 `prompt_cache_key` 或 `prompt_cache_session_header`，落盘时就省略整组提示缓存覆盖配置，冷恢复按已验证的配置源重建。其他路由沿用现有 endpoint 凭据比对。快照生成和配置加载均保持惰性，命令仅在请求边界执行。
3. 配置指纹以未展开的原始 TOML 定义文本（含原始 `headers` / `extra_headers` / `env_http_headers` 键值）计算单向 SHA-256，不落盘原始头值。

## 7. 非目标

不改变 `query_params`、`api_key` / `api_key_env` 的语义；不为 ACP 覆盖提供动态取值；不做 header 值的磁盘持久化（沿用现有“快照不含秘密、冷恢复回读配置”）；暂不做 `anthropic-beta` 自动合并。

## 8. 验收标准

1. **值解析与转义**：裸字符串按字面量发送；`$NAME` / `${NAME}` 展开非空环境变量，支持 `Bearer $TOKEN` 拼接；任一变量缺失或为空时整条省略（不发送变量名文本，不覆盖生成的鉴权头）；`$$` → `$`、`$!` → `!`；`!cmd` 裁剪前后空白并用 `/bin/sh -c` 执行，多命令并行求值。
2. **受保护头与鉴权覆盖**：允许覆盖 `Authorization` / `x-api-key`；配置 `Content-Type`、`Host` 等受保护头在加载期报 `ConfigError::BadHeader`，请求组装期防御性拒绝。
3. **合并与校验**：`extra_headers` → `env_http_headers` → `provider.headers` → `model.headers` 逐层大小写不敏感覆盖并采用高优先级拼写；同表大小写重复键报 `ConfigError::BadHeader`；模型级 `""` 或空求值删除 provider 级同名头；`[small_model]` 复用引用路由的合并头；冷恢复与目录合并一致。
4. **旧字段兼容与告警**：`extra_headers` / `env_http_headers` 作为低优先级层生效并各产生 1 条迁移告警；headless 输出到 `stderr`，TUI 在同一会话内对重复告警去重，ACP 通过 `CredentialState.warnings` 透传。
5. **命令缓存、`cwd` 与 401 失效**：命令在工作区 `command_cwd` 执行并校验目录存在性；缓存按 `(command_cwd, cmd_text)` 隔离；携带命令头的请求遇 401 时精确失效对应命令键、重新求值并重发 1 次（二次 401 走 `FatalAuth`）；`/model` 成功与 `/reload` 无错完成清全量缓存。
6. **重定向、脱敏与默认 UA**：动态头及字面量敏感头强制同来源重定向；普通非敏感字面量头（如 `X-Tenant = "acme"`）不误伤正常错误文本；动态头与敏感头值完整脱敏；内置默认采样与标准发现客户端未配置 UA 时补发 `tandrio/<version>`，配置 `""` 仍发送默认 UA，调用方自建 `reqwest::Client` 保留其自身默认 UA。
