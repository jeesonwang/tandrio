# ACP 互通证据

三类证据不能互相代替。某一类没跑，不能写成通过。

| 类别 | 是什么 | 不是什么 |
| --- | --- | --- |
| driver/mock | `scripts/tests/test_acp_interop.py` 用独立 `python -c` 子进程打 NDJSON | 不是 tandrio，不是官方 SDK，不是 IDE |
| sdk-reference | 本仓库 `crates/acp/examples/reference_client.rs`。它调用锁定 SDK 3.3 的 `Client.builder()` / `Client.v2()` 和 v1/v2 session API，经 `ByteStreams` 连子进程 | 不是 SDK 自带 CLI。fixture 单测只证明客户端合同 |
| real-agent | 上面的参考客户端，或 `scripts/acp_interop.py` 的 `full`，对 `tandrio --acp` 收发 | 不是 IDE 界面，也不是真实模型供应商 |
| real-ide | 真实编辑器里发出提示并看到结果 | 源码、激活、DOM 填值都不是 |

SDK 包版本是 `agent-client-protocol 3.3.0` 与 schema `1.11.0`。协议版本是 initialize 协商出的 1 或 2。

## driver/mock

`python3 -m unittest discover -s scripts/tests -p test_acp_interop.py`：9 passed。只覆盖传输驱动。`run_scenario` 对未知场景直接拒绝，不启动 binary。

## real-agent：`scripts/acp_interop.py full`

临时 workspace 和 `--acp-state-dir`。配置是 `auth_scheme = "none"` 的本机 chat-completions fixture，不读用户凭据，报告里没有路径、正文或密钥。磁盘文件与客户端返回的未保存内容不同。

```text
python3 scripts/acp_interop.py --binary target/debug/tandrio --protocol 1 --scenario full
python3 scripts/acp_interop.py --binary target/debug/tandrio --protocol 2 --scenario full
```

两次退出码都是 0。封闭报告：

| 字段 | protocol 1 | protocol 2 |
| --- | --- | --- |
| status | agent_pass | agent_pass |
| protocol_version | 1 | 2 |
| unsaved_buffer_seen | true | false |
| buffer_source | unsaved | disk |
| fs_reads | 1 | 0 |
| prompt_reexecuted_after_resume | false | false |
| unconfirmed_cleanup | 0 | 0 |
| chat_requests | 2 | 2 |
| exit_code | 0 | 0 |

v1 在 `fs.readTextFile` 与 `fs.writeTextFile` 都打开时，`read_file` 读到的是客户端缓冲区，不是磁盘。v2 不调用客户端 fs；这次读到的是磁盘原文，`fs/read_text_file` 次数为 0。这不是 v2 未保存缓冲区通过。两边的 `session/resume` 都没有再次请求模型。v2 使用 `replayFrom: {type: start}`。进程都以 `acp_shutdown live_owned_resources=0` 退出。

这次 `full` 没有覆盖四权限 QuickPick、终端、模型切换、图片或思考开关。`read_file` 不询问权限。

真实运行先失败过：两个 fs 能力都打开时，`read_file` 只走 `read_binary`，客户端文本后端返回 unsupported（`client text read does not prove binary content`），模型看不到未保存内容。修复是仅在 binary 为 `Unsupported` 时改走同一后端的 `read_text`。随后 v1 报告变为 `unsaved`。`cargo test -p tools --lib implementations::read_file::tests`：17 passed。没有把这次失败改写成当时已经通过。

## sdk-reference 对真实 binary

```text
cargo build --offline -p acp --example reference_client
cargo test --offline -p acp --example reference_client
```

example 测试 9 passed。其中 SDK duplex fixture 仍是 `typed_steps_completed_not_interop`，不是 tandrio。

对 `target/debug/tandrio --acp` 的 CLI 运行使用同一个本地无密钥 fixture。fs/terminal 回调仍然拒绝且不广告。stdout 只有封闭状态：

| protocol | status | completed_steps | session_updates | 模型请求增量 |
| --- | --- | --- | --- | --- |
| 1 | stdio_child_completed | 7 | 17 | 1 |
| 2 | stdio_child_completed | 6 | 16 | 1 |

v1 步骤是 new、authenticate、prompt、list、resume、load、close。v2 步骤是 new、auth/login、prompt、list、resume（`replayFrom` start）、close；v2 没有 load。模型请求增量只有那一次 prompt，resume/load 没有再采样。v2 prompt 会等到 idle `stopReason` 才进入下一步。这是 SDK 客户端对真实 agent 的 stdio，不是 IDE。

## real-ide

未通过。本任务没有发 IDE 提示。

| 客户端 | 观察 | 阻断 |
| --- | --- | --- |
| Zed | `command -v zed` 不存在 | 不能把文档里的 Zed 配置写成已测 |
| Cursor | `/usr/local/bin/cursor` 存在 | 没有确认 ACP 扩展或原生 ACP。启动会碰到用户配置，本任务不启动 |
| VS Code | `command -v code` 不存在。扩展目录 `formulahendry.acp-client-0.2.0` 仍在 | 没有 `code` CLI。驱动已安装扩展要打开 IDE profile。先前准备记录的激活仍是 `agentInterop: false`，本任务没有发送 prompt |

因此文本、工具、四权限选项、取消、未保存编辑、终端、模型切换、load/resume 都没有 IDE 通过记录。v1 未保存缓冲区和 resume 只有上一节的 real-agent 证据。

## 尚未验证的项目

- **真实 IDE 集成**：尚未在 Zed、Cursor 或 VS Code 中完成端到端提示与工具联调。
- **真实模型供应商**：上述自动化检查使用本地无密钥 fixture，未覆盖真实模型供应商下的文本、工具、图片与思考开关。
- **远端部署与 terminal-only 远端**：尚未覆盖真实远端部署的 `tandrio-acp-helper` 及共享 terminal-only 远端环境。
