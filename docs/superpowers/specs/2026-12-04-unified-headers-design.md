# 统一请求头与默认 User-Agent 设计

日期：2026-12-04　基线：`main`（`fc281801`，已含 `codex/prompt-cache-affinity`）
参考实现：`oh-my-pi`（`packages/coding-agent/src/config/resolve-config-value.ts`、`packages/ai/src/providers/inference-headers.ts`、`packages/utils/src/dirs.ts`）

## 1. 目标

1. 用单一的 `headers` 表取代 `extra_headers` + `env_http_headers`，支持 Provider 级与 Model 级，Model 级覆盖 Provider 级。
2. 每个 header 值支持三种写法：字面量、环境变量名、`!shell命令` 输出；空值省略该头。
3. 三个采样后端及模型发现请求默认发送 `User-Agent: tandrio/<version>`。请求中已有任意大小写的 `User-Agent` 时保留其值。

## 2. 决策

| 项 | 决定 |
| --- | --- |
| 旧字段 | 用 `headers` 直接替换 `extra_headers` / `env_http_headers`。读入原始配置时，每处出现的旧键各产生一条迁移告警，包括顶层隐式 Provider 与具名 Provider。告警生成独立于 Provider 是否合成、通过校验或被选中。旧键值一律忽略。 |
| 值解析 | 对齐 OMP 的单值规则。以 `!` 开头时执行命令，否则取同名且非空的环境变量值，变量缺失或为空时回退到原始字面量。只有最终为空的值才省略。 |
| 信任边界 | 只有来自受信任本地配置的头使用 `HeaderValues::Config`。ACP 动态端点覆盖使用默认的 `HeaderValues::Literal`，非空值原样发送。ACP 的授权等价比较和发现绑定检查都必须包含该模式。 |
| UA 优先级 | 三个后端（responses / chat_completions / messages）及 `/models` 发现请求统一在请求头组装完成后按缺省补值。 |
| 开发分支 | 待用户在执行前指定（建议在 `main` 上新开分支）。 |

## 3. 配置语法

```toml
headers = { "X-Tenant" = "acme" }              # 顶层（隐式 default provider）

[[providers]]
id = "relay"
headers = { "User-Agent" = "my-harness/2.0", "X-Token" = "RELAY_TOKEN", "X-Dyn" = "!pass show relay" }

[[providers.models]]
id = "gpt-x"
headers = { "X-Tenant" = "model-level-wins" }  # 覆盖 provider 同名头（大小写不敏感）
```

`[[models]]`（隐式 provider 的模型表）同样支持 `headers`。

迁移 `env_http_headers` 时，将环境变量名作为新表的值并保证变量已设置且非空。比如 `Authorization = "RELAY_TOKEN"` 在变量缺失或为空时会发送字面量 `RELAY_TOKEN`，按同名覆盖规则替换生成的鉴权头。显式空字符串或未求得值的命令头会被省略，此时保留生成的鉴权头。

## 4. 合并与请求期顺序

1. 配置合并按 `provider.headers` → `model.headers` 进行。同名以 ASCII 大小写不敏感比较，后者覆盖前者并保留后者的拼写。同一张表内仅大小写不同的重复键按 `BTreeMap` 键序取最后一个。先合并原始值再解析，模型级覆盖项求值为空时省略该配置头。
2. 启动、切换模型、重载目录后的路由、`[small_model]` 与子代理冷恢复统一使用此合并规则。冷恢复沿用目录对模型 ID 的修剪、最后一个有效同名定义优先以及合成模型的规则，从已验证的本地配置恢复原始头。顶层旧键仍参与已有配置源指纹的计算，仅用于校验历史快照引用。
3. 请求头按以下顺序组装。先应用鉴权，再应用解析后的配置头，再按缺省填入适用的提示缓存会话头，最后用 `HeaderMap::entry(USER_AGENT).or_insert(...)` 补默认 UA。已有配置 UA 或名为 `User-Agent` 的提示缓存会话头保留其值。
4. 每次逻辑采样、一次性请求、模型发现各解析一次，采样重试复用同一批值。配置加载期只校验头名，未选择和未发起请求的路由保持未求值。配置型发现沿用 `models_url` 的来源与显式继承规则，禁止继承时只补默认 UA，跳过配置头求值。ACP 标准发现按 `Literal` 处理并沿用禁止重定向的规则。
5. 实际携带环境变量或命令求值结果的请求只允许同来源重定向，适用于流式采样、一次性请求和配置型模型发现。请求起点仍按现有端点与 `models_url` 继承规则选择。带动态头的一次性请求需要具备同来源重定向控制的 `SamplingHttpClient`，否则发请求前返回配置错误。

## 5. 命令求值（`!cmd`）

- 命令文本为 `value[1..].trim()`。Unix 上用 `/bin/sh -c` 在进程当前目录执行，stdin 为空，stderr 丢弃。每次执行最多 10 秒，超时终止进程组并回收直接子进程。其他平台将命令视为失败。
- 进程内共享执行任务按命令文本和缓存代次合并并发求值。单个请求取消或到达 deadline 只结束自己的等待，执行任务继续为其他请求或后续缓存提供结果，仍受 10 秒上限约束。执行任务被运行时丢弃时清理进程组。
- 成功且 `stdout.trim()` 非空时缓存该值。失败、超时或输出为空时省略该头，记录 30 秒失败退避。日志只记录失败类别。
- `/model` 成功替换路由目录后清空缓存与退避。现有 `/reload` 重载 agents、roles 和 skills，完成且无资源错误时也清空头命令缓存，Provider 配置仍由 `/model` 刷新。`/settings`、ACP Provider 枚举以及失败或部分失败的重载保留当前缓存。
- 失效推进缓存代次。旧执行可向已经等待它的请求返回结果，发布到缓存的结果和退避只属于当前代次。新请求使用新代次。
- 解析值含非法字符时，流式采样和一次性请求以脱敏的 `SamplingError::Config` 结束，无 HTTP 请求或重试。模型发现沿用原有失败语义，配置型发现回退到原有模型窗口与能力，ACP 标准发现返回校验失败。

## 6. 脱敏

1. 将实际应用的配置头值加入本次请求的 `EndpointRedactor`。对外发布流式终止错误、重试原因和一次性请求错误前执行脱敏。模型发现只发布脱敏或固定文案。
2. 带非空原始头值的 `Config` 路由可能在以后解析出凭据。只要这类路由设置了 `prompt_cache_key` 或 `prompt_cache_session_header`，落盘时就省略整组提示缓存覆盖配置，冷恢复按已验证的配置源重建。其他路由沿用现有 endpoint 凭据比对。快照生成和配置加载均保持惰性，命令仅在请求边界执行。

## 7. 非目标

不改变 `query_params`、`api_key` / `api_key_env` 的语义；不为 ACP 覆盖提供动态取值；不做 header 值的磁盘持久化（沿用现有“快照不含秘密、冷恢复回读配置”）。
