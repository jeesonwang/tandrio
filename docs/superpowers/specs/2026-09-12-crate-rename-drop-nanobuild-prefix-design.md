# 库 crate 去掉 nanobuild 前缀

日期：2026-09-12  
状态：待审核

范围：8 个库 crate 的目录名、Cargo package 名、Rust `use` 路径；MCP 测试 fixture 二进制名及其查找环境变量；`README.md` / `README.zh-CN.md`；尚未落地且之后还要执行的 spec / plan 中的 crate 引用。  
不取代任何既有功能规格。产品名、CLI、用户配置前缀仍是 nanobuild。

## 背景

`crates/` 下库 crate 的目录、package 名和 Rust 标识符都带 `nanobuild-` / `nanobuild_` 前缀。以后如果仓库或产品改名，这些内部包名会被迫整树替换。目录名只是其中一层；真正绑死的是 `name = "nanobuild-types"` 和 `use nanobuild_types`。

这些包不发布到 crates.io，workspace 内没有短名冲突。二进制 crate `nanobuild` 是用户可见入口，这次保持不动。

## 目标

1. 8 个库 crate 的目录、package、`use` 路径去掉 `nanobuild-` / `nanobuild_`，职责段原样保留。
2. 二进制 crate 仍叫 `nanobuild`，目录仍是 `crates/nanobuild`，`use nanobuild::` 不变。
3. MCP 测试 fixture 二进制和环境变量去掉产品前缀。
4. 当前 README 与未落地 spec / plan 中的 crate 路径、`-p` 包名、`use` 示例与代码一致。
5. 纯改名：不改 API、依赖图、feature、运行时行为。

## 非目标

- 不改 CLI 命令名 `nanobuild`
- 不改用户环境变量 `NANOBUILD_API_KEY`、`NANOBUILD_HOME`、`NANOBUILD_MODEL` 等
- 不改配置目录 `~/.nanobuild`、`$NANOBUILD_HOME`
- 不改 `nanobuild_user_dir()` 以及 shell dump 过滤前缀 `NANOBUILD_`
- 不改测试里模拟用户 MCP HTTP 配置的动态环境变量名（`NANOBUILD_MCP_HTTP_*`）
- 不把内部 crate 收进 `[workspace.dependencies]`
- 不调整 crate 边界、不改 `publish` 策略、不发布到 crates.io
- 不改已实现 / 已落地的历史 spec 和 plan

## 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 改名深度 | 目录 + package + Rust `use` | 只改目录的话，以后改名仍要动所有 `use` |
| 新名字 | 去掉前缀，职责段不变（`types`、`shell`…） | 与现有职责对应；不另发明一套名字 |
| 二进制 crate | 保持 `nanobuild` | 用户可见入口；产品改名时再单独处理 |
| 内部依赖写法 | 各 crate 继续写 `path = "../types"` | 这次只做改名，不顺手改 workspace 依赖结构 |
| Fixture 二进制 | `mcp_fixture_server` / `mcp_fixture_fault` | 与 `mcp` crate 绑定，不含产品名 |
| Fixture 环境变量 | `MCP_FIXTURE_SERVER` / `MCP_FIXTURE_FAULT` | 测试专用，去掉 `NANOBUILD_` |
| 历史文档 | 已实现的不动 | 那些是当时快照；未落地 plan 必须能按新路径执行 |
| 搬目录 | `git mv` | 保留文件历史 |

## 命名对照

