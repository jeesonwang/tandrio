# Architecture

```text
tandrio/
├── Cargo.toml                 # workspace: members, shared deps
├── Cargo.lock
├── rust-toolchain.toml        # pin 1.88.0 + rustfmt/clippy
├── rustfmt.toml
├── crates/                    # all library + binary crates
│   ├── protocol/
│   ├── sampler/
│   ├── tools/
│   ├── mcp/
│   ├── skills/
│   ├── agent/
│   ├── chat/
│   ├── shell/
│   └── tandrio/             # the `tandrio` binary
└── docs/
    └── superpowers/
        ├── specs/             # MVP design
        └── plans/             # implementation plan
```

Each crate is `src/` plus crate-level `tests/` (integration tests next to the library, not under `src/`).

## Crate graph

Dependencies go one way. Do not reverse an arrow.

Library crates:

```text
shell   → agent, chat, sampler,
                    mcp, tools, protocol
mcp     → tools, protocol
agent   → tools, protocol
tools   → protocol
chat    → protocol
sampler → protocol
```

The `tandrio` binary is the composition root: it depends on `shell` plus `agent` / `chat` / `sampler` / `mcp` / `protocol` / `tools` (CLI config, resume path, `AgentDefinition`, `PermissionHandle` impls). Library crates still must not depend upward on the binary.

```mermaid
flowchart BT
  protocol[protocol]
  sampler[sampler] --> protocol
  tools[tools] --> protocol
  mcp[mcp] --> tools
  mcp --> protocol
  agent[agent] --> tools
  agent --> protocol
  chat[chat] --> protocol
  shell[shell] --> agent
  shell --> chat
  shell --> sampler
  shell --> tools
  shell --> protocol
  shell --> mcp
  bin[tandrio] --> shell
  bin --> agent
  bin --> chat
  bin --> sampler
  bin --> protocol
  bin --> tools
  bin --> mcp
```

`PermissionHandle` is defined in `tools`. The binary crate injects the interactive or headless implementation into `SessionActor`. That is why `tandrio` depends on `tools` without forming a cycle.

## What each crate owns

| Crate | Role |
| --- | --- |
| `protocol` | Protocol-agnostic `ConversationItem` / `ConversationRequest`; `ApiBackend`, `AuthScheme`; encode to Chat Completions / Responses / Messages |
| `sampler` | `SamplerHandle` / `SamplerActor`, HTTP + SSE, retry-only-before-output |
| `tools` | `Tool` trait, `ToolBridge`, eight tools, `PermissionHandle` |
| `mcp` | MCP stdio/HTTP client, catalog, `McpRuntime` |
| `agent` | `AgentDefinition`, `AgentBuilder`, `Agent`, system prompt + `AGENTS.md` |
| `chat` | `ChatStateHandle` / actor, JSONL append, `build_request`, session paths |
| `shell` | `AgentHost`, `SessionActor`, turn loop (stationarity + optional `--max-turns`) |
| `tandrio` | CLI, config, session UI, headless `-p`, `tandrio --acp` |

### `crates/protocol`

Internal conversation types plus one encoder per backend. Session code never branches on API shape.

```text
src/
├── lib.rs
├── types.rs                          # ApiBackend, AuthScheme
├── error.rs
├── conversation.rs                   # ConversationItem, ConversationRequest
└── conversation/
    ├── chat_completions.rs
    ├── responses.rs
    └── messages.rs
tests/
├── chat_completions.rs
├── responses.rs
├── messages.rs
└── fixtures/{chat_completions,responses,messages}/
```

### `crates/sampler`

Outbound HTTP. `submit(request_id, ConversationRequest)` is fire-and-forget; every `SamplingEvent` carries `request_id`.

```text
src/
├── handle.rs / actor.rs / client.rs / config.rs / events.rs / retry.rs
└── stream/
    ├── chat_completions.rs
    ├── responses.rs
    └── messages.rs
```

### `crates/tools`

