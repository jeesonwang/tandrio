# 私有命令状态 helper

`nanobuild-acp-helper` 是工作区私有 MCP 服务，角色固定为 `WorkspaceHelper`。它不进入模型工具目录，也不占用每会话 512 个工具的名额。模型看不到这些工具：

| 工具 | 作用 |
| --- | --- |
| `nanobuild_helper_prepare` | 检查 sandbox 和可信根并建立私有 job |
| `nanobuild_helper_start` | 在 helper 所在命名空间启动已准备的 job |
| `nanobuild_helper_status` | 查询真实进程状态和类型化退出结果 |
| `nanobuild_helper_output` | 按游标读取原始 stdout / stderr 字节 |
| `nanobuild_helper_state` | 读取私有 cwd 与 exports |
| `nanobuild_helper_kill` | 结束 job 进程 |
| `nanobuild_helper_release` | 在进程结束得到确认后删除 job |
| `nanobuild_helper_heartbeat` | 刷新连接租约 |

调用方使用已经存在的 MCP 客户端。不要另建一套 MCP 客户端，也不要假设 Agent 本机临时目录在远端可见。远端只通过明确配置的 helper MCP 读状态和输出。同一台机器、并且显式共享了 helper 根目录时，可以直接读私有文件。

## 准备与执行

`prepare` 使用和本地命令后端相同的 sandbox 检查。`SandboxRequirement::Required` 在没有 OS sandbox 时直接失败，并且不创建 job。ACP 确认和客户端终端能力都不能代替 OS sandbox。

成功时返回 `program`、`args`、`cwd` 和一个不透明 job id。`args` 只有 job id，不包含 exports、环境值或 header。exports 留在 helper 进程的私有状态里，只能经 `nanobuild_helper_state` 读取。job id 同时绑定本连接租约、`ExecutionOwner`、namespace 和不可猜测的 job token。`exec`、`output`、`state`、`kill` 都核对这一组绑定。别的 namespace 或别的 job id 读不到这份状态。

对于远端工作区，Agent 从可信配置把根目录传给 helper。helper 固定根目录身份，并使用已打开的目录句柄启动 shell，避免目录在检查后被替换时将初始 cwd 重定向到其他路径。这个检查不是 OS sandbox，用户授权执行的 shell 命令仍按其系统权限运行。

job 目录是 `0700`，manifest、socket、stdout / stderr 日志和状态文件是 `0600`。Debug、诊断和会话 JSONL 只记录键名或长度，不记录 exports、秘密值或 header 值。

## 租约与清理

客户端每 5 秒发送一次 heartbeat。30 秒没有 heartbeat 视为租约失联，回收尚未 release 的 job。父进程死亡和 stdio EOF 也触发清理。清理会等待受管进程实际退出；若退出或远端 RPC 无法确认，资源保留为未确认状态供后续清理，而不是报告成功。重复 cleanup 是安全的。

容器运行环境需要有能回收孤儿进程的 PID 1，例如本机 Docker 的 `--init`。若 PID 1 不执行回收，已退出的命令后代可能仍以僵尸进程留在容器中。

## 只有终端、没有 helper 的远端

标准 terminal-only 远端没有这条补充通道。它没有私有 shell 状态，也没有分流的 stdout / stderr 日志。客户端终端能力只说明对方能开一个终端，不证明 OS sandbox，也不能在命令之间保留 cwd / exports。不要把这种远端说成具备私有状态或分流日志。

v1 客户端声明终端且配置了远端 helper 时，客户端必须在 helper 所在的同一命名空间执行返回的程序和不透明参数。v2 或客户端没有终端时，Agent 通过 helper 的 start/status 私有通道执行。具体联调范围和尚未验证的项目见 [interop.md](interop.md)。


## 2026-11-06 Task 9A：待用户终端验证

MAIN 和 Task 9A 的证据索引只存在于生成它们的本地工作树中，不随 Git 提交。新的检出可能缺少这些历史索引。最终验收须在冻结版本上重新采集证据。

上文保留 helper 的合同及原历史描述；本次只做离线 interop 驱动修复，没有部署 helper、打开远端 terminal、访问 Docker daemon 或证明 Linux/共享命名空间可用。terminal-only、remote helper 的分流输出/私有状态、真实退出和租约失联清理仍须在冻结源码对应环境中逐项观察；进程存在、客户端能力或本地 fixture 不能代替这些回执。

准备清单及当前源码身份见 [Task 9A](../../evidence/acp-acceptance-20261105/task-9A/index.md)。MAIN 保持 `verified_revision=UNSET`、全部 24 组 **OPEN / NOT_RUN**；此前固定的用户终端路线/pins 为 **STALE / ON HOLD**，需要另行刷新及审核后再执行。
