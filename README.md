<div align="center">

# Tandrio

**A thin, hackable CLI coding assistant written in Rust.**

[English](README.md) | [简体中文](README.zh-CN.md)

[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Rust 1.88](https://img.shields.io/badge/rust-1.88.0-orange.svg)
![Platform](https://img.shields.io/badge/platform-macOS%20%7C%20Linux-lightgrey.svg)

</div>

Tandrio reads files, edits them, and runs commands in your git checkout. Run `tandrio` for a fullscreen terminal UI, or `tandrio -p "..."` for a headless one-shot (scripts and CI). It supports Chat Completions, Responses, and Messages endpoints (including local models), MCP, skills, subagents, and the Agent Client Protocol (ACP) for editors such as Zed.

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

Most coding agents ship the same feature list. The difference is how the agent loop behaves once it is running. Tandrio focuses on that.

- **It does not spin forever.** After 8 identical tool calls in a row, the harness tells the model it is stuck. At 16 it halts the turn (4 for no-op commands). You don't need a turn limit to stay safe.
- **No edits from memory.** `edit_file` refuses files the model has not read, or that changed since it read them (including your own edits in another window). Overwriting a file requires reading all of it first. This read evidence survives resume and compaction.
- **Tools start while the model is still streaming.** Built-in read calls (`read_file`, `grep`, `list_dir`) start as soon as their arguments are complete, before the reply finishes. Once any other call appears, it and everything after it wait for the full reply, so ordering is preserved. If the sample is retried, the early work is thrown away. Reads in a batch run in parallel. Writes to the same path, and `bash`, run serially.
- **Long sessions stay coherent.** Compaction keeps the latest request, about 16k tokens of recent work, `AGENTS.md`, running background tasks, and recently touched files. It never splits a tool call from its result. If compaction cannot shrink the context, auto-compaction turns itself off instead of looping. `/rewind` still reaches turns from before compaction.
- **Safe retries and recovery.** Requests are retried only before any output arrives, so you never get duplicated or half-written replies. Dangling tool calls are repaired on load. Rewind is journaled.
- **Steer without stopping.** While a turn runs, you can queue the next message or inject guidance at the next safe point, without cancelling the work in progress.
- **Safe defaults.** The workspace write boundary holds even under `--bypass`. `.env`, keys, and `.ssh` are denied to file tools by default. MCP servers come only from your personal config, never a repo's `.mcp.json`, and they do not inherit your model API key. Loading a skill only reads its `SKILL.md`. It never runs scripts, and frontmatter such as `allowed-tools` or `hooks` grants nothing.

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
| `--log-file PATH` | Write redacted diagnostic logs to this file instead of stderr |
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

Priority: **CLI flags > `TANDRIO_*` env > `~/.tandrio/config.toml` > built-in defaults.** The API key is never a CLI flag; it comes from `TANDRIO_API_KEY` or `api_key` in the toml.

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
| `TANDRIO_CONTEXT_WINDOW` | `256000` |
| `TANDRIO_MAX_COMPLETION_TOKENS` | `8192` |
| `TANDRIO_AUTO_COMPACT_THRESHOLD` | `85` |
| `TANDRIO_HOME` | `~/.tandrio` (overrides the directory used for `config.toml`, `sessions/`, `skills/`, and `agents/`) |
| `RUST_LOG` | (unset; standard `tracing` filter directive used with `--log-file`) |

Named providers, model lists, permission rules, MCP servers, and skills paths are all documented in [docs/configuration.md](docs/configuration.md).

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
