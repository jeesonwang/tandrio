# ACP Interoperability and Verification Status

Verification tiers are not interchangeable: passing a lower tier does not imply that a higher tier—especially real IDE integration—has passed.

## Verification Tiers

| Tier | What it is | What it is not |
| --- | --- | --- |
| `driver/mock` | `scripts/tests/test_acp_interop.py` driving NDJSON over subprocess pipes | Not `tandrio`, not the official SDK, not an IDE |
| `sdk-reference` | In-repo `crates/acp/examples/reference_client.rs`, using locked SDK `3.3.0` (`Client.builder()` / `Client.v2()`) over `ByteStreams` | Not an official standalone SDK CLI; its duplex fixture unit tests verify client contract only |
| `real-agent` | The reference client or `scripts/acp_interop.py` (`full` scenario) talking to `tandrio --acp` over stdio | Not an IDE UI and not a live model provider |
| `real-ide` | End-to-end prompts and tool execution inside a real editor (Zed, Cursor, VS Code) | Not source inspection, extension activation, or mock drivers |

Current pinned ACP dependencies are `agent-client-protocol 3.3.0` and `agent-client-protocol-schema 1.11.0`; negotiated wire protocol versions are `1` and `2`.

## Automated Verification Harnesses

### 1. Transport Driver (`driver/mock`)

```bash
python3 -m unittest discover -s scripts/tests -p test_acp_interop.py
```

Exercises the Python NDJSON interop driver and rejects unknown scenarios before spawning a binary.

### 2. End-to-End Agent Harness (`real-agent`)

```bash
python3 scripts/acp_interop.py --binary target/debug/tandrio --protocol 1 --scenario full
python3 scripts/acp_interop.py --binary target/debug/tandrio --protocol 2 --scenario full
```

Runs against a temporary workspace and `--acp-state-dir` with a local `auth_scheme = "none"` chat-completions fixture (no user credentials). Expected v1 vs v2 behavior:

- **Protocol v1**: With `fs.readTextFile` and `fs.writeTextFile` advertised, `read_file` reads the client's unsaved editor buffer via `fs/read_text_file` (`buffer_source: unsaved`, `fs_reads: 1`).
- **Protocol v2**: Does not call v1 client filesystem RPCs; `read_file` reads from disk (`buffer_source: disk`, `fs_reads: 0`), which does not prove v2 unsaved-buffer support.
- **Resume & shutdown**: Neither protocol re-executes prompts on `session/resume` (v2 uses `replayFrom: {type: start}`), and both exit cleanly with `acp_shutdown live_owned_resources=0`.
- **Not covered by `full`**: 4-choice permission UI, terminal execution, model switching, image inputs, and thinking/effort toggles (`read_file` does not prompt for permission).

### 3. SDK Reference Client (`sdk-reference` against `tandrio --acp`)

```bash
cargo build --offline -p acp --example reference_client
cargo test --offline -p acp --example reference_client
```

`crates/acp/examples/reference_client.rs` connects over stdio to `tandrio --acp` using the local keyless fixture without advertising `fs/*` or `terminal/*` callbacks:

- **Protocol v1**: Covers `new`, `authenticate`, `prompt`, `list`, `resume`, `load`, and `close`.
- **Protocol v2**: Covers `new`, `auth/login`, `prompt`, `list`, `resume` (`replayFrom: start`), and `close` (`v2` has no `load`).
- **Sampling & lifecycle**: Verifies only one model request is issued for the prompt (none on `resume`/`load`), and v2 waits for an `idle` `stopReason` before advancing steps.
- **Scope caveat**: The example's built-in duplex fixture unit tests verify only the client-side SDK contract (`typed_steps_completed_not_interop`), not `tandrio --acp`.

## Not Yet Verified

- **Real IDE integration (`real-ide`)**: End-to-end prompts, tool calls, 4-choice permission prompts, cancellation, unsaved editor buffers, terminal execution, model switching, and `session/load` / `session/resume` have not been verified in a real IDE (Zed, Cursor, or VS Code).
- **Real model providers**: Automated harnesses run against a local `auth_scheme = "none"` fixture rather than live model providers covering text, tools, images, and thinking controls.
- **Remote deployments and terminal-only remotes**: Real remote namespace deployments of `tandrio-acp-helper` / `tandrio-acp-workspace` and terminal-only remote setups have not been verified end to end.
