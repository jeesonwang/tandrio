# Architecture

```text
tandrio/
├── Cargo.toml                 # workspace: members, shared deps
├── Cargo.lock
├── rust-toolchain.toml        # pin 1.88.0 + rustfmt/clippy
├── rustfmt.toml
├── crates/                    # all library + binary crates
│   ├── protocol/
│   ├── skills/
│   ├── sampler/
│   ├── tools/
│   ├── mcp/
│   ├── agent/
│   ├── chat/
│   ├── shell/
│   ├── acp/
│   └── tandrio/             # the `tandrio` binary (plus ACP helpers)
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
acp     → shell, agent, chat, sampler, mcp, tools, protocol
shell   → agent, chat, sampler, mcp, skills, tools, protocol
mcp     → tools, protocol
agent   → skills, tools, protocol
tools   → skills, protocol
chat    → tools, protocol
sampler → protocol
```

The `tandrio` binary is the composition root: it depends on `acp` and `shell` plus `agent` / `chat` / `sampler` / `mcp` / `skills` / `protocol` / `tools` (CLI config, resume path, `AgentDefinition`, `PermissionHandle` impls). Library crates still must not depend upward on the binary.

```mermaid
flowchart BT
  protocol[protocol]
  skills[skills]
  sampler[sampler] --> protocol
  tools[tools] --> protocol
  tools --> skills
  mcp[mcp] --> tools
  mcp --> protocol
  agent[agent] --> tools
  agent --> skills
  agent --> protocol
  chat[chat] --> protocol
  chat --> tools
  shell[shell] --> agent
  shell --> chat
  shell --> sampler
  shell --> tools
  shell --> skills
  shell --> protocol
  shell --> mcp
  acp[acp] --> shell
  acp --> agent
  acp --> chat
  acp --> sampler
  acp --> mcp
  acp --> tools
  acp --> protocol
  bin[tandrio] --> acp
  bin --> shell
  bin --> agent
  bin --> chat
  bin --> sampler
  bin --> skills
  bin --> protocol
  bin --> tools
  bin --> mcp
```

`PermissionHandle` is defined in `tools`. The binary crate injects the interactive or headless implementation into `SessionActor`. That is why `tandrio` depends on `tools` without forming a cycle.

## What each crate owns

| Crate | Role |
| --- | --- |
| `protocol` | Protocol-agnostic `ConversationItem` / `ConversationRequest`; `ApiBackend`, `AuthScheme`; encode to Chat Completions / Responses / Messages |
| `skills` | Skill discovery, YAML frontmatter parsing, and bounded template expansion |
| `sampler` | `SamplerHandle` / `SamplerActor`, HTTP + SSE, retry-only-before-output |
| `tools` | `Tool` trait, `ToolBridge`, built-in tools, `PermissionHandle` |
| `mcp` | MCP stdio/HTTP client, catalog, `McpRuntime` |
| `agent` | `AgentDefinition`, `AgentBuilder`, `Agent`, system prompt + `AGENTS.md` |
| `chat` | `ChatStateHandle` / actor, JSONL append, `build_request`, session paths |
| `shell` | `AgentHost`, `SessionActor`, turn loop (stationarity + optional `--max-turns`), subagents |
| `acp` | Agent Client Protocol (ACP) gateway, client FS/terminal bridges, session transport |
| `tandrio` | CLI, config, session UI, headless `-p`, `tandrio --acp`, ACP helper binaries |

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

Permission preflight parses and previews calls, evaluates rules, and requests approval. Automatically allowed reads (`read_file`, `list_dir`, `grep`) in the same batch can overlap. Same-path writes are serialized, and mutating `bash` calls run under an exclusive lock.

The `edit_file` preview and write paths use the same matching routine. LF and CRLF match interchangeably. Replacement lines follow the ending at the match, and text outside the match keeps its original bytes.

Local Bash commands start in a new Unix session with no controlling terminal. The shell leads its own process group so Tandrio can stop its descendants on exit, cancellation or timeout. This also applies to the local native ACP backend. When a killed process does not exit within two seconds, a separate thread waits for it. A cleanup retry checks for both a completed reap and an absent process group.

In sessions with persistent task storage, Bash waits for the task metadata write before confirming a background launch. If the write fails, Tandrio attempts to stop the command and reports the failure. On restart, Tandrio probes saved local process groups without sending termination signals.

A child records its pending result before publishing completion. The actor and event stream share a single journal entry for the turn. An acknowledgement follows a successful history append, including an abbreviated notice when the full result exceeds the content budget. If both writes fail, the journal entry remains available for recovery.

Bash preflight evaluates Read and Edit rules for statically identifiable accesses and checks known writes against the configured workspace boundary. Rules use `deny > ask > allow`. The default sensitive rules cover paths such as `**/.env`, `**/*.pem`, and `**/.ssh/**`. Explicit Deny and verified write-boundary violations apply in all permission modes. AUTO requires a one-time host confirmation for dangerous operations or incomplete analysis.

Bash runs without an OS sandbox, so arbitrary subprocess access can extend beyond the paths identified during preflight. Set `[workspace] bash_requires_sandbox = true` to deny Bash when a sandbox is unavailable, including under `--bypass`. The `write_file` and `edit_file` tools enforce the workspace and `writable_roots` boundary. `/rewind` restores conversation history only.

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
├── agents/                           # user-level custom agent roles (<role>.md)
├── worktrees/                        # managed Git worktrees (--worktree, /new, /fork, `tandrio worktree`)
│   └── <8-hex>/
│       └── <repo-name>/
└── sessions/
    └── <16-hex cwd hash>/
        ├── <uuidv7>.jsonl
        │   (+ sidecars such as <uuidv7>.jsonl.meta.json and <uuidv7>.jsonl.rewind_points, not listed as sessions)
        └── subagents/
            └── <parent-uuidv7>/      # child agent transcripts and metadata

# also discovered, when present:
<repo>/.tandrio/skills/
<repo>/.agents/skills/
~/.agents/skills/
<repo>/.tandrio/agents/
<repo>/.agents/agents/
~/.agents/agents/
```

`AGENTS.md` files from `~/.tandrio/` (or `$TANDRIO_HOME`) then git root down to cwd are concatenated into the system prompt (cwd only if there is no git root). Only the filename `AGENTS.md` is recognized. When a tool first visits a directory outside that startup chain, Tandrio injects a path-only system reminder if a git root exists and the file is not gitignored; the model reads the file if it applies. `Claude.md` / extra rule dirs are not scanned.
