# ACP SDK and Schema Compatibility

Pinned dependency set (crates.io, not tracking `main`):

| Component | Version | Source |
| --- | --- | --- |
| `agent-client-protocol` | `=3.3.0` | crates.io; VCS `199532c7433f1aec207dd0cada299901a5621ece` (`src/` matches candidate SDK `f5c0eef0972bbda8e75a151aeb088642911b3568` `src/agent-client-protocol/src`) |
| `agent-client-protocol-schema` | `=1.11.0` | crates.io; VCS `4cf3dd858c819fc3ab99ae53f76883ede0345a10` (exact dependency of the SDK manifest) |
| Protocol repo baseline | `24f3b07f44f043c617666c20208b093e919648ac` | Official schema documentation baseline (still numbered `1.11.0`, newer than the published crate) |
| Rust | `1.88.0` | `rust-version` of both crates; workspace `edition` remains `2021` |

The SDK crate version is distinct from the ACP protocol version. `ProtocolFlavor::V1` / `V2` correspond to schema `ProtocolVersion` `1` / `2`.

## Enabled Features

`stdio`, `unstable_protocol_v2`, `unstable_session_fork`, `unstable_llm_providers`, `unstable_mcp_over_acp`, `unstable_subagents`.

The blanket `unstable` feature is not enabled. Other features present in the published SDK that are intentionally disabled: `unstable_plan_operations`, `unstable_end_turn_token_usage`, `process`, `schemars`. The published schema also has `unstable_nes`, which SDK 3.3.0 does not re-export.

## Stable Methods

Aligned with `schema/v1/meta.json` and `schema/v2/meta.json` at the protocol baseline (unchanged between `4cf3dd8` and `24f3b07`):

| Surface | Methods |
| --- | --- |
| v1 Agent requests | `initialize`, `authenticate`, `logout`, `session/new`, `session/load`, `session/resume`, `session/list`, `session/close`, `session/delete`, `session/set_mode`, `session/set_config_option`, `session/prompt` |
| v1 Agent notifications | `session/cancel` |
| v1 Client requests | `session/request_permission`, `fs/read_text_file`, `fs/write_text_file`, `terminal/create`, `terminal/output`, `terminal/wait_for_exit`, `terminal/kill`, `terminal/release`, `elicitation/create` |
| v1 Client notifications | `session/update`, `elicitation/complete` |
| v2 Agent | `initialize`, `auth/login`, `auth/logout`, `session/new`, `session/resume`, `session/list`, `session/close`, `session/delete`, `session/set_config_option`, `session/prompt`, `session/cancel` |
| v2 Client | `session/request_permission`, `elicitation/create`; notifications `session/update`, `elicitation/complete` (no v1 `fs/*` or `terminal/*`) |
| Both | `$/cancel_request` |

## Stable Session Updates

- **v1 (14 variants)**: `user_message_chunk`, `agent_message_chunk`, `agent_thought_chunk`, `tool_call`, `tool_call_update`, `plan`, `available_commands_update`, `current_mode_update`, `config_option_update`, `session_info_update`, `usage_update`, `notice`, `compaction_update`, `compaction_summary_chunk`.
- **v2 (19 variants)**: `user_message_chunk`, `user_message`, `agent_message_chunk`, `agent_message`, `agent_thought_chunk`, `agent_thought`, `state_update`, `tool_call_content_chunk`, `tool_call_update`, `terminal_update`, `terminal_output_chunk`, `plan_update`, `available_commands_update`, `config_option_update`, `session_info_update`, `usage_update`, `notice`, `compaction_update`, `compaction_summary_chunk` (plus unrecognized `Other`, not counted among the 19).

## Included Experimental Types

| Feature | Official types / methods | Status |
| --- | --- | --- |
| `unstable_session_fork` | `session/fork` | Experimental. Once forked, the session is already created with the requested `cwd`, `additionalDirectories`, and `mcpServers`; no subsequent `load`/`resume` is needed. |
| `unstable_llm_providers` | `providers/list`, `providers/set`, `providers/disable` | Experimental. `set` replaces the full configuration for that provider. |
| `unstable_mcp_over_acp` | `mcp/message` | Experimental. Inner MCP errors are kept separate from outer ACP errors. |
| `unstable_subagents` | `subagent_update`, `session_message`, `session_message_chunk` | Experimental. Available in both v1 and v2. |

## Differences from the Protocol Baseline

Wire-level differences between published schema `1.11.0` (`4cf3dd8`) and baseline `24f3b07` (remaining diffs are `Eq` derives or comments and do not affect JSON):

