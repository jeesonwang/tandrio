# Private Command-State Helper

`tandrio-acp-helper` is a workspace-private MCP server with a fixed role of `WorkspaceHelper`. It does not enter the model tool catalog and does not count against the 512-tool per-session cap. The model never sees these tools:

| Tool | Purpose |
| --- | --- |
| `tandrio_helper_prepare` | Check sandbox and trusted root, then create a private job |
| `tandrio_helper_start` | Launch a prepared job inside the helper's namespace |
| `tandrio_helper_status` | Query real process status and typed exit result |
| `tandrio_helper_output` | Read raw stdout / stderr bytes by cursor |
| `tandrio_helper_state` | Read private `cwd` and `exports` |
| `tandrio_helper_kill` | Terminate the job process |
| `tandrio_helper_release` | Delete the job after process exit is confirmed |
| `tandrio_helper_heartbeat` | Refresh the connection lease |

Callers reuse the existing MCP client. Do not create a second MCP client, and do not assume the agent's local temporary directory is visible on a remote host. Remote deployments read state and output exclusively through the explicitly configured helper MCP server. When running on the same host with an explicitly configured `shared_root`, private files may be read directly.

## Preparation and Execution

`prepare` runs the same sandbox check as the local command backend. `SandboxRequirement::Required` fails immediately without creating a job when no OS sandbox is available. Neither ACP confirmations nor client terminal capability substitutes for an OS sandbox.

On success, `prepare` returns `program`, `args`, `cwd`, and an opaque job ID. `args` contains only the job ID — never `exports`, environment values, or headers. `exports` stays in the helper process's private state and can only be read via `tandrio_helper_state`. Each job ID is bound to the connection lease, `ExecutionOwner`, namespace, and an unguessable job token; `exec`, `output`, `state`, and `kill` verify this binding, so another namespace or job ID cannot access the state.

For remote workspaces, the agent passes the root directory from trusted config to the helper. The helper pins the root directory identity and launches the shell using an already-opened directory handle, preventing a path swap after validation from redirecting the initial `cwd` elsewhere. This check is not an OS sandbox; user-authorized shell commands still run with that user's system permissions.

Job directories use mode `0700`, while manifests, sockets, stdout/stderr logs, and state files use `0600`. Debug logs, diagnostics, and session JSONL record only key names or lengths — never `exports`, secrets, or header values.

## Leases and Cleanup

The client sends a heartbeat every 5 seconds. Missing heartbeats for 30 seconds expires the lease and reclaims unreleased jobs. Parent-process death and stdin EOF also trigger cleanup. Cleanup waits for managed processes to actually exit; if process exit or remote RPC status cannot be confirmed, the resource remains tracked in an unconfirmed state for subsequent cleanup rather than reporting success. Cleanup is idempotent.

Containerized environments need a PID 1 capable of reaping orphaned processes (such as `docker run --init`). If PID 1 does not reap children, exited command descendants can remain in the container as zombies.

## Terminal-Only Remotes (Without Helper)

Standard terminal-only remotes lack this side channel. They have no private shell state and no split stdout/stderr logs. Client terminal capability only means the client can open a terminal — it does not prove an OS sandbox and cannot preserve `cwd` / `exports` across commands. Do not treat a terminal-only remote as providing private state or split logs.

When a v1 client declares `terminal` and a remote helper is configured, the client must execute the returned program and opaque arguments in the helper's namespace. On v2 connections, or when the client lacks `terminal`, the agent executes via the helper's `start`/`status` private channel. See [interop.md](interop.md) for current verification coverage and unverified scenarios.
