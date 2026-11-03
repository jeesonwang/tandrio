# 用 nanobuild 作为 ACP agent

`nanobuild --acp` 在 stdio 上提供 ACP agent。stdout 只写 ACP 消息，诊断写 stderr。它不启动 TUI，也不读取 `-p` 的合并提示。

协议版本和包版本不是一回事。`initialize` 里的 `agentInfo` 是 nanobuild `0.1.0`。客户端请求协议版本 1 时保持 v1；只有明确请求版本 2 时才进入 v2。不支持的版本按协商结果返回，不会把 v1 客户端自动送进 draft。

## Zed

在 `~/.config/zed/settings.json` 增加：

```json
{
  "agent_servers": {
    "Nanobuild": {
      "type": "custom",
      "command": "nanobuild",
      "args": ["--acp", "--acp-state-dir", "/absolute/path/to/nanobuild-state"]
    }
  }
}
```

`nanobuild` 必须在 `PATH` 上，或者把 `command` 写成二进制的绝对路径。然后用 Agent 面板的 `+` 打开 Nanobuild 线程。

`--acp` 不能和 `-p`、位置提示、`--resume`、`--acp-login` 一起用。`--acp-state-dir` 只属于 `--acp`。没写这个目录时，会话和配置仍放在当前用户的 `~/.nanobuild`。

状态目录就是存储根，和目录、租约用的是同一份：

```text
$STATE/.nanobuild/config.toml
$STATE/.nanobuild/sessions/<workspace-hash>/<session-id>.jsonl
```

模型、供应商和 API key 仍走原来的优先级：CLI > `NANOBUILD_*` > 这份 `config.toml` > 默认值。key 不是 CLI 参数。`auth_scheme = "none"` 的本地端点可以不写 key。

`--model`、`--base-url`、`--api`、`--accept-edits`、`--bypass` 和 `--max-turns` 是会话默认值。`--accept-edits` 自动允许写文件和替换，bash 仍要确认。`--bypass` 跳过普通确认，硬拒绝和写边界仍然有效。

## 初始化

通常 `initialize` 只使用已经解析好的配置，不拉取模型目录或启动 sampler。终端登录完成后，签发该登录的活动连接在下一次需要认证的请求中消费自身的一次性交接并重新读取凭据；原 Agent 进程退出后的重连也可消费匹配启动进程身份、配置、provider 和协议版本的交接。这些操作不会发模型 HTTP 请求。生产路径不用 Native sampler：每个回合向 `ConnectionAuth` 领取 permit，子会话也是同一套访问控制。

`configured_credentials` 登录会重新读取配置里的凭据，不会空成功。客户端声明 `auth.terminal` 且能创建私有交接时，Agent 还会发布 `terminal` 方法及附加启动参数；客户端在交互终端运行该命令，不能把这个方法交给 `authenticate`。用户明确保存后，交接限时且只能消费一次；原连接仍在运行时，其他连接不能认领该交接。普通启动和取消不产生授权。登出撤销当前连接及其尚未消费的交接，不删除进程外的配置。

原进程退出后的标准重连没有单独的连接标识。如果同一启动器同时创建多个配置、provider 和协议均相同的新连接，它们仍可能竞争同一个交接；该场景的连接隔离尚未完成验收。

## 权限

默认每次危险操作都问客户端，选项是 allow once、allow session、reject once、reject always。`--accept-edits` 和 `--bypass` 只改变启动时的权限模式。会话里还可以用 config option `mode` 改成 `default`、`accept-edits` 或 `bypass`。模式在下一次权限判断生效，不会追认已经发出的确认。

## 会话

每个 `session/new` 使用请求里的绝对 cwd，并新建 wiring、live route slot 和权限所有者。两个会话不共享这些对象。会话 id 就是 JSONL 文件名。`session/resume` 在同一个 state dir 里找回它；cwd 必须一致。进程在 stdin EOF 时关闭连接，监督任务清掉仍登记的资源，并在 stderr 留下一行：

```text
acp_shutdown live_owned_resources=0
```

这一行和 tracing 都不写 API key、header 或 MCP 环境值。

## 工作区、MCP 和 helper

命名空间、可写根和 helper 来自配置，不来自请求的 `_meta`。

```toml
[acp]
active_profile = "local"
# 可选：由部署者明确配置的 HTTPS 安全登录入口；不能由会话请求或客户端元数据覆盖。
# secure_entry_url = "https://login.example.com/authorize"

[[acp.workspace_profiles]]
name = "local"
namespace = "native"
# writable_roots = ["/absolute/extra"]

[acp.helper]
program = "nanobuild-acp-helper"
# args = []
# shared_root = "/absolute/helper-root"
```