| 现在（目录 / package / `use`） | 改后 |
| --- | --- |
| `crates/nanobuild-types` / `nanobuild-types` / `nanobuild_types` | `crates/types` / `types` / `types` |
| `crates/nanobuild-sampler` / `nanobuild-sampler` / `nanobuild_sampler` | `crates/sampler` / `sampler` / `sampler` |
| `crates/nanobuild-tools` / `nanobuild-tools` / `nanobuild_tools` | `crates/tools` / `tools` / `tools` |
| `crates/nanobuild-mcp` / `nanobuild-mcp` / `nanobuild_mcp` | `crates/mcp` / `mcp` / `mcp` |
| `crates/nanobuild-skills` / `nanobuild-skills` / `nanobuild_skills` | `crates/skills` / `skills` / `skills` |
| `crates/nanobuild-agent` / `nanobuild-agent` / `nanobuild_agent` | `crates/agent` / `agent` / `agent` |
| `crates/nanobuild-chat` / `nanobuild-chat` / `nanobuild_chat` | `crates/chat` / `chat` / `chat` |
| `crates/nanobuild-shell` / `nanobuild-shell` / `nanobuild_shell` | `crates/shell` / `shell` / `shell` |
| `crates/nanobuild` / `nanobuild` / `nanobuild` | **不变** |

新 package 名不含连字符，因此 Cargo package 名与 Rust crate 标识符相同。

### Fixture

| 现在 | 改后 |
| --- | --- |
| `[[bin]]` `nanobuild_mcp_fixture_server` | `mcp_fixture_server` |
| `[[bin]]` `nanobuild_mcp_fixture_fault` | `mcp_fixture_fault` |
| `NANOBUILD_MCP_FIXTURE_SERVER` | `MCP_FIXTURE_SERVER` |
| `NANOBUILD_MCP_FIXTURE_FAULT` | `MCP_FIXTURE_FAULT` |
| `cargo build -p nanobuild-mcp --bins --features fixture-server` | `cargo build -p mcp --bins --features fixture-server` |
| `CARGO_BIN_EXE_nanobuild_mcp_fixture_server` | `CARGO_BIN_EXE_mcp_fixture_server`（若代码或未落地文档用到） |

`fixture_server_bin()` / `fixture_fault_bin()` 的查找顺序不变：先读新环境变量（路径必须是已存在的文件），否则自动 `cargo build --bins --features fixture-server`，再在 `CARGO_TARGET_DIR` 与 workspace `target/{debug,release}` 下按新二进制名查找。Windows 仍追加 `.exe`。找不到则 panic，提示里的 `-p` 和 bin 名用新名字。

## Cargo 与代码

根 `Cargo.toml` 的 `members` 改成新目录，相对顺序不变：

```
crates/types
crates/sampler
crates/tools
crates/agent
crates/chat
crates/shell
crates/mcp
crates/skills
crates/nanobuild
```

每个库 crate：

- `[package] name` 改为短名
- 内部依赖由 `nanobuild-types = { path = "../nanobuild-types" }` 改为 `types = { path = "../types" }`（其余库 crate 同理）
- `sampler` 的自引用 `nanobuild-sampler = { path = ".", features = ["test-util"] }` 改为 `sampler = { path = ".", features = ["test-util"] }`
- `mcp` 的两个 `[[bin]]` name 按上表改；源文件路径 `src/bin/fixture_server.rs` / `fixture_fault.rs` 不变

二进制 crate `crates/nanobuild/Cargo.toml`：`name` 与 `[[bin]] name = "nanobuild"` 不变；只改对 8 个库 crate 的依赖名和 path。

Rust 源与测试：把 `nanobuild_types`、`nanobuild_sampler`、`nanobuild_tools`、`nanobuild_mcp`、`nanobuild_skills`、`nanobuild_agent`、`nanobuild_chat`、`nanobuild_shell` 作为**完整标识符**替换为短名。禁止子串替换 `nanobuild`，以免误伤：

- `use nanobuild::`（二进制 lib）
- `nanobuild_user_dir`
- 用户环境变量与配置路径
- 产品名散文
- 路径 `crates/nanobuild/`（二进制 crate 目录）

`crates/` 下改完后，下列字符串必须为 0 命中：`nanobuild-types`、`nanobuild-sampler`、`nanobuild-tools`、`nanobuild-mcp`、`nanobuild-skills`、`nanobuild-agent`、`nanobuild-chat`、`nanobuild-shell`，以及对应的 `nanobuild_types` 等 8 个 Rust 标识符、`nanobuild_mcp_fixture_`、`NANOBUILD_MCP_FIXTURE_`。

## 文档

### 必改

