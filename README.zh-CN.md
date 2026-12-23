<div align="center">

# Tandrio

**一个轻量、易于二次开发的 Rust 命令行编码助手。**

[English](README.md) | [简体中文](README.zh-CN.md)

[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Rust 1.88](https://img.shields.io/badge/rust-1.88.0-orange.svg)
![Platform](https://img.shields.io/badge/platform-macOS%20%7C%20Linux-lightgrey.svg)

</div>

Tandrio 是面向本地代码仓库、以终端为中心的 Rust 编码助手。它可以帮助你
检查文件、修改代码并运行命令。交互开发时使用全屏 TUI，脚本和 CI 使用
`tandrio -p "..."`，也可以通过 ACP 接入 Zed 等编辑器客户端。

Tandrio 支持 Chat Completions、Responses、Messages 三种端点，包括本地模型。
MCP 服务器、Skills、子代理、会话恢复和回退功能均已内置。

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

Tandrio 关注工具执行的边界、文件修改的时效性和长会话的可恢复性。

- **修改保持最新。** `edit_file` 不要求先读取文件，但如果模型读过的文件在上次读取或写入后发生变化，编辑会被拒绝。`write_file` 覆盖已有文件前仍要求先通过 `read_file` 完整读取。读取凭证在 resume 和压缩之后依然有效。
- **长回合仍然可控。** 可以排队下一条消息、引导当前回合或中断任务，同时保留会话状态。
- **长会话无需从头开始。** 压缩、回退和恢复会保留长时间编码任务中有用的历史，并保持工具调用与结果配对。
- **工具循环有边界。** 重复的工具调用和空操作命令会触发卡住检测。需要时也可以设置回合上限。
- **默认配置更安全。** `--bypass` 下仍遵守工作区写入边界。文件工具默认拒绝访问 `.env`、密钥和 `.ssh`。MCP 服务器只来自个人配置，不会继承模型 API Key。加载 Skill 只读取 `SKILL.md`，不会执行脚本。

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
| `--log-file PATH` | 将脱敏诊断日志写入指定文件，取代默认滚动日志和诊断 stderr 输出 |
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

优先级:**CLI 参数 > `TANDRIO_*` 环境变量 > `~/.tandrio/config.toml` > 模型探测 > 内置默认值。** API Key 不能通过 CLI 参数传入,只能来自 `TANDRIO_API_KEY` 或 toml 中的 `api_key`。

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
| `TANDRIO_CONTEXT_WINDOW` | `探测值或未知` |
| `TANDRIO_MAX_COMPLETION_TOKENS` | `8192` |
| `TANDRIO_AUTO_COMPACT_THRESHOLD` | `85` |
| `TANDRIO_HOME` | `~/.tandrio`(同时覆盖 `config.toml`、`sessions/`、`skills/` 与 `agents/` 根目录) |
| `RUST_LOG` | 默认记录 INFO 及以上级别，设为 `off` 可关闭诊断日志 |

诊断日志默认写入 `~/.tandrio/logs/tandrio.<日期>.<进程号>.log`，也可通过 `TANDRIO_HOME` 改变根目录。ACP 使用其状态目录下的 `.tandrio/logs/`。日志按本地日期和 10 MiB 大小轮转，每个进程最多保留 5 个文件，清理时保留最近 5 个自然日的日志。每行是一个 JSON 对象。搜索 `"event":"prefix_drift"` 可查缓存头部变化，TUI 不显示这类告警。显式指定 `--log-file` 时沿用原来的文本格式。

用 `session_id` 和 `turn_id` 查一轮对话，用 `request_id` 关联重试、请求结果和缓存用量。运行 `RUST_LOG=tandrio::request=debug,tandrio::prompt_cache=debug,sampler::request=debug tandrio` 可查看准备耗时和缓存基准正常重置的原因。字段和计时口径见[诊断日志说明](docs/diagnostics.md)。

命名 provider、模型列表、权限规则、MCP 服务器和 skills 路径等见 [docs/configuration.md](docs/configuration.md)(英文)。

在 TUI 中,`/model <id>` 直接切换当前会话中的模型,成功后显示 `model: <label>`,不会调用旧模型。后台探测可以更新后续请求,同一目录探测到的模型不会增加选择器行。`/context` 显示估算用量、剩余容量、预留输出和独立的 prompt cache 命中率。`/status` 保留配置行和生效的 prompt cache 开关。窗口未知时仍会发送请求,用户可以手动执行 `/compact`,也可以在明确发生上下文超限后恢复。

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
