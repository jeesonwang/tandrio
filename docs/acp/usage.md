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

`initialize` 只使用已经解析好的配置。它不拉取模型目录，不重新读取凭据，也不启动 sampler。模型目录、`configured_credentials` 登录和真正的 HTTP sampler 等到创建会话或开始回合时才用。生产路径不用 Native sampler：每个回合向 `ConnectionAuth` 领取 permit，子会话也是同一套访问控制。

登录方法是 `configured_credentials`。它重新读取配置里的凭据，不会空成功。客户端声明 `auth.terminal` 时另外发布 `terminal` 方法；那个方法由 IDE 另开 `nanobuild --acp-login`，不能交给 `authenticate`。登出只撤销这条连接的授权，不删除进程外的配置。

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

[[acp.workspace_profiles]]
name = "local"
namespace = "native"
# writable_roots = ["/absolute/extra"]

[acp.helper]
program = "nanobuild-acp-helper"
# args = []
# shared_root = "/absolute/helper-root"
```

`namespace` 只能是 `native` 或 `local`。其它命名空间不会被当成这台机器上的同名目录；远端要单独部署 `nanobuild-acp-workspace`，不能靠会话 meta 切换。

`[acp.limits]` 可以覆盖单连接预算，单位是字节或毫秒，省略的字段用 `ServerLimits::default()`。非法的 0 会在启动时失败。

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
| `fs.readTextFile` / `fs.writeTextFile` | 本地 profile 用本机文件系统。两个都有时才走客户端文件。只有一个时，能配对的 workspace MCP 优先，否则仍是一次本机编辑 |
| `terminal` | 不向客户端发 `terminal/*`。本机命令照常执行；私有状态走 helper 或共享根 |
| 图片输入，或当前模型不接受图片 | `initialize` 的 prompt capability 标成不支持，图片块在进入模型前被拒绝 |
| elicitation form / url | 不能把整个 `elicitation: {}` 当成两种都支持。普通问题走可继续的追问；秘密不走聊天或 form |
| v1 `session` 的 compaction / notice / boolean | 没声明的标记不发送。boolean 配置对没声明的 v1 客户端改成等价 select |
| 实验方法（fork、providers、MCP-over-ACP、subagents） | 双方没协商就不发送 |
| 协议版本 2 | 没请求版本 2 就保持 v1 的消息形状 |

本文只描述 agent 的启动和 fallback。真实 IDE 是否跑通要单独记录，不能用这份配置代替那次验证。已分开记录的 mock、官方 SDK 参考客户端和真实进程结果见 [interop.md](interop.md)。那里没有 IDE 通过记录。