`native` 和 `local` 使用共享本机文件系统。其他命名空间需要部署者配置私有工作区服务和可信根；服务必须在目标工作区所在的命名空间中运行。下面的 launcher 是部署者提供的程序，它负责进入该命名空间并启动 `nanobuild-acp-workspace`，参数不会从会话请求或客户端 `_meta` 取得：

```toml
[acp]
active_profile = "remote"

[[acp.workspace_profiles]]
name = "remote"
namespace = "remote-workspace"
trusted_roots = ["/workspace/project"]
writable_roots = ["/workspace/project"]
service = "/absolute/path/to/workspace-service-launcher"
service_args = ["--namespace", "remote-workspace", "--root", "/workspace/project", "--write-root", "/workspace/project"]

[acp.helper]
program = "/absolute/path/to/helper-launcher"
# args = ["..."]
```

服务的读根与写根由部署者独立设置；会话根必须通过配置和服务双方的校验，远端路径不会用 Agent 本机同名文件证明。helper launcher 必须进入同一远端命名空间并转发 Agent 追加的 `--workspace-root` 参数。配置 helper 后，v2 或不提供客户端终端的连接由 helper 在远端执行命令；没有可用远端执行通道时明确失败，不回退到本机命令。

工作区服务的目录结果必须为 `{"entries": [...]}`，每项包含非空 `path` 和 `kind`（`file`、`directory` 或 `symlink`）；空目录返回空数组。条目必须是被列目录的直接子项，可用绝对路径或相对单个名称表示，不能包含 `..` 或重复。服务可以返回其他字段；缺少必填字段、类型未知或条目越界时目录请求失败，不会当作空目录或普通文件。写入成功结果必须包含非空 `operationId`（兼容 `operation_id`），可省略写后快照；如果两个名称同时出现，其值必须一致。目录或写入结果若同时带有非空 `error` 或 `isError: true`，不会当作成功。已发送的写入遇到错误或无效回执时结果视为不确定，相关路径会隔离，不能自动重写。具体能否核对不确定结果取决于后端提供的能力。第三方工作区服务需要遵守这些响应约定；旧的宽松响应不再被当作成功。

`[acp.limits]` 可以覆盖单连接预算，单位是字节或毫秒，省略的字段用 `ServerLimits::default()`。非法的 0 会在启动时失败。

敏感询问仅在客户端声明 URL elicitation 且部署者配置了有效的 `secure_entry_url` 时发送该入口。未配置时会明确拒绝，不会通过普通表单或聊天收集秘密。客户端同意打开 URL 不代表登录已完成，也不会通过该回复返回凭据；凭据仍由实际登录流程提供。

客户端 `session/new` 的 `mcpServers` 是这一会话额外的模型 MCP。它不能替换 `config.toml` 里已有的同名服务器，也不能把 role 改成 helper。配置里的 `mcp_servers` 仍按原来的 stdio / HTTP 规则启动。

helper 是私有 shell 状态通道，不是模型工具。先构建：

```bash
cargo build -p nanobuild --bin nanobuild-acp-helper --bin nanobuild-acp-workspace
```

`program` 可以是绝对路径，也可以相对 `config.toml` 所在目录。配了 `shared_root` 时，同一台机器上的终端状态放在那个目录；它不能落在工作区里面。没有 helper 时，共享本机文件系统仍用工作区私有终端根。只有终端、没有 helper 的远端没有私有 cwd / exports，也不要把它说成有分流日志。细节见 [helper.md](helper.md)。

## 客户端能力不够时

能力缺失走 fallback，不把功能删掉：

| 客户端没有的能力 | 行为 |
| --- | --- |
| `fs.readTextFile` / `fs.writeTextFile` | 本地 profile 使用本机文件系统补足缺失能力。远端使用配置的工作区服务；客户端文本读写也需要服务验证路径身份 |
| `terminal` | 不向客户端发 `terminal/*`。共享本机工作区使用本机命令；远端使用已配置的同命名空间 helper，缺少 helper 时明确拒绝命令 |
| 图片输入，或当前模型不接受图片 | `initialize` 的 prompt capability 标成不支持，图片块在进入模型前被拒绝 |
| elicitation form / url | 不能把整个 `elicitation: {}` 当成两种都支持。普通问题走可继续的追问；秘密不走聊天或 form |
| v1 `session` 的 compaction / notice / boolean | 没声明的标记不发送。boolean 配置对没声明的 v1 客户端改成等价 select |
| 实验方法（fork、providers、MCP-over-ACP、subagents） | 双方没协商就不发送 |
| 协议版本 2 | 没请求版本 2 就保持 v1 的消息形状 |

本文只描述 agent 的启动和 fallback。真实 IDE 是否跑通要单独记录，不能用这份配置代替那次验证。已分开记录的 mock、官方 SDK 参考客户端和真实进程结果见 [interop.md](interop.md)。那里没有 IDE 通过记录。