| Item | Published `1.11.0` / SDK `3.3.0` | Baseline `24f3b07` specification |
| --- | --- | --- |
| `unstable_session_system_prompt` | Feature and types absent; SDK cannot forward it | Optional `systemPrompt` on `session/new`, `session/load`, `session/resume`, and `session/fork`. Omitting or `null` uses the agent's default instructions. Clients may send it only when advertised (`sessionCapabilities.systemPrompt` in v1, `session.systemPrompt` in v2). `mode` is required (`append` default; `override` also requires `systemPrompt.mode.override`). `content` is an array of content blocks. Unknown modes remain extensible and must return an error rather than being silently dropped. |
| v2 `capabilities.session: {}` | Identical wire type; crate docs list baseline methods as `session/new`, `session/prompt`, `session/cancel`, `session/update` | Baseline docs define `{}` as supporting `session/new`, `session/list`, `session/resume`, `session/close`, `session/prompt`, `session/cancel`, and `session/update`. Omitted or `null` still means no session surface. |
| v2 `git_patch` | Enum variant remains `git_patch` | Paths must be absolute (including `rename from` / `rename to` / `copy from` / `copy to`) without Git's `a/` or `b/` prefixes. `---` / `+++` use `/dev/null` for the absent side of additions/deletions. Special characters follow Git quoting rules. Omit commit metadata and mail envelopes. |
| v2 `state_update` | Wire shape unchanged (`running` / `idle` / `requires_action`) | Foreground work can start without a prompt (e.g. follow-up after a background task finishes) and reports the same state. Background activity during `idle` may still emit other `session/update` notifications without changing `idle`. |

Experimental surfaces intentionally excluded and not backfilled: `nes/*`, `document/did*`, v1 `plan_update` / `plan_removed`, v2 plan file/markdown variants and `plan_removed`, and end-turn token usage fields. The `items` shape of stable v2 `plan_update` is covered in fixtures.

v2 does not use v1 `fs/*` or `terminal/*`; in v2, file reads hit local disk directly (`fs/read_text_file` count is 0) rather than unsaved editor buffers. See [interop.md](interop.md) for verification scope.

## Local Projection Log Compatibility

Current builds can read legacy schema 1 `.projection` logs. On macOS, the first time a compressible ACP v2 terminal snapshot is persisted, the log is atomically upgraded to schema 2 alongside that entry. Both v1 and v2 ACP clients replay the restored terminal data. Other platforms use the same decode format and write new entries in plain format.

Older builds that only support schema 1 will reject upgraded logs; keep a backup of the session directory before upgrading if an older build still needs to read the history.

Normally, root-session tool-call IDs and persistent subagent IDs do not collide. If an existing history contains an exact collision between those two IDs, an ACP v1 client without native subagent support receives an error from `session/load` before replay updates are sent so duplicate tool-call IDs are not emitted into the same session. To recover, call `session/close` for that root session on the connection where `session/load` failed, and after it succeeds, either call `session/load` from an ACP v1 client with native subagents enabled or call `session/resume` from an ACP v2 client with `"replayFrom": {"type": "start"}`.

## Default Budgets

`ServerLimits::default()` (`crates/acp/src/limits.rs`):

| Budget | Default |
| --- | --- |
| Frame | `128 MiB` |
| Text | `2 MiB` |
| Metadata / reference notes | `4 MiB` |
| Blocks | `256` |
| Single image (raw) | `32 MiB` |
| Total attachments (raw) | `64 MiB` |
| Images | `20` |
| Resident sessions per connection | `16` |
| Parallel foreground turns | `4` |
| Outbound queue | `1024` items and `128 MiB` (with `32` items and `256 KiB` reserved for control/terminal events within the total limit) |
| Permissions / elicitations per session | `16` |
| Reverse RPCs per connection | `64` |
| ACP content resources | `512 MiB` |
| Short RPC / output idle | `30s` each |
| Cleanup | `5s` soft deadline, `30s` hard deadline |

## Error Codes

`ProtocolError` uses the standard JSON-RPC integers: parse error `-32700`, invalid request `-32600`, method not found `-32601`, invalid params `-32602`, internal error `-32603`, request cancelled `-32800`, authentication required `-32000`, resource not found `-32002`.

## Wire Verification

`SdkWireRig` exercises `Agent.protocol_router().with_v1(...).with_v2(...)`, typed responders, and in-memory `ByteStreams`. Bytes written by the agent become visible to the client only after `poll_flush`. Stock `ConnectTo` / `Channel` cannot observe application queues, raw transport queues, and batch aggregation, nor suppress payload traces or raw input echoed in parse errors. The locked SDK therefore lives under `vendor/acp-sdk/` with neutral admit / rollback / dispatch / flush hooks (quotas remain outside the SDK) and those leaks removed; see `vendor/acp-sdk/PATCHES.md`.

A v1 prompt flushes `user_message_chunk`, permission requests, and `agent_message_chunk` before the response carrying `stopReason`. A v2 prompt returns `messageId` first, then flushes `user_message`, `running`, permission requests, `agent_message_chunk`, and `idle` + `end_turn`. A v2 batch flushes one JSON array: `session/new` succeeds, unknown methods return `-32601`, and `session/cancel` notifications emit no response. An empty array `[]` returns invalid request `-32600`.
