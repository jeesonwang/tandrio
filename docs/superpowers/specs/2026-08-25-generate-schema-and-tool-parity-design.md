# generate_schema 与 grok-build 工具面对齐

日期：2026-08-25
状态：已确认

## 目标

工具参数 schema 不再手写 `parameters_schema()`，改为与 grok-build 一样由 `generate_schema::<Args>()` 从类型生成。工具 description 与 property description 对齐 grok-build 文案。同时把三项行为对齐：`grep` spawn `rg`、`list_dir` 隐藏点文件并按扩展名汇总、`get_task_output` 多 id wait-all。

## 非目标

- MiniJinja / `description_template` 渲染、参数随机化
- 打包 ripgrep 二进制
- subagent / monitor
- `grep` `output_mode`（schema 省略，固定 content）
- `read_file` PDF/PPTX/图片、`search_replace` 空 `old_string` 建文件
- 改 `docs/superpowers` 历史文档

## Schema

- workspace 依赖 `schemars = "1"`
- `crates/nanobuild-tools/src/schema.rs`：`generate_schema`（draft-07、inline subschema、剥根 `title`/`description`、object 补 `properties`/`required`）和 `IntegerSchema`（`{ "type": "integer" }`，去掉 format/minimum）
- `Tool::Args: DeserializeOwned + Send + JsonSchema`
- 删除 `parameters_schema`；`ToolAdapter::definition` 调用 `generate_schema::<T::Args>()`
- 字段说明用 `#[schemars(description)]`；整数字段 `#[schemars(with = "IntegerSchema")]`
- serde alias / lenient deserialize 只影响解析，不进 schema

## Description 规则

抄 grok-build 结构与语气。模板占位符换成 nanobuild 真名（`timeout`、`background`、`task_ids`、`read_file` 等）。不写 nanobuild 没有的能力（PDF、subagent、Windows Job Object、截断 logfile、`LINE_NUMBER→`）。`read_file` 行号格式写 `LINE_NUMBER|LINE_CONTENT`。`search_replace` 空 `old_string` 仍非法。

## grep

PATH 上的 `rg`（`RG_BIN_PATH` 可覆盖）。找不到：`rg not found; install ripgrep`。

Args：`pattern`、`path`、`glob`、`-B`、`-A`、`-C`、`-i`、`type`、`head_limit`、`multiline`。默认 head_limit 200，上限 2000。超时 20s。`--heading --with-filename --line-number --color=never --max-columns 1000`。deny/ask-preview glob 以 `--glob !pattern` 加在调用方 glob 之后。搜索根被 deny 则 permission denied。不跟随 symlink。模型输出为 rg 风格 + `Found N matching lines`（截断写 `at least`）；不加 `<workspace_result>` XML。

## list_dir

grok-build 当前算法：`WalkBuilder.standard_filters(true)`（隐藏点文件、gitignore、`.git`）。depth-1 seed 后按 10000 字符预算 BFS 展开；装不下的目录 `[N files in subtree: 2 *.rs, 1 *.toml]`（top 3）。输出 `- path/` 树。根超预算用 fallback notice。不跟随目录 symlink。walk 时跳过 `read_guard` 挡住的条目。

## get_task_output

Schema 主字段 `task_ids`（array）；serde 接受 `task_id` 以及字符串/数字/单元素数组。`timeout` 名不变，`timeout_ms` 仍是 alias。正数 wait-all，省略/0 snapshot。上限 300000。最多 20 个 id。空列表报错。未知 id 出现在结果里。无 subagent。单 id 输出保持现有 snapshot 文本；多 id 拼接并带 `n/m tasks completed (wait_all|poll)`。

## 测试与文档

- `generate_schema` 剥根 title/description、保留 `$schema`
- grep 需要本机 `rg`；删除「grep 源码不得 Command::new」断言（list_dir 仍不得 spawn）
- `get_task_output_rejects_multiple_task_ids` 改为 wait-all
- `tool_descriptions_stay_small` 放宽上限
- README 增加 ripgrep 依赖；`docs/superpowers` 历史文档不动
