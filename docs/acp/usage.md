# Using Tandrio as an ACP Agent

`tandrio --acp` serves an ACP agent over stdio. Stdout carries only ACP messages, and diagnostics are written to stderr. It does not launch the TUI and does not read `-p` / `--print` prompts.

Protocol version and package version are distinct. `agentInfo` in `initialize` reports Tandrio `0.1.0`. Clients that request protocol version 1 stay on v1; v2 is entered only when explicitly requested. Unsupported versions follow negotiation results and never automatically route v1 clients into draft behavior.

## Zed

Add the following to `~/.config/zed/settings.json`:

```json
{
  "agent_servers": {
    "Tandrio": {
      "type": "custom",
      "command": "tandrio",
      "args": ["--acp", "--acp-state-dir", "/absolute/path/to/tandrio-state"]
    }
  }
}
```

`tandrio` must be on `PATH`, or set `command` to the absolute path of the binary. Then open a Tandrio thread from the Agent panel using `+`.

`--acp` cannot be combined with `-p`/`--print`, a positional prompt, `--resume`, `--worktree`, or `--acp-login`. `--acp-state-dir` applies only to `--acp`. When omitted, sessions and config remain under `~/.tandrio`.

The state directory acts as the storage root and is shared with catalogs and leases:

```text
$STATE/.tandrio/config.toml
$STATE/.tandrio/sessions/<workspace-hash>/<session-id>.jsonl
```

Models, providers, and API keys follow the standard precedence: `CLI > TANDRIO_* > config.toml > built-in defaults`. API keys are not CLI flags. Local endpoints with `auth = "none"` do not require a key.

`--model`, `--base-url`, `--api`, `--accept-edits`, `--auto`, `--bypass`, and `--max-turns` set session defaults. `--accept-edits`, `--auto`, and `--bypass` are mutually exclusive: `--accept-edits` automatically allows file writes and edits while bash still prompts; `--auto` enables auto-approval; `--bypass` skips ordinary confirmations while explicit deny rules and write-boundary checks remain enforced.

## Initialization

Normally `initialize` uses only already-resolved configuration without fetching model catalogs or starting a sampler. After terminal login completes, the active connection that issued the login consumes its own one-time handoff on the next request requiring authentication and re-reads credentials; a reconnect after the original agent process exits can also consume a handoff matching the launching process identity, config, provider, and protocol version. None of these operations make model HTTP requests. The production path does not use the native sampler: each turn obtains a permit from `ConnectionAuth`, and child sessions share the same access control.

`configured_credentials` login re-reads credentials from config and does not succeed as a no-op. When the client declares `auth.terminal` and can create a private handoff, the agent also advertises the `terminal` method with extra launch arguments; the client runs that command in an interactive terminal and must not pass this method to `authenticate`. Once the user explicitly saves credentials, the handoff is time-limited and single-use; while the original connection is still running, no other connection may claim that handoff. Normal startup and cancellation do not grant authorization. Logout revokes the current connection and any unconsumed handoff without deleting out-of-process configuration.

Standard reconnects after the original process exits have no separate connection identifier. If the same launcher simultaneously starts multiple new connections with identical config, provider, and protocol version, they can still race for the same handoff; connection isolation for that scenario has not completed acceptance.

## Permissions

By default, every dangerous operation prompts the client with `allow once`, `allow session`, `reject once`, and `reject always`. `--accept-edits`, `--auto`, and `--bypass` only change the initial permission mode at startup. Inside a session, the `mode` config option can switch between `default`, `accept-edits`, `auto`, and `bypass`. Mode changes take effect on the next permission check and do not retroactively resolve prompts already sent.

## Sessions

The first `session/list` page reports catalog warnings in `_meta.tandrio.diagnostics`. Include `cwd` to see details for a specific workspace. If a damaged local manifest can be matched to a verified workspace, opening the session rebuilds the manifest. Listing alone leaves it untouched. Conflicting workspace identities remain excluded.

Each `session/new` uses the absolute `cwd` from the request and creates fresh wiring, a live route slot, and a permission owner. Two sessions never share these objects. The session ID is the JSONL filename. `session/resume` locates it in the same state directory and requires a matching `cwd`. On stdin EOF, the process shuts down the connection, supervisor tasks clean up still-registered resources, and stderr logs one line:

```text
acp_shutdown live_owned_resources=0
```

Neither this line nor tracing logs API keys, headers, or MCP environment values.

## Workspaces, MCP, and Helper

Namespaces, writable roots, and helper configuration come from config, never from request `_meta`:

