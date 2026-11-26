# ACP 互通证据

三类证据不能互相代替。某一类没跑，不能写成通过。

| 类别 | 是什么 | 不是什么 |
| --- | --- | --- |
| driver/mock | `scripts/tests/test_acp_interop.py` 用独立 `python -c` 子进程打 NDJSON | 不是 nanobuild，不是官方 SDK，不是 IDE |
| sdk-reference | 本仓库 `crates/acp/examples/reference_client.rs`。它调用锁定 SDK 3.3 的 `Client.builder()` / `Client.v2()` 和 v1/v2 session API，经 `ByteStreams` 连子进程 | 不是 SDK 自带 CLI。fixture 单测只证明客户端合同 |
| real-agent | 上面的参考客户端，或 `scripts/acp_interop.py` 的 `full`，对 `nanobuild --acp` 收发 | 不是 IDE 界面，也不是真实模型供应商 |
| real-ide | 真实编辑器里发出提示并看到结果 | 源码、激活、DOM 填值都不是 |

SDK 包版本是 `agent-client-protocol 3.3.0` 与 schema `1.11.0`。协议版本是 initialize 协商出的 1 或 2。

## driver/mock

`python3 -m unittest discover -s scripts/tests -p test_acp_interop.py`：9 passed。只覆盖传输驱动。`run_scenario` 对未知场景直接拒绝，不启动 binary。

## real-agent：`scripts/acp_interop.py full`

临时 workspace 和 `--acp-state-dir`。配置是 `auth_scheme = "none"` 的本机 chat-completions fixture，不读用户凭据，报告里没有路径、正文或密钥。磁盘文件与客户端返回的未保存内容不同。

```text
python3 scripts/acp_interop.py --binary target/debug/nanobuild --protocol 1 --scenario full
python3 scripts/acp_interop.py --binary target/debug/nanobuild --protocol 2 --scenario full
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

example 测试 9 passed。其中 SDK duplex fixture 仍是 `typed_steps_completed_not_interop`，不是 nanobuild。

对 `target/debug/nanobuild --acp` 的 CLI 运行使用同一个本地无密钥 fixture。fs/terminal 回调仍然拒绝且不广告。stdout 只有封闭状态：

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

## 没有跑的外部项

- 真实模型供应商的文本、工具、图片、思考开关。凭据没有读取。
- 共享 terminal-only 远端，以及真实部署的 helper。候选 helper 的本机实现仍在；没有新的远端部署，所以没有改技术路线，也没有把它记成远端通过。
- 第 27 任务的全 workspace `cargo test` 和 `clippy -D warnings`。`docs/acp/verification.md` 里的 FAIL 仍然有效。本任务没有把它们改成 PASS。

## 24 组

计划里的 24 组各自有主任务和测试入口。那些测试文件在仓库里。本任务没有重跑整组，也不把 driver/mock 或未重跑的测试写成最终通过。

| 组 | 本任务新跑到的范围 | 结论 |
| --- | --- | --- |
| 1 初始化／入口 | 参考客户端与 `full` 的 initialize、冲突未在本任务重跑 | 未整组重跑 |
| 2 多 cwd／隔离 | 未重跑 | 未验证为整组通过 |
| 3 回合／工具 | v1/v2 `full` 的一次 `read_file` 与 idle/stop | 只此范围 |
| 4 四权限 | 未在真实进程选择四个 option | 未验证 |
| 5 取消 | 未在本任务重跑 | 未验证为整组通过 |
| 6 恢复 | v1/v2 resume 未重放模型请求；参考客户端另跑了 v1 load | 只此范围，不是 IDE |
| 7 MCP 秘密 | 未重跑 | 未验证为整组通过 |
| 8 慢客户端／EOF | 驱动单测只是 mock；产品 backpressure 未重跑 | 未验证为整组通过 |
| 9 旧 TUI／workspace | 未跑 workspace 全套 | 未验证 |
| 10 全方法 | method_matrix 未在本任务重跑 | 未验证为整组通过 |
| 11 配置提交 | 未重跑 | 未验证为整组通过 |
| 12 内容／预算 | 未重跑 | 未验证为整组通过 |
| 13 未保存文件 | v1 `full` 看到未保存缓冲区；v2 看到磁盘且 fs 次数为 0 | v2 与 IDE 未验证 |
| 14 终端 | 参考客户端拒绝 terminal；没有真实终端会话 | 未验证 |
| 15 命令／询问 | 未重跑 | 未验证为整组通过 |
| 16 list／close／fork | 参考客户端跑了 list/close；fork/delete 未跑 | 只此范围 |
| 17 认证／真实 interop | 本地 `configured_credentials` + `auth_scheme=none` | 真实供应商未验证 |
| 18 双向 ID／batch | 驱动单测是 mock；产品 faults 未重跑 | 未验证为整组通过 |
| 19 additionalDirectories | 未重跑 | 未验证为整组通过 |
| 20 v2 接纳／upsert | v2 `full` 与参考客户端等到 idle | 不是全部 v2 更新 |
| 21 压缩／usage | 未重跑 | 未验证为整组通过 |
| 22 生命周期竞态 | 未重跑 | 未验证为整组通过 |
| 23 fs 四组合／helper | 只跑了 v1 双能力读；helper 未部署 | 未验证 |
| 24 form／url／logout | 未重跑 | 未验证为整组通过 |

没有提交。分支 `codex/acp-agent`，任务开始时 HEAD 为 `87c3765`。


## 2026-11-06 Task 9A：离线阶段与最终验收边界

MAIN 和 Task 9A 的证据索引只存在于生成它们的本地工作树中，不随 Git 提交。新的检出可能缺少这些历史索引。最终验收须在冻结版本上重新采集证据。

上面的命令、计数、binary/HEAD 和“未通过/未跑”均保留为各自历史阶段记录，不代表当前冻结版本的状态；请勿直接运行这些旧命令。MAIN（`evidence/acp-acceptance-20261105/index.md`）另外保存后续历史 IDE/provider 阶段观察，仍不能替代最终验收。本次只运行 `test_acp_interop.py` 的离线驱动检查：`LocalChat` 和 agent turn 被替换，不绑定 socket，也不启动真实 Agent。它验证两个进程各自的明确整数协议版本、错误 resume 不能 PASS，以及 fixture 构造失败后 task-owned 临时目录被删除。

当前 typed SDK 驱动是 `scripts/acp_sdk_interop.py`，调用 `crates/acp/examples/reference_client.rs`；它与上述 NDJSON 驱动是不同的证据入口。两者的当前源码身份见 [Task 9A 静态证据](../../evidence/acp-acceptance-20261105/task-9A/index.md)。此前固定的用户终端 SDK/HTTPS 路线和 pins 保持 **STALE / ON HOLD**，必须另行刷新、审核后才能推荐执行；本次未执行或刷新它们。

`verified_revision=UNSET`，全部 24 组最终状态仍为 **OPEN / NOT_RUN**。真实 v1/v2 Agent、SDK cancel/resume、真实 IDE/provider、共享 terminal-only/remote helper、Docker/Linux 与最终 workspace/strict gates 均待用户终端在冻结源码及对应 binary 上执行。准备内容及阶段映射见 Task 9A 静态证据；旧的历史通过不能填补这些待执行项。