`README.md` 与 `README.zh-CN.md`：目录树、依赖列表、mermaid 节点标签、crate 职责表、小节标题 `### crates/nanobuild-types` 等、`cargo test -p nanobuild-shell` 一类命令、fixture 二进制名。产品向的 `NANOBUILD_*`、`~/.nanobuild`、命令 `nanobuild`、`cargo test -p nanobuild`（二进制包）保持原样。

### 未落地 spec / plan

只改同时满足以下条件的文件：

1. spec 状态含「待审核」或「待实现」或「待实施」，或与之对应、仍要执行的 plan
2. 正文出现库 crate 目录、package 名、`use nanobuild_*`、或 `cargo test -p nanobuild-*`（库包）

当前清单（实施时按文件内容再确认，没有旧 crate 名的文件跳过）：

| spec | plan |
| --- | --- |
| `2026-09-08-tui-activity-group-design.md` | `2026-09-08-tui-activity-group.md` |
| `2026-09-10-tui-run-status-diamond-design.md` | `2026-09-10-tui-run-status-diamond.md` |
| `2026-09-11-tui-transcript-chrome-design.md` | `2026-09-11-tui-transcript-chrome.md` |
| `2026-09-11-tui-copy-status-model-design.md` | `2026-09-11-tui-copy-status-model.md` |
| `2026-09-11-tui-session-rename-design.md` | `2026-09-11-tui-session-rename.md` |
| `2026-09-11-tui-file-mentions-design.md` | `2026-09-11-tui-file-mentions.md` |
| `2026-09-11-tui-queue-pane-design.md` | `2026-09-11-tui-queue-pane.md` |

这些文件里：

- `crates/nanobuild-shell/...` → `crates/shell/...`（其它库 crate 同理）
- `crates/nanobuild/...` **不改**（二进制目录）
- `use nanobuild_shell::` → `use shell::`（其它库 crate 同理）
- `cargo test -p nanobuild-shell` → `cargo test -p shell`；`cargo test -p nanobuild` 不改
- 散文里作为产品名的「nanobuild」不改

### 不改

状态为「已实现」「已落地」「首期已实现」的 spec / plan，包括但不限于：MVP、mcp-skills、compaction-full-replace、empty-session-discard、outer-inset、interaction-consistency、user-bar-vpad、resume-picker-polish。

`2026-09-11-tui-mcps-skills-overlay`：backlog 已标明已落地，按历史文档处理。

`2026-08-26-tui-interaction-and-rendering`：虽写「待实施」，会话 TUI 已在树上，按历史文档处理。

## 错误与兼容

这是仓库内一次性改名，没有对旧 package 名的 Cargo alias，也没有旧 fixture 环境变量的回退读取。漏改的 `use` 或 path 由编译失败暴露。本机若仍导出 `NANOBUILD_MCP_FIXTURE_SERVER`，改名后不再被读取；测试默认不依赖该变量，走自动 build。

## 验证

1. `cargo test --workspace --offline` 通过（workspace 内现有测试，不新增行为用例）。
2. 定向：`cargo test -p mcp --test stdio_client --offline` 与 `cargo test -p shell --test extensions_e2e --offline` 通过，且不预设 fixture 环境变量。
3. `crates/` 内旧库 crate 标识符、旧 fixture 名、旧 fixture 环境变量名为 0 命中（见上文列表）。
4. `use nanobuild::`、`NANOBUILD_HOME`、`NANOBUILD_API_KEY`、`nanobuild_user_dir` 仍在。
5. `cargo metadata --offline --format-version 1` 中 8 个库 crate 的 `name` 为短名；二进制包仍为 `nanobuild`。

## 实施顺序

1. `git mv` 8 个库目录
2. 改根 `members`、各 `Cargo.toml` 的 `name` / path / `[[bin]]`；`cargo test` 会改写 `Cargo.lock` 中的 package 名，一并提交
3. 按完整标识符替换 Rust `use` 与限定路径
4. 改 fixture 查找与 panic 文案
5. 改 README 与未落地 spec / plan
6. 跑验证清单
