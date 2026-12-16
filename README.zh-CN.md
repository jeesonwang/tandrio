<div align="center">

# Tandrio

**一个轻量、易于二次开发的 Rust 命令行编码助手。**

[English](README.md) | [简体中文](README.zh-CN.md)

[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Rust 1.88](https://img.shields.io/badge/rust-1.88.0-orange.svg)
![Platform](https://img.shields.io/badge/platform-macOS%20%7C%20Linux-lightgrey.svg)

</div>

Tandrio 可以在你的 git 仓库中读取文件、编辑文件并运行命令。运行 `tandrio` 进入全屏终端界面,或使用 `tandrio -p "..."` 进行无界面的一次性调用(适合脚本和 CI)。支持 Chat Completions、Responses、Messages 三种端点(包括本地模型),以及 MCP、Skills、子代理和 Agent Client Protocol(ACP,可嵌入 Zed 等编辑器)。

[为什么选择 Tandrio](#为什么选择-tandrio) ·
[安装](#安装) ·
[快速开始](#快速开始) ·
[配置](#配置) ·
[文档](#文档) ·
[架构](#架构) ·
[开发](#开发) ·
[参与贡献](#参与贡献) ·
[许可证](#许可证)

## 为什么选择 Tandrio

大多数编码 agent 的功能清单都差不多,真正的差别在于 agent 循环跑起来之后的表现。Tandrio 专注于这一点。

- **不会无限空转。** 模型连续 8 次用完全相同的参数调用同一个工具时,harness 会提示它已经卡住;到 16 次自动终止本回合(空操作命令为 4 次)。不设回合上限也不会失控。
- **不凭记忆改代码。** `edit_file` 会拒绝模型没读过的文件,以及读取后已被修改的文件(包括你在其他窗口里的修改)。整文件覆盖前必须先读完整个文件。读取凭证在 resume 和压缩之后依然有效。
- **模型还在输出,工具就已开始执行。** 内置读工具(`read_file`、`grep`、`list_dir`)的参数一完整就立即执行,不等回复结束。一旦出现其他类型的调用,它及之后的调用都会等完整回复后再执行,保证顺序不乱。如果本次采样被重试,提前执行的结果会被丢弃。同一批次中的读操作并行,同一路径的写入和 `bash` 串行。
- **长会话不失忆。** 压缩时保留最新请求、约 16k token 的近期工作上下文、`AGENTS.md`、运行中的后台任务和最近改动的文件,并且绝不拆开工具调用与其结果。压缩无法缩小上下文时,自动压缩会自行关闭,不会陷入循环。`/rewind` 仍可回到压缩之前的回合。
- **安全重试与恢复。** 只在收到任何输出之前重试,不会出现重复或写到一半的回复。加载会话时自动修复悬空的工具调用;回退操作有事务日志。
- **不打断也能引导。** 回合进行中,可以排队下一条消息,也可以在下一个安全点插入引导,不会取消正在进行的工作。
- **安全的默认值。** 工作区写入边界即使在 `--bypass` 下也有效;文件工具默认拒绝访问 `.env`、密钥和 `.ssh`。MCP 服务器只来自你的个人配置,从不读取仓库里的 `.mcp.json`,也不会继承你的模型 API Key。加载 Skill 只会读取其 `SKILL.md`,从不执行脚本;`allowed-tools`、`hooks` 等 frontmatter 字段也不会授予任何权限。

> [!NOTE]
> 支持 macOS 和 Linux,Windows 不是一等支持目标。

## 安装

**macOS · Linux**

```bash
curl -fsSL https://raw.githubusercontent.com/jeesonwang/tandrio/main/scripts/install/install.sh | sh
```

安装脚本会从 GitHub Releases 下载预编译压缩包（包含 `tandrio`、`tandrio-acp-helper`、`tandrio-acp-workspace`），校验 `SHA256SUMS.txt` 后安装到 `~/.local/bin`（可通过 `--dir <路径>` 或 `TANDRIO_INSTALL_DIR` 覆盖）。

- **指定版本**: `curl -fsSL https://raw.githubusercontent.com/jeesonwang/tandrio/main/scripts/install/install.sh | sh -s -- --version v0.1.0`
- **通过脚本从源码构建**: `curl -fsSL https://raw.githubusercontent.com/jeesonwang/tandrio/main/scripts/install/install.sh | sh -s -- --source`

> [!NOTE]
> Linux 预编译二进制基于 `glibc 2.35+`（Ubuntu 22.04+ / Debian 12+）；Alpine / musl 或更旧发行版请加 `--source`。Windows 用户建议在 WSL2 中运行安装命令。

### 从源码构建

依赖:

- Rust **1.88.0**(由 [`rust-toolchain.toml`](rust-toolchain.toml) 固定,`rustup` 会自动安装;仅源码构建时需要)
- `PATH` 中有 `rg`([ripgrep](https://github.com/BurntSushi/ripgrep)),供 `grep` 工具使用(可用 `RG_BIN_PATH` 覆盖)
- OpenAI 兼容端点或 Anthropic Messages 端点的 API Key(无需认证的本地服务不需要:设置 `auth = "none"`)

```bash
git clone https://github.com/jeesonwang/tandrio.git
cd tandrio
cargo install --path crates/tandrio
```

在任意本地检出目录均可直接执行 `cargo install --path crates/tandrio`（根目录 `Cargo.toml` 已配置 `[patch.crates-io]`）。

或在仓库中直接运行:

```bash
cargo run -p tandrio -- [OPTIONS] [PROMPT]
```

> 从改名之前的版本升级?见 [docs/upgrading.md](docs/upgrading.md)(英文)。

## 快速开始

```bash
export TANDRIO_API_KEY=...
tandrio                                   # 交互式会话
tandrio "这个 crate 是做什么的?"           # 交互式,带首条提示
tandrio -p "总结 src/lib.rs"               # 无界面一次性调用
tandrio --bypass -p "列出顶层模块"
tandrio --resume                          # 恢复当前目录最近的会话
```

交互模式要求 stdin 和 stdout 都是 TTY,否则请使用 `-p`。输入 `/` 打开斜杠命令浮层,`/help` 查看快捷键。

### 常用参数

| 参数 | 含义 |
| --- | --- |
| `-p` / `--print` | 无界面:运行一条提示,打印最终助手文本后退出 |
| `--accept-edits` | 自动允许写入;bash 仍需确认 |
| `--auto` | 通过分类器自动批准工作区编辑与安全工具 |
| `--bypass` / `--yolo` / `--always-approve` | 跳过写入 / 替换 / bash 确认(硬性 deny 规则与写入边界仍然生效) |
| `--resume [id]` | 恢复当前目录最近的会话,或指定 id 的会话 |
| `--max-turns N` | 第 N 次仍返回工具调用的模型采样后停止(默认不限) |
| `--api` | `chat_completions`(默认)、`responses` 或 `messages` |
| `--base-url` / `--model` | 端点与模型 id |
| `--context-window TOKENS` | 用于自动压缩的本地上下文预算 |
| `--max-completion-tokens TOKENS` | 每次响应请求的最大输出 token 数 |
| `--auto-compact-threshold PERCENT` | 达到上下文窗口该比例时压缩(默认 85) |
| `--log-file PATH` | 将脱敏后的诊断日志写入指定文件(取代 stderr) |
| `--acp` | 通过 stdio 使用 ACP,取代 TUI 或 `-p` |
| `--acp-state-dir PATH` | ACP 配置与会话文件所在的绝对目录(需配合 `--acp`) |
| `--acp-login` | 从控制终端交互读取并保存单个 provider 的凭证 |
| `--provider NAME` | 为 `--acp-login` 指定目标 provider |
| `--config PATH` | 为 `--acp-login` 指定配置文件(不读取主目录配置) |
| `-V` / `--version` | 打印版本信息 |

完整列表请运行 `tandrio --help`。

### 编辑器集成(ACP)

`tandrio --acp` 即编辑器代理,stdout 只输出 ACP JSON。Zed 配置见 [docs/acp/usage.md](docs/acp/usage.md),已验证与未验证的范围见 [docs/acp/interop.md](docs/acp/interop.md)。目前尚未在真实 IDE 中验证。

## 配置

优先级:**CLI 参数 > `TANDRIO_*` 环境变量 > `~/.tandrio/config.toml` > 内置默认值。** API Key 不能通过 CLI 参数传入,只能来自 `TANDRIO_API_KEY` 或 toml 中的 `api_key`。

最小 `~/.tandrio/config.toml`:

```toml
api = "chat_completions"          # 或 "responses" / "messages"
base_url = "https://api.openai.com/v1"
api_key = "..."
model = "gpt-5"
```

| 环境变量 | 默认值 |
| --- | --- |
| `TANDRIO_API_KEY` | (必填,除非 `auth = "none"`) |
| `TANDRIO_BASE_URL` | `https://api.openai.com/v1` |
| `TANDRIO_MODEL` | `gpt-5` |
| `TANDRIO_CONTEXT_WINDOW` | `256000` |
| `TANDRIO_MAX_COMPLETION_TOKENS` | `8192` |
| `TANDRIO_AUTO_COMPACT_THRESHOLD` | `85` |
| `TANDRIO_HOME` | `~/.tandrio`(同时覆盖 `config.toml`、`sessions/`、`skills/` 与 `agents/` 根目录) |
| `RUST_LOG` | (未设置;标准 `tracing` 过滤表达式,搭配 `--log-file` 生效) |

命名 provider、模型列表、权限规则、MCP 服务器和 skills 路径等见 [docs/configuration.md](docs/configuration.md)(英文)。

> [!WARNING]
> 没有操作系统级沙箱。`bash` 可以读取文件工具拒绝的路径(包括 `.env`),也可以写入工作区之外。批准命令前请仔细检查;如希望在没有沙箱时拒绝所有 bash,请设置 `[workspace] bash_requires_sandbox = true`。详见 [docs/configuration.md](docs/configuration.md)。

## 文档

以下文档目前为英文。

| 主题 | 文档 |
| --- | --- |
| 交互使用、斜杠命令、压缩、回退 | [docs/usage.md](docs/usage.md) |
| 用户指南与快捷键 | [docs/user-guide.md](docs/user-guide.md) |
| 完整配置参考、provider、权限、会话 | [docs/configuration.md](docs/configuration.md) |
| MCP 服务器 | [docs/mcp.md](docs/mcp.md) |
| Skills | [docs/skills.md](docs/skills.md) |
| 子代理 | [docs/subagents.md](docs/subagents.md) |
| ACP 编辑器集成 | [docs/acp/usage.md](docs/acp/usage.md) |
| crate 依赖图与内部实现 | [docs/architecture.md](docs/architecture.md) |
| 改名后的升级说明 | [docs/upgrading.md](docs/upgrading.md) |

## 架构

Tandrio 是由多个小 crate 组成的 Cargo workspace,依赖单向。会话 UI 与 `-p` 只通过 `SessionHandle` 与 agent 通信;协议转换留在 sampler 中。

```mermaid
flowchart BT
  protocol[protocol]
  skills[skills]
  sampler --> protocol
  tools --> protocol
  tools --> skills
  mcp --> tools
  agent --> tools
  agent --> skills
  chat --> protocol
  chat --> tools
  shell --> agent
  shell --> chat
  shell --> sampler
  shell --> mcp
  acp --> shell
  bin["tandrio (binary)"] --> acp
  bin --> shell
```

| Crate | 职责 |
| --- | --- |
| `protocol` | 与协议无关的会话类型;三种 API 形态的编码器 |
| `skills` | Skill 发现、frontmatter 解析与模板展开 |
| `sampler` | HTTP + SSE 客户端,仅在产生输出前重试 |
| `tools` | `Tool` trait、内置工具、权限处理 |
| `mcp` | MCP stdio / HTTP 客户端与运行时 |
| `agent` | Agent 定义、系统提示词、`AGENTS.md` |
| `chat` | 会话状态、JSONL 持久化、压缩、回退 |
| `shell` | 会话 actor、回合循环与子代理编排 |
| `acp` | Agent Client Protocol(ACP)网关与会话传输 |
| `tandrio` | CLI、配置、会话 UI、无界面模式与 ACP 二进制入口 |

详见 [docs/architecture.md](docs/architecture.md)。

## 开发

```bash
cargo fmt
cargo test --workspace
```

集成测试位于各 crate 的 `tests/` 目录(SSE fixture、工具行为、持久化、取消、会话 UI)。

## 参与贡献

欢迎提交 Issue 和 Pull Request。提交 PR 前请运行 `cargo fmt` 和 `cargo test --workspace`,并保持改动聚焦。库 crate 不得反向依赖二进制 crate(见 [crate 依赖图](docs/architecture.md))。

## 安全

请私下向维护者报告安全漏洞,不要通过公开 Issue 提交。

## 许可证

[MIT](LICENSE) — 详见 [`LICENSE`](LICENSE) 文件。
