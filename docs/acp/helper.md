# 私有命令状态 helper

`nanobuild-acp-helper` 是工作区私有 MCP 服务，角色固定为 `WorkspaceHelper`。它不进入模型工具目录，也不占用每会话 512 个工具的名额。模型看不到这些工具：

| 工具 | 作用 |
| --- | --- |
| `nanobuild_helper_prepare` | 检查 sandbox 要求并建立私有 job |
| `nanobuild_helper_output` | 按游标读取原始 stdout / stderr 字节 |
| `nanobuild_helper_state` | 读取私有 cwd 与 exports |
| `nanobuild_helper_kill` | 结束 job 进程 |
| `nanobuild_helper_release` | 立即删除 job |
| `nanobuild_helper_heartbeat` | 刷新连接租约 |

调用方使用已经存在的 MCP 客户端。不要另建一套 MCP 客户端，也不要假设 Agent 本机临时目录在远端可见。远端只通过明确配置的 helper MCP 读状态和输出。同一台机器、并且显式共享了 helper 根目录时，可以直接读私有文件。

## 准备与执行

`prepare` 使用和本地命令后端相同的 sandbox 检查。`SandboxRequirement::Required` 在没有 OS sandbox 时直接失败，并且不创建 job。ACP 确认和客户端终端能力都不能代替 OS sandbox。

成功时返回 `program`、`args`、`cwd` 和一个不透明 job id。`args` 只有 job id，不包含 exports、环境值或 header。exports 留在 helper 进程的私有状态里，只能经 `nanobuild_helper_state` 读取。job id 同时绑定本连接租约、`ExecutionOwner`、namespace 和不可猜测的 job token。`exec`、`output`、`state`、`kill` 都核对这一组绑定。别的 namespace 或别的 job id 读不到这份状态。

job 目录是 `0700`，manifest、socket、stdout / stderr 日志和状态文件是 `0600`。Debug、诊断和会话 JSONL 只记录键名或长度，不记录 exports、秘密值或 header 值。

## 租约与清理

客户端每 5 秒发送一次 heartbeat。30 秒没有 heartbeat 视为租约失联，回收尚未 release 的 job。父进程死亡同样回收未释放的 job。原生 stdio EOF 和显式 `release` 会立刻清理。重复 cleanup 是安全的。

## 只有终端、没有 helper 的远端

标准 terminal-only 远端没有这条补充通道。它没有私有 shell 状态，也没有分流的 stdout / stderr 日志。客户端终端能力只说明对方能开一个终端，不证明 OS sandbox，也不能在命令之间保留 cwd / exports。不要把这种远端说成具备私有状态或分流日志。

Task 28 没有部署远端 helper，也没有连接一台只有终端的远端。本机 helper 测试不能代替那次部署。见 [interop.md](interop.md)。