```toml
[acp]
active_profile = "local"
# Optional: HTTPS secure login entry explicitly configured by the deployer;
# cannot be overridden by session requests or client metadata.
# secure_entry_url = "https://login.example.com/authorize"

[[acp.workspace_profiles]]
name = "local"
namespace = "native"
# writable_roots = ["/absolute/extra"]

[acp.helper]
program = "tandrio-acp-helper"
# args = []
# shared_root = "/absolute/helper-root"
```

`native` and `local` use the shared local filesystem. Other namespaces require the deployer to configure a private workspace service and trusted roots; the service must run inside the target workspace's namespace. The launcher below is supplied by the deployer to enter that namespace and start `tandrio-acp-workspace`, and its arguments are never taken from session requests or client `_meta`:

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

Read roots and write roots for the service are configured independently by the deployer; the session root must pass validation by both config and the service, and remote paths are never proven against same-named files on the agent's local host. The helper launcher must enter the same remote namespace and forward the `--workspace-root` argument appended by the agent. When a helper is configured, v2 connections or connections without a client terminal execute commands remotely via the helper; when no remote execution channel is available, commands fail explicitly without falling back to local execution.

Directory responses from the workspace service must be `{"entries": [...]}` where each entry has a non-empty `path` and `kind` (`file`, `directory`, or `symlink`); an empty directory returns an empty array. Entries must be direct children of the listed directory as either absolute paths or single relative names, with no `..` components or duplicates. Extra fields are allowed; missing required fields, unknown kinds, or out-of-bounds entries fail the directory request rather than being treated as an empty directory or regular file. Successful write responses must include a non-empty `operationId` (`operation_id` is also accepted) and may omit a post-write snapshot; if both names appear, their values must match. Directory or write responses carrying a non-empty `error` or `isError: true` are never treated as success. Any dispatched write that receives an error or invalid receipt is treated as uncertain, and the affected path is quarantined against automatic overwrites; whether an uncertain result can be reconciled depends on backend capabilities. Third-party workspace services must adhere to these response contracts; legacy permissive responses are no longer accepted as success.

`[acp.limits]` can override per-connection budgets in bytes or milliseconds; omitted fields use `ServerLimits::default()`. Invalid zero values fail at startup.

Sensitive prompts send `secure_entry_url` only when the client advertises URL elicitation and the deployer has configured a valid `secure_entry_url`. Otherwise the request is explicitly rejected rather than collecting secrets via ordinary forms or chat. A client agreeing to open the URL does not mean login is complete, nor does that reply return credentials; credentials still come through the actual login flow.

`mcpServers` passed in `session/new` adds per-session model MCP servers. It cannot replace an existing server of the same name from `config.toml`, nor can it change its role to helper. Servers in `config.toml` under `[mcp_servers]` continue to launch under standard stdio / HTTP rules.

The helper is a private shell-state channel, not a model tool. Build the helper binaries first:

```bash
cargo build -p tandrio --bin tandrio-acp-helper --bin tandrio-acp-workspace
```

`program` may be an absolute path or relative to the directory containing `config.toml`. When `shared_root` is set, terminal state on the same machine lives in that directory, which must not lie inside the workspace. Without a helper, shared local filesystems still use a workspace-private terminal root. Terminal-only remotes without a helper have no private `cwd` / `exports` and do not provide split stdout/stderr logs. See [helper.md](helper.md) for details.

## Client Capability Fallbacks

Missing client capabilities fall back without dropping features:

| Missing client capability | Behavior |
| --- | --- |
| `fs.readTextFile` / `fs.writeTextFile` | Local profiles use the local filesystem. Remote profiles use the configured workspace service; client text reads/writes also require service path-identity validation. |
| `terminal` | `terminal/*` is not sent to the client. Shared local workspaces run local commands; remote workspaces use the configured same-namespace helper and explicitly reject commands if no helper is configured. |
| Image input, or model rejects images | `initialize` advertises prompt image capability as unsupported, and image blocks are rejected before reaching the model. |
| `elicitation` form / url | `elicitation: {}` is not treated as supporting both. Ordinary questions fall back to continuable follow-up prompts; secrets never use chat or forms. |
| v1 `session` compaction / notice / boolean | Undeclared markers are omitted. Boolean config options become equivalent selects for v1 clients that do not declare boolean support. |
| Experimental methods (fork, providers, MCP-over-ACP, subagents) | Not sent unless negotiated by both sides. |
| Protocol version 2 | Stays on v1 message shapes unless version 2 is requested. |

This guide covers agent startup, configuration, and capability fallbacks. See [helper.md](helper.md) for private helper internals, [compatibility.md](compatibility.md) for SDK/schema compatibility details, and [interop.md](interop.md) for automated verification scope and unverified areas (including real IDE integration).