After permission preflight (parse, preview, deny, and prompts stay one-call-at-a-time in batch order), auto-allow reads (`read_file`, `list_dir`, `grep`) in the same batch overlap. Same-path writes/replaces are serialized; `bash` does not run concurrently with other mutating tools. Relative paths are relative to cwd. Default bash is available (confirm / `--bypass`); tool-layer path deny does **not** constrain the shell. There is no OS sandbox: `bash` can still read denied paths (including `.env`) and write outside the workspace. Set `[workspace] bash_requires_sandbox = true` to deny all bash when no sandbox is available (including under `--bypass`). `write_file` / `edit_file` are constrained to cwd and `writable_roots`; paths outside that workspace are hard-denied and `--bypass` cannot override the boundary. `/rewind` does not restore workspace files. Default sensitive Deny rules apply only to read/edit tools (`**/.env`, `**/*.pem`, `**/.ssh/**`, …). Permission rules are `deny > ask > allow`; a missing `action` is deny, and `tool = "read"` with no `pattern` denies every read. Ask preview and enumeration do not read file contents; approval or `--bypass` only authorizes that call’s exact canonical path (call-wide only when the rule has no `pattern`).

```text
src/
├── tool.rs / dispatch.rs / bridge.rs / permission.rs / preview.rs / paths.rs
├── serde_lenient.rs                  # string numbers / bools from models
├── schema.rs                         # generate_schema from Args types
├── shell_state.rs / tasks.rs
└── implementations/
    ├── read_file.rs / list_dir.rs / grep.rs
    ├── write_file.rs / edit_file.rs / bash.rs / task_output.rs / kill_task.rs
    └── mod.rs
```

### `crates/agent`

```text
src/
├── config.rs      # AgentDefinition, PermissionMode, PromptMode
├── builder.rs     # AgentBuilder; injectable ToolBridge
├── agent.rs       # rendered system prompt + Arc<ToolBridge>
└── prompt.rs      # builtin prompt, AGENTS.md from ~/.tandrio then cwd → git root
```

### `crates/chat`

One actor per session. Every item is appended to JSONL after a successful flush. Missing `ToolResult`s for dangling `tool_calls` are filled as `interrupted` on load and on every `build_request`. JSONL and usage meta share `SCHEMA_VERSION = 2`.

```text
src/
├── handle.rs / actor.rs / commands.rs
├── persist.rs / compact.rs / usage.rs
├── rewind.rs / rewind_txn.rs
└── session_id.rs   # cwd hash, UUIDv7 filenames, latest-by-mtime; rewind sidecar skipped
```

### `crates/shell`

Mailbox loop stays responsive. A `Prompt` spawns `RunningTurn`; `Cancel` / `Shutdown` are handled without inlining the whole turn.

```text
src/
├── host.rs         # AgentHost::new_session
└── session/
    ├── actor.rs / handle.rs / commands.rs / events.rs
    ├── spawn.rs / turn.rs / tool_calls.rs / compact.rs
    ├── rewind_cmd.rs / rewind_state.rs
    └── mod.rs      # RunningTurn, TurnCtx
```

### `crates/tandrio` (binary)

```text
src/
├── main.rs / lib.rs / cli.rs / config.rs
├── session_ui.rs / input.rs / permission_ui.rs
└── headless.rs / permission_headless.rs
```

Runtime path:

```text
CLI  ─┬─ (no -p) → SessionUi
      └─ -p      → Headless
            both use SessionHandle only
              send(Prompt | Cancel | Shutdown)
              subscribe() → mpsc SessionEvent   (exactly once, before first Prompt)
            permission via injected PermissionHandle, not SessionEvent
                    │
                    ▼
              AgentHost::new_session
                    │
                    ▼
              SessionActor mailbox
                Prompt → spawn RunningTurn
                  ChatStateHandle::build_request
                  SamplerHandle::submit
                  execute_tool_calls (PermissionHandle → ToolBridge)
                  persist ToolResult, loop (stationarity / --max-turns)
```

## Runtime files

```text
~/.tandrio/                         # or $TANDRIO_HOME
├── config.toml                       # MCP servers, [skills], [[providers]], and [[models]] live here
├── skills/                           # user-level skills (each dir has SKILL.md)
└── sessions/
    └── <16-hex cwd hash>/
        └── <uuidv7>.jsonl
            (+ <uuidv7>.jsonl.rewind_points sidecar, not listed as a session)

# also discovered, when present:
<repo>/.tandrio/skills/
<repo>/.agents/skills/
~/.agents/skills/
```

`AGENTS.md` files from `~/.tandrio/` (or `$TANDRIO_HOME`) then git root down to cwd are concatenated into the system prompt (cwd only if there is no git root). Only the filename `AGENTS.md` is recognized. When a tool first visits a directory outside that startup chain, Tandrio injects a path-only system reminder if a git root exists and the file is not gitignored; the model reads the file if it applies. `Claude.md` / extra rule dirs are not scanned.
