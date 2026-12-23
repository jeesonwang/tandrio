<div align="center">

# Tandrio

**A thin, hackable CLI coding assistant written in Rust.**

[English](README.md) | [简体中文](README.zh-CN.md)

[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Rust 1.88](https://img.shields.io/badge/rust-1.88.0-orange.svg)
![Platform](https://img.shields.io/badge/platform-macOS%20%7C%20Linux-lightgrey.svg)

</div>

Tandrio is a terminal-first Rust coding agent for local repositories. It helps
you inspect, edit, and run code in a workspace. Use the interactive TUI for
guided development, `tandrio -p "..."` for scripts and CI, or ACP to connect
the agent to an editor client such as Zed.

Tandrio supports Chat Completions, Responses, and Messages endpoints,
including local models. MCP servers, skills, subagents, session resume, and
rewind are built in.

[Why Tandrio?](#why-tandrio) ·
[Install](#install) ·
[Quick start](#quick-start) ·
[Configuration](#configuration) ·
[Documentation](#documentation) ·
[Architecture](#architecture) ·
[Development](#development) ·
[Contributing](#contributing) ·
[License](#license)

## Why Tandrio?

Tandrio is designed around bounded tool execution, current-file checks, and
recoverable sessions.

- **Keep edits current.** `edit_file` does not require a prior read, but it rejects an edit when a file read by the model has changed since the last read or write. `write_file` requires a complete `read_file` result before overwriting an existing file. Read evidence survives resume and compaction.
- **Stay in control of long turns.** Queue a follow-up, steer the current turn, or interrupt a task without losing the session.
- **Recover without starting over.** Compaction, rewind, and resume preserve the useful history of long coding tasks while keeping tool calls paired with their results.
- **Bound the tool loop.** Repeated identical calls and no-op commands trigger a stuck-loop guard. A turn limit is available when you need one.
- **Run with safe defaults.** The workspace write boundary still applies under `--bypass`. File tools deny `.env`, keys, and `.ssh` by default. MCP servers come from personal configuration and do not inherit the model API key. Loading a skill reads its `SKILL.md` without running scripts.

> [!NOTE]
> macOS and Linux are supported. Windows is not a first-class target.

## Install

**macOS · Linux**

```bash
curl -fsSL https://raw.githubusercontent.com/jeesonwang/tandrio/main/scripts/install/install.sh | sh
```

The install script downloads the prebuilt release archive (`tandrio`, `tandrio-acp-helper`, `tandrio-acp-workspace`), verifies its SHA-256 against `SHA256SUMS.txt`, and installs into `~/.local/bin` (override with `--dir <path>` or `TANDRIO_INSTALL_DIR`).

- **Pin a version**: `curl -fsSL https://raw.githubusercontent.com/jeesonwang/tandrio/main/scripts/install/install.sh | sh -s -- --version v0.1.0`
- **Build from source via installer**: `curl -fsSL https://raw.githubusercontent.com/jeesonwang/tandrio/main/scripts/install/install.sh | sh -s -- --source`

> [!NOTE]
> Prebuilt Linux binaries target `glibc 2.35+` (Ubuntu 22.04+ / Debian 12+). On Alpine/musl or older distributions, pass `--source`. On Windows, run the installer inside WSL2.

### Build from source

Requirements:

- Rust **1.88.0** (pinned by [`rust-toolchain.toml`](rust-toolchain.toml); `rustup` installs it automatically; only needed when building from source)
- `rg` ([ripgrep](https://github.com/BurntSushi/ripgrep)) on `PATH` for the `grep` tool (`RG_BIN_PATH` overrides the binary)
- An API key for an OpenAI-compatible or Anthropic Messages endpoint (not needed for unauthenticated local servers: set `auth = "none"`)

```bash
git clone https://github.com/jeesonwang/tandrio.git
cd tandrio
cargo install --path crates/tandrio
```

`cargo install --path crates/tandrio` works from any local checkout (`[patch.crates-io]` is configured in the root `Cargo.toml`).

Or run directly from a checkout:

```bash
cargo run -p tandrio -- [OPTIONS] [PROMPT]
```

> Upgrading from a build before the rename? See [docs/upgrading.md](docs/upgrading.md).

## Quick start

```bash
export TANDRIO_API_KEY=...
tandrio                                   # interactive session
tandrio "what does this crate do?"        # interactive, with a first prompt
tandrio -p "summarize src/lib.rs"         # headless one-shot
tandrio --bypass -p "list the top-level modules"
tandrio --resume                          # resume the latest session for this cwd
```

Interactive mode needs a TTY on stdin and stdout; otherwise use `-p`. Type `/` for the slash overlay and `/help` for shortcuts.

### Common flags

| Flag | Meaning |
| --- | --- |
| `-p` / `--print` | Headless: run one prompt, print the final assistant text, exit |
| `--accept-edits` | Auto-allow writes; bash still confirms |
| `--auto` | Run verified actions, review eligible operations with AI, and ask when required |
| `--bypass` / `--yolo` / `--always-approve` | Skip write / replace / bash confirmation (hard deny rules and the write boundary still apply) |
| `--resume [id]` | Resume the latest session for this cwd, or a specific id |
| `--max-turns N` | Stop after the Nth model sample that still returns tool calls (unlimited by default) |
| `--api` | `chat_completions` (default), `responses`, or `messages` |
| `--base-url` / `--model` | Endpoint and model id |
| `--context-window TOKENS` | Local context budget used for auto-compaction |
| `--max-completion-tokens TOKENS` | Maximum output tokens per response |
| `--auto-compact-threshold PERCENT` | Compact at this share of the context window (default 85) |
| `--log-file PATH` | Send redacted diagnostics to this file instead of the rolling logs and diagnostic stderr output |
| `--acp` | Speak ACP on stdio instead of the TUI or `-p` |
| `--acp-state-dir PATH` | Absolute directory for ACP config and session files (requires `--acp`) |
| `--acp-login` | Read one provider credential from the controlling terminal |
| `--provider NAME` | Provider selected for `--acp-login` |
| `--config PATH` | Explicit config file used by `--acp-login` (does not read home config) |
| `-V` / `--version` | Print version information |

Run `tandrio --help` for the full list.

### Editor integration (ACP)

`tandrio --acp` is the editor agent; stdout carries only ACP JSON. See [docs/acp/usage.md](docs/acp/usage.md) for the Zed setup, and [docs/acp/interop.md](docs/acp/interop.md) for what has and has not been verified. A real IDE has not been verified yet.

## Configuration

Priority: **CLI flags > `TANDRIO_*` env > `~/.tandrio/config.toml` > model discovery > built-in defaults.** The API key is never a CLI flag; it comes from `TANDRIO_API_KEY` or `api_key` in the toml.

Minimal `~/.tandrio/config.toml`:

```toml
api = "chat_completions"          # or "responses" / "messages"
base_url = "https://api.openai.com/v1"
api_key = "..."
model = "gpt-5"
```

| Env | Default |
| --- | --- |
| `TANDRIO_API_KEY` | (required unless `auth = "none"`) |
| `TANDRIO_BASE_URL` | `https://api.openai.com/v1` |
| `TANDRIO_MODEL` | `gpt-5` |
| `TANDRIO_CONTEXT_WINDOW` | `discovered or unknown` |
| `TANDRIO_MAX_COMPLETION_TOKENS` | `8192` |
| `TANDRIO_AUTO_COMPACT_THRESHOLD` | `85` |
| `TANDRIO_HOME` | `~/.tandrio` (overrides the directory used for `config.toml`, `sessions/`, `skills/`, and `agents/`) |
| `RUST_LOG` | INFO and above by default. Use `off` to disable diagnostic logging. |

Diagnostics go to `~/.tandrio/logs/tandrio.<date>.<pid>.log` by default. Set `TANDRIO_HOME` to change the root. ACP uses `.tandrio/logs/` under its state directory. Logs rotate at local midnight or 10 MiB, with up to five files per process and cleanup after five calendar days. Each line is a JSON object. Search for `"event":"prefix_drift"` to find prompt cache warnings. They stay out of the TUI. An explicit `--log-file` keeps the existing text format.

Use `session_id` and `turn_id` to follow a turn. Match `request_id` across retries, completion, and cache usage. For preparation timing and normal cache resets, run `RUST_LOG=tandrio::request=debug,tandrio::prompt_cache=debug,sampler::request=debug tandrio`. See [diagnostics](docs/diagnostics.md) for timing definitions and log fields.

Named providers, model lists, permission rules, MCP servers, and skills paths are all documented in [docs/configuration.md](docs/configuration.md).

In the TUI, `/model <id>` switches directly for the current session, reports `model: <label>` on success, and does not call the old model. Discovery can update later requests, while models discovered from the same directory do not add picker rows. `/context` shows estimated usage, remaining capacity, reserved output, and an independent prompt-cache hit rate. `/status` keeps configuration rows and the effective prompt-cache switch. When a window is unknown, requests are still sent and you can use `/compact` manually or recover after an explicit context overflow.

> [!WARNING]
> There is no OS sandbox. `bash` can read paths that the file tools deny (including `.env`) and write outside the workspace. Review commands before approving, and set `[workspace] bash_requires_sandbox = true` if you want bash denied when no sandbox exists. See [docs/configuration.md](docs/configuration.md).

## Documentation

| Topic | Doc |
| --- | --- |
| Interactive usage, slash commands, compaction, rewind | [docs/usage.md](docs/usage.md) |
| User guide and keyboard shortcuts | [docs/user-guide.md](docs/user-guide.md) |
| Full configuration reference, providers, permissions, sessions | [docs/configuration.md](docs/configuration.md) |
| MCP servers | [docs/mcp.md](docs/mcp.md) |
| Skills | [docs/skills.md](docs/skills.md) |
| Subagents | [docs/subagents.md](docs/subagents.md) |
| ACP editor integration | [docs/acp/usage.md](docs/acp/usage.md) |
| Crate graph and internals | [docs/architecture.md](docs/architecture.md) |
| Upgrading after the rename | [docs/upgrading.md](docs/upgrading.md) |

## Architecture

Tandrio is a Cargo workspace of small crates with one-way dependencies. The session UI and `-p` talk to the agent only through `SessionHandle`; protocol conversion stays in the sampler.

```mermaid
flowchart BT
  protocol[protocol]
  skills[skills]
  sampler --> protocol
  tools --> protocol
  tools --> skills
  mcp --> tools
  agent --> tools
  agent --> skills
  chat --> protocol
  chat --> tools
  shell --> agent
  shell --> chat
  shell --> sampler
  shell --> mcp
  acp --> shell
  bin["tandrio (binary)"] --> acp
  bin --> shell
```

| Crate | Role |
| --- | --- |
| `protocol` | Protocol-agnostic conversation types; encoders for the three API shapes |
| `skills` | Skill discovery, frontmatter parsing, and template expansion |
| `sampler` | HTTP + SSE client, retry only before output |
| `tools` | `Tool` trait, built-in tools, permission handling |
| `mcp` | MCP stdio / HTTP client and runtime |
| `agent` | Agent definition, system prompt, `AGENTS.md` |
| `chat` | Session state, JSONL persistence, compaction, rewind |
| `shell` | Session actor, turn loop, and subagent orchestration |
| `acp` | Agent Client Protocol (ACP) gateway and session transport |
| `tandrio` | CLI, config, session UI, headless mode, ACP binaries |

Details in [docs/architecture.md](docs/architecture.md).

## Development

```bash
cargo fmt
cargo test --workspace
```

Integration tests live in each crate's `tests/` directory (SSE fixtures, tool behavior, persistence, cancel, session UI).

## Contributing

Issues and pull requests are welcome. Before opening a PR, please run `cargo fmt` and `cargo test --workspace`, and keep changes focused. Library crates must not depend upward on the binary crate (see the [crate graph](docs/architecture.md)).

## Security

Please report vulnerabilities privately to the maintainers rather than through a public issue.

## License

[MIT](LICENSE) — see the [`LICENSE`](LICENSE) file.
