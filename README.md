# Tandrio

[English](README.md) | [简体中文](README.zh-CN.md)

A thin CLI coding assistant. Type `tandrio` in a git checkout to read files, edit them, and run commands. Interactive session UI by default; `-p` for headless one-shot.

Tandrio is a Cargo workspace of small crates. The session UI and `-p` talk to the agent only through `SessionHandle`. Protocol conversion stays in the sampler.

## Features

- Session UI (fullscreen TUI: slash overlay, Tab complete, single-key permission, token header; requires a TTY) and headless `-p`
- One endpoint config, three request shapes: Chat Completions, Responses, Messages
- Eight built-in tools: `read_file`, `list_dir`, `grep` (auto-allow); `write_file`, `search_replace`, `bash` (confirm); `get_task_output`, `kill_task` (auto-allow). `load_skill` is added only when the catalog has at least one model-invocable skill
- MCP stdio and Streamable HTTP servers from personal `~/.tandrio/config.toml` (default Ask; `/mcps` opens a centered modal of status, searchable and group-foldable; `/mcps reconnect <server>` reconnects when idle; `/mcp` is a hidden alias)
- Local skills from `.tandrio/skills`, `.agents/skills`, `~/.tandrio/skills`, and `~/.agents/skills` (`/skills` opens a centered modal, searchable and group-foldable; `/skills reload` rescans when idle, `/skills <name> [args]` or `/<name>` invokes; Space writes `[skills].disabled`)
- `--accept-edits` / `/accept-edits`: writes auto-allow, bash still confirms
- `--bypass` / `--yolo` / `--always-approve` and `/always-approve` skip confirmations (not hard Deny / write boundary)
- Permission prompt: `y` once / `a` this session / `n` deny
- Mid-turn text Enter queues, or steers when `/steer` is on, and does not draw a user bubble; `/steer` writes config; text Ctrl+Enter / Ctrl+O injects; empty Enter / Ctrl+Enter / Ctrl+O while a turn is running send-nows the queue head; `/queue` or empty ↑ reviews (`e` / `d` / `j` / `k` / Enter send now); Ctrl-C drops the queue, Send now only cancels the current turn
- `bash` keeps cwd and exports across calls; `background` / `block_until_ms`; streamed output
- `/compact` takes optional compaction instructions; full-replace compaction keeps the system prompt, the latest user message, a budgeted working tail from that turn (about 16k tokens of assistant/tool items), a fresh `AGENTS.md` reminder, and a continuation summary. Running background task ids and recently touched file paths are re-injected. Older tool output is dropped. Auto-compacts at 85% of the context window. After compaction, if tool output overflows the window again, at most one more compact in the same turn. When a compact deterministically fails to shrink, auto-compact stays off for the rest of the session until rewind, a model switch, or a manual `/compact`. Compaction only thins model context; `/rewind` can still return to pre-compaction user turns; workspace files stay unchanged
- `/rewind` opens a turn picker (latest selected); compacted turns stay rewindable. Workspace files stay unchanged
- `--resume` resumes the latest JSONL session for the current working directory that has a user turn
- macOS / Linux (Windows is not a first-class target)

## Subagents

A subagent has its own conversation. It shares the project directory and inherits the configuration and permissions in effect when it was created. It does not receive a copy of the parent's history. Depth is 1: a child cannot start another child. At most 4 runtimes stay resident, including a create that is still being admitted. Each segment allows 100 model sampling loops. A steer sent to a running child counts toward the current segment. A queued follow-up, or a turn started after the child is idle, gets its own 100.

The parent can call five subagent tools:

- `spawn_subagent` accepts an initial task and returns the child id. It does not wait for the work to finish.
- `send_subagent_message` sends a follow-up. `delivery` is `steer` or `queue` and defaults to `steer`. Steer enters the current turn at the next safe point and does not cancel it. Queue waits for a later turn.
- `wait_subagent` takes only a timeout. It returns ids and the current aggregate status, not the result text.
- `interrupt_subagent` cancels the current turn. It does not publish `Interrupted` and does not free the resident slot.
- `list_subagents` lists this session's children and their current status, without result text.

`wait_subagent` is not `get_task_output`. `get_task_output` waits only for background Bash. A positive timeout waits until every requested Bash task finishes. The default Bash timeout is 0. Subagent ids and Bash task ids are not interchangeable.

`wait_subagent` claims a backlog before it waits. A timeout of 0 returns immediately when nothing is waiting. The default timeout is 10000 milliseconds and the maximum is 300000. Each finished segment writes one notice into the parent transcript, even if more work is queued. That notice is the segment result. Wait, list, snapshot, and interrupt report the current aggregate status, which stays running while work remains. A parent notice does not wake the parent model.

An idle completed or failed runtime can be unloaded. A later send loads it again only when the original config rebuilds. If that rebuild fails, the error is `not_resumable`. After an interrupt, unloading a cancelled agent makes it not resumable.

Parent rewind refuses when the target range contains `CheckpointTaint::Subagent`, and the children keep running. A clean rewind restores only the conversation and usage, not workspace files. An internal stop does not clear older checkpoint marks and does not undo files. Deleting a parent removes that parent's child records.

## Requirements

- Rust **1.88.0** (`rust-toolchain.toml`)
- `rg` (ripgrep) on `PATH` for the `grep` tool (`RG_BIN_PATH` overrides the binary)
- An API key for an OpenAI-compatible or Anthropic Messages endpoint (not needed for unauthenticated local servers; set `auth_scheme = "none"`)

## Install

```bash
cargo install --path crates/tandrio
```

From a checkout:

```bash
cargo run -p tandrio -- [OPTIONS] [PROMPT]
```

### Upgrading after the rename

The application is now Tandrio; the command and Cargo package are `tandrio`.
Reinstall with `cargo install --path crates/tandrio`. Rename your environment
variables to use the `TANDRIO_` prefix, including `TANDRIO_API_KEY` and
`TANDRIO_HOME`. Copy your previous user directory to `~/.tandrio` to retain
`config.toml`, `sessions/`, `skills/`, and `AGENTS.md`; move project-local
skills into `.tandrio/skills`. Existing files are not migrated automatically.
Session lookup still uses the working directory's canonical path, so keep
your checkout at the same path to find existing sessions after copying them.

Historical subagent records retain their original configuration file paths and
credential environment variable names. Copying session history does not update
those references: restoring an old subagent can fail with `source_missing` or
`credential_missing` if the original configuration or variables are unavailable.
Keep those original references available to resume old subagents, or create new
subagents in Tandrio after upgrading.

## Quick start

```bash
export TANDRIO_API_KEY=...
tandrio
tandrio "what does this crate do?"
tandrio -p "summarize src/lib.rs"
tandrio --bypass -p "list the top-level modules"
tandrio --resume
tandrio --resume <id>
```

Flags:

| Flag | Meaning |
| --- | --- |
| `-p` / `--print` | Headless: run one prompt, print the final assistant text, exit |
| `--accept-edits` | Auto-allow writes; bash still confirms |
| `--bypass` / `--yolo` / `--always-approve` | Skip write / replace / bash confirmation |
| `--resume [id]` | Resume the latest session with a user turn for this cwd, or a specific id |
| `--max-turns N` | Stop after the Nth model sample still returns tool calls; unlimited by default |
| `--api` | `chat_completions` (default), `responses`, or `messages` |
| `--base-url` | API base URL |
| `--model` | Model id |
| `--context-window TOKENS` | Local model context budget used for auto-compaction |
| `--max-completion-tokens TOKENS` | Maximum output tokens requested per model response |
| `--auto-compact-threshold PERCENT` | Compact at this percentage of the context window (default: 85) |
| `--acp` | Speak ACP on stdio instead of the TUI or `-p`. Cannot be combined with `-p`, a prompt, `--resume`, or `--acp-login` |
| `--acp-state-dir PATH` | Absolute directory that owns ACP config and session files. Requires `--acp` |

`tandrio --acp` is the editor agent. Stdout is only ACP JSON. See [docs/acp/usage.md](docs/acp/usage.md) for the Zed command, state directory, permissions, helper, sessions, and capability fallback. `--acp-login` is the separate terminal credential prompt and is not an ACP session. What was actually run against the binary, the in-repo SDK reference client, and a real IDE is separated in [docs/acp/interop.md](docs/acp/interop.md). A real IDE was not verified.

Interactive mode is a fullscreen TUI and requires both stdin and stdout to be a TTY (otherwise use `-p`). Type `/` for the slash overlay (Tab completes; fuzzy match plus argument ghost text; `/help`, `/always-approve`, `/accept-edits`, `/new`, `/resume`, `/delete`, `/compact`, `/rewind`, `/mcps`, `/skills`, `/copy`, `/status`, `/model`, `/effort`, `/rename`, `/queue`, `/steer`, `/settings`, `/exit`; `/mcp` is a hidden alias). `/clear` remains a compatibility alias for `/new`. `/quit` is a hidden alias for `/exit`. `/help` (or `?` on an empty input, or Ctrl+.) opens a centered shortcuts modal (searchable, group-foldable) instead of dumping into the transcript. `/always-approve` and `/accept-edits` toggle off if you run them again. `/delete` asks for confirmation, removes the current session history and sidecars, then returns to the shell. Shift-Enter or Alt-Enter inserts a newline; a line-ending `\` also continues a multi-line prompt. The input grows up to six rows and keeps the cursor visible while editing or pasting longer prompts. `@` mentions workspace files; on submit their contents go to the model; oversize or binary files are skipped with a toast. During a turn, text Enter queues, or steers when `/steer` is on, and does not draw a user bubble; `/steer` writes config; text Ctrl+Enter / Ctrl+O injects; empty Enter / Ctrl+Enter / Ctrl+O while a turn is running send-nows the queue head. `/queue` or empty ↑ reviews (`e` edits, `d` delete, `j`/`k` reorder, Enter send now). Ctrl-C cancels the current turn and drops the queue; Send now only cancels the current turn. Ctrl-R opens the resume picker. Tool activity uses compact summaries; running tools show an animated blue accent and a `running` label, while directory and streaming previews show at most eight visual lines. Tool permission overlay: `y` once / `a` this session / `w` always / `n` or Esc deny (no Enter). `/rewind` opens a turn picker (↑/↓, PageUp/PageDown, Enter, Esc); `/rewind N` skips to confirmation. Confirm with `y` or `n`. `/resume` lists other sessions by last `/rename` title (else first user line) and relative mtime in a near-fullscreen modal (searchable; expand a session with ←/→); type to filter, `d` then `y` to delete a listed session (not the current one). `/copy` (or `/copy last`) opens a card of assistant replies (newest first) and copies the full selected content. `/status` shows a read-only session card (model, permission, tokens, session id, cwd, endpoint host). `/model` lists models from `config.toml` (re-read on open; the picker is not filled from `{base_url}/models`) and switches for this session only — it does not write the file; `/model <id>` switches without opening the card when the id is listed or is the current model. `/effort` changes this session and writes the chosen level to that model's `thinking_level` in `config.toml`; the model uses that level on the next launch. `/settings` opens a centered preferences modal. Permission mode changes this session only. Follow-up behavior, the startup `model`, the auto-compact threshold, Run and Edit cards, timestamps, and theme are written back to `config.toml`. `/rename [title | --reset]` sets the resume-list title from the last `/rename`, else the first user line; bare `/rename` opens an input card. Each user message shows a clock on its first line (replay uses `created_at`; older sessions may omit it). Assistant text does not. Timestamps set to off hides every clock. The header shows used / window tokens once usage arrives; that span turns warning color at the auto-compact threshold and error color near window exhaustion. The footer adds overlay hints (permission keys, picker, slash) beside the model and permission mode.

Ctrl+V / Alt+V pastes a clipboard image; a paste that is only image paths attaches those files; `read_file` and MCP image blocks send fitted snapshots. Chat Completions puts tool images in a following user message that is untrusted tool output. A pasted workspace path that later disappears fails the next request until the file is restored or that turn is removed with `/rewind`. Rewinding an image turn restores text only and requires reattaching the images. This is not a guarantee for every model or endpoint.

## Configuration

General configuration priority is **CLI flags > `TANDRIO_*` env > `~/.tandrio/config.toml` > built-in defaults**. For `context_window` and `max_completion_tokens`, when none of the first three layers sets a value, Tandrio first attempts discovery from `{base_url}/models` and then falls back to the built-in default.

`/settings` writes `follow_up_behavior`, `model`, `auto_compact_threshold_percent`, `theme`, `run_edit_cards`, and `show_timestamps`. CLI flags and `TANDRIO_*` still win on the next launch.

The API key is never a CLI flag. It comes from `TANDRIO_API_KEY` or `api_key` in the toml. With `auth_scheme = "none"` no key is required and no credential header is sent.

```toml
# ~/.tandrio/config.toml
api = "chat_completions"          # or "responses" / "messages"
base_url = "https://api.x.ai/v1"
api_key = "..."
model = "grok-4"
context_window = 256000
max_completion_tokens = 8192
auto_compact_threshold_percent = 85

# theme = "oscura"                 # or "terminal"
# run_edit_cards = "expanded"      # or "collapsed"; bash and search_replace only
# show_timestamps = "on"           # or "off"; one clock on each user message

# Optional provider compatibility fields
# auth_scheme = "bearer"          # "bearer" / "x_api_key" / "none"; default follows api
# extra_headers = { "anthropic-version" = "2023-06-01" }
# env_http_headers = { "x-tenant-token" = "TENANT_TOKEN" }   # header name -> env var name
# query_params = { "api-version" = "2024-05-01" }            # merged into every endpoint URL
# model_discovery = true          # set false to skip {base_url}/models entirely
# models_url = "https://catalog.example/v1/models"           # separate catalog endpoint
# models_inherit_request_config = false                       # trust cross-origin catalog with inference credentials
# include_stream_options = true   # set false for servers rejecting stream_options

# Implicit provider's /model list when this file has no [[providers]] (not {base_url}/models). Startup still uses top-level `model`.
# [[models]]
# id = "grok-4"
# name = "Grok 4"                   # optional; defaults to id
# # context_window = 256000         # optional; overrides discovery when switching
# # max_completion_tokens = 8192
# [[models]]
# id = "grok-3"
# name = "Grok 3"

# Named providers. A file with no [[providers]] stays the implicit provider above.
# [[providers]]
# id = "xai"
# api = "chat_completions"         # or "responses" / "messages"
# base_url = "https://api.x.ai/v1"
# api_key = "..."
# [[providers.models]]
# id = "grok-4"
# name = "Grok 4"                   # optional; defaults to id
# input = ["text", "image"]
# reasoning = true                  # thinking_level_map applies only when true
# [providers.models.thinking_level_map]
# low = "low"
# medium = "medium"
# high = "high"

# Default: sensitive read/edit deny ON, write boundary ON, bash unrestricted (no OS sandbox).
# [[permission.rules]]
# action = "deny"          # default if omitted; tool = "read" with no pattern denies every read
# tool = "bash"            # any / bash / edit / read / mcp
# pattern = "rm *"
# [[permission.rules]]
# tool = "mcp"
# pattern = "docs__search"
# action = "allow"
# [permission]
# disable_default_deny = false
# [workspace]
# writable_roots = ["/tmp/extra"]
# enforce_boundary = true
# bash_requires_sandbox = false  # true denies all bash when no OS sandbox exists, including --bypass

# MCP servers are personal-config only (not repo .mcp.json). Each server must set command or url, not both.
# Invalid servers are skipped with a diagnostic; valid neighbors still start.
# [mcp_servers.files]
# command = "node"
# args = ["/absolute/path/server.js"]
# cwd = "/absolute/path/workspace"   # relative cwd is resolved from the config file directory
# enabled = true                     # default true
# startup_timeout_sec = 10           # 1..=3600; default 10
# tool_timeout_sec = 60              # 1..=3600; default 60
# env = { MODE = "readonly" }
# env_vars = ["FILES_TOKEN"]         # taken from the host environment; missing is that server's error
# [mcp_servers.docs]
# url = "https://mcp.example.com/mcp"
# bearer_token_env_var = "DOCS_TOKEN"
# headers = { "X-Tenant" = "example" }

# [skills]
# enabled = true
# paths = ["~/team-skills"]
# ignore = ["/absolute/path/team-skills/legacy"]
# disabled = ["deploy"]
```

| Env | Default |
| --- | --- |
| `TANDRIO_API_KEY` | (required unless `auth_scheme = "none"`) |
| `TANDRIO_BASE_URL` | `https://api.x.ai/v1` |
| `TANDRIO_MODEL` | `grok-4` |
| `TANDRIO_CONTEXT_WINDOW` | `256000` |
| `TANDRIO_MAX_COMPLETION_TOKENS` | `8192` |
| `TANDRIO_AUTO_COMPACT_THRESHOLD` | `85` |
| `TANDRIO_HOME` | `~/.tandrio` (user skills live in `$TANDRIO_HOME/skills`) |

Auth defaults: Bearer for Chat Completions and Responses; `x-api-key` for Messages. `auth_scheme` overrides the default, so a Messages relay that wants Bearer (or an `x-api-key` provider that is not Anthropic) works without surprises. Provider-specific headers are opt-in: direct Anthropic Messages access requires `extra_headers = { "anthropic-version" = "2023-06-01" }`. Configured headers replace generated auth headers with the same case-insensitive name; `env_http_headers` also replaces a same-name `extra_headers` entry. Its value names an environment variable resolved at startup, and a missing variable is a config error. Configured query params override same-name keys already present in `base_url`.

`context_window` is the local budget for the model's combined input and output length. Discovery matches the configured `model` in an OpenAI-compatible model catalog and recognizes grok-build-style `contextWindow` / `context_window`, vLLM's `max_model_len`, and corresponding maximum-output fields. Set `model_discovery = false` to skip the catalog entirely, or `models_url` to point discovery at a catalog served from a different address than the inference `base_url`. Same-origin catalogs inherit inference auth, headers, and query params. Cross-origin catalogs do not receive them by default; set `models_inherit_request_config = true` only when that catalog is trusted. Query params embedded directly in `models_url` are always retained. Session creation does not wait for discovery; the sampler resolves the catalog before processing its first queued request while still handling cancellation immediately. An unavailable catalog, missing model, or missing capability fields falls back silently; explicit configuration always wins over discovery. For every request, the configured or discovered completion limit is also capped to the estimated remaining context, with safety room for provider chat templates. A context-overflow error triggers one history-compaction attempt, but inference response headers and error text never mutate model capabilities. Output-side token truncation is reported separately and does not trigger history compaction.

A file without `[[providers]]` is still the implicit provider: the top-level connection keys and `[[models]]` belong to that one provider. `[[providers]]` adds named providers; each repeats those connection fields and lists models under `[[providers.models]]`. A named provider's key is its own `api_key`, or `api_key_env` when `api_key` is omitted. `TANDRIO_API_KEY` still applies only to the implicit provider. The `/model` picker is that file, not filled from `{base_url}/models`. Missing `[[models]]` on the implicit provider leaves a one-row list of the current session model. `/model` changes this session only and does not write the file. `/effort` changes this session and writes the chosen level to that model's `thinking_level`, so the next launch starts there. Optional per-entry `context_window` / `max_completion_tokens` apply on switch as user overrides; otherwise `model_discovery` may still fill the **selected** model.

Sessions are JSONL files:

```text
~/.tandrio/sessions/<cwd-sha256-16hex>/<uuidv7>.jsonl
```

`--resume` picks the newest file in that directory that has a user turn (mtime, then filename); `--resume <id>` selects by exact stem or unique prefix, including an empty file. Loading replaces the first `System` item with the currently rendered prompt (cwd, date, `AGENTS.md` may have changed). Headless with the latest session: `tandrio --resume -p "..."`. In a session, `/resume` lists saved sessions for this cwd that have a user turn (title from the last `/rename`, else the first user line; detail is relative mtime). Sessions can expand with ←/→ to show details. Leftover empty "Untitled" files stay on disk but are hidden. Type in the overlay to filter titles; `d` then `y` deletes the selected listed session and its sidecars. A new session that never received a user turn is deleted when you `/resume` another session or exit. `/new`/`/clear` on that empty session reuse the current file instead of creating a second one. Rewind sidecars (`*.jsonl.rewind_points`) are not sessions.

JSONL conversation files keep header 1 or 2 until the first route, then the file is atomically rewritten with header 3. The usage meta sidecar stays at schema 2. A header greater than 3 is rejected and the file is left untouched.

Token usage: only a **Complete** provider usage report establishes an authoritative context baseline. **Partial** or **Missing** (including all-zero Complete) falls back to the local estimate. After `/compact`, a Complete baseline is scaled and kept (`Some`); rewind reseeds from the remaining items and drops the baseline.

Provider opaque state (Messages thinking signatures, Responses raw output items) is persisted byte-stable and replayed only for the same provider scope (backend + provider id + model). A different provider or model on the same backend does not replay foreign reasoning.

`/rewind` opens a picker of rewindable user prompts (including turns captured into a sidecar before compaction) and defaults to the latest. Confirmation is a card (`y` / `n` / Esc); it does not write into the transcript. Success toasts `rewound` and truncates only conversation history; workspace files are unchanged. Incomplete rewind transactions are recovered from a journal.

### MCP

MCP servers are declared only in personal `~/.tandrio/config.toml`. This release does not read repo `.mcp.json` or a project config. To run a project-local server, set `cwd` on that server in the personal file.

Each table key is the **server id**. It must be ASCII `[A-Za-z0-9_-]+`, must not contain `__`, and together with each tool name must fit `<server>__<tool>` (two segments, at most 64 characters). The model sees that qualified name; the RPC still uses the server's original tool name.

`/mcps` lists cached status, tool counts, and the last redacted error without starting a connection. `/mcps reconnect <server>` reconnects that server when the session is idle; a running turn or in-flight extension op returns `busy`. `/mcp` is a hidden alias. Connecting still accepts Ctrl-C. Status, errors, Debug, and JSONL persist files omit URL query, header values, env values, bearer tokens, and config fingerprints.

A server must set **either** `command` (stdio) **or** `url` (Streamable HTTP), never both. Unknown fields, illegal names, empty command/url, and out-of-range timeouts skip that server with a diagnostic; other servers still start. A TOML syntax error still fails the whole config.

```toml
# ~/.tandrio/config.toml

# stdio: spawn a local process. command is an executable, not a shell string.
[mcp_servers.files]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/absolute/path/workspace"]
cwd = "/absolute/path/workspace"   # relative cwd is resolved from the config file directory
enabled = true                     # default true
startup_timeout_sec = 10           # 1..=3600; default 10
tool_timeout_sec = 60              # 1..=3600; default 60
env = { MODE = "readonly" }        # explicit values; override inherited keys
env_vars = ["FILES_TOKEN"]         # copy these names from the host environment; missing is this server's error

# HTTP: Streamable HTTP only. Token comes from an env var, not from the toml.
[mcp_servers.docs]
url = "https://mcp.example.com/mcp"
enabled = true
bearer_token_env_var = "DOCS_TOKEN"
headers = { "X-Tenant" = "example" }
startup_timeout_sec = 10
tool_timeout_sec = 60
```

| Field | Applies to | Meaning |
| --- | --- | --- |
| `enabled` | both | Default `true`. `false` lists the server as `disabled` and does not connect. |
| `command` / `args` | stdio | Executable and argv. No shell interpolation. |
| `cwd` | stdio | Child working directory. Default is the session cwd. A relative path is resolved from the directory that contains `config.toml`. |
| `env` | stdio | Extra environment entries. These override inherited keys. |
| `env_vars` | stdio | Names to copy from the host environment. A missing or empty value is a config error for that server. |
| `url` | HTTP | `https://…` required except loopback, which may use `http://`. No userinfo in the URL. |
| `bearer_token_env_var` | HTTP | Environment variable whose value is sent as `Authorization: Bearer …`. |
| `headers` | HTTP | Extra request headers. Sampler API keys, cookies, and query params are **not** reused. |
| `startup_timeout_sec` | both | Handshake / first `tools/list` budget for this server. |
| `tool_timeout_sec` | both | Per `tools/call` budget. |

stdio children inherit only `PATH`, `HOME`, `USER`, `TMPDIR`, `LANG`, and `LC_ALL` (on Windows also `SystemRoot`, `TEMP`, `PATHEXT`). Model API keys are never inherited. Use `env` or `env_vars` for everything else.

HTTP constraints: no redirects, no OAuth / browser login, no legacy SSE transport. HTTP 401 is shown as `auth required`; 403 is a transport failure. Put tokens in environment variables, not in the toml.

Default permission for every MCP tool is **Ask**. `--accept-edits` does not auto-allow MCP. An explicit Deny still beats `--bypass`. Headless `-p` never waits on stdin: an unsatisfied Ask fails that tool.

```toml
[[permission.rules]]
tool = "mcp"
pattern = "docs__search"   # full qualified name; `any` also matches MCP
action = "allow"
```

Interactive grant is once, or “always this tool for this session”. Changing command/args/cwd/env values/URL/headers invalidates that grant. There is no “allow whole server” button; use a rule pattern if you want a wider allow.

In a session:

| Command | Effect |
| --- | --- |
| `/mcps` | List cached status, tool counts, and the last redacted error. Does not connect. |
| `/mcps reconnect <server>` | Close and reconnect that server when idle. A running turn returns `busy`. |

Status values: `disabled`, `connecting`, `ready`, `failed`, `auth required`, `stopped`. Connecting still accepts Ctrl-C. Session startup waits at most 30s with up to 4 concurrent connects; shutdown grace is 2s. `/rewind` cannot undo remote MCP side effects. Status, errors, Debug, and JSONL omit URL query, header values, env values, bearer tokens, and config fingerprints.

Not in this release: MCP resources/prompts/sampling, MCP Apps, native audio forwarding, a shared connection pool, or writing MCP config back from slash commands.

Joint automated verification (2026-09-09): `cargo test -p shell --test extensions_e2e` and `cargo test -p tandrio extensions_e2e_tests` against loopback `mcp_fixture_server` / `fixture_fault` and scripted Chat Completions / Responses / Messages. Tests do not connect to a real MCP login or paid model. Interactive TUI `/mcps` reconnect, `/skills review`, Ctrl-C, clear/resume, and narrow-terminal layout were **not manually driven** in that run.

### Skills

A skill is a directory that contains `SKILL.md`. Tandrio discovers them at session start and on `/skills reload`. It does **not** download skills; you place directories on disk.

Discovery order (closer wins; at the same layer `.tandrio/skills` wins over `.agents/skills`):

1. From the session cwd up through each ancestor to the git root (cwd only if there is no git root): `.tandrio/skills`, then `.agents/skills`
2. `$TANDRIO_HOME/skills` (or `~/.tandrio/skills` when `TANDRIO_HOME` is unset)
3. `~/.agents/skills`
4. `[skills].paths`, in the order written

Explicit `paths` are relative to the directory that contains `config.toml`; `~/` expands to home. You can point at a skills root or at a single `SKILL.md`. Directory walks do not follow symlinks; an explicit root is canonicalized first.

```toml
# ~/.tandrio/config.toml
[skills]
enabled = true
paths = ["~/team-skills", "/absolute/path/special/SKILL.md"]
ignore = ["/absolute/path/team-skills/legacy"]
disabled = ["deploy"]
```

| Field | Default | Meaning |
| --- | --- | --- |
| `enabled` | `true` | `false` skips discovery: no catalog, no `load_skill`, slash names stay unknown. |
| `paths` | empty | Extra roots after the automatic ones. |
| `ignore` | empty | Canonical path-prefix filter **before** the name contest. An ignored winner can fall back to a farther skill of the same name. |
| `disabled` | empty | Keep the winning name in the list, but reject both user slash and `load_skill`. No fallback. |

Create a skill:

```text
~/.tandrio/skills/review/SKILL.md
# or, in a repo:
.tandrio/skills/review/SKILL.md
```

```markdown
---
name: review
description: Review the current diff for bugs and missing tests.
user-invocable: true
disable-model-invocation: false
---
Read the diff in $ARGUMENTS.
Use ${SKILL_DIR}/references/checklist.md if it exists.
```

| Frontmatter | Default | Meaning |
| --- | --- | --- |
| `name` | parent directory | Slugified then checked: `1..=64` chars of `[a-z0-9-]`, not starting or ending with `-`. ASCII is lowercased; spaces/underscores/other non `[a-z0-9]` become hyphens. Missing or invalid `name` uses the parent directory (also slugified). |
| `description` | first non-heading paragraph | Required in practice; empty body/description is invalid. Truncated to 512 Unicode characters. |
| `user-invocable` | `true` | Whether `/skills <name>` and `/<name>` work. |
| `disable-model-invocation` | `false` | `true` hides it from the model catalog and from `load_skill`. |
| `argument-hint` | unset | Display-only hint. |

`allowed-tools`, `model`, `effort`, `context`, `agent`, `hooks`, and frontmatter `paths` are reported as unused and never grant tools, change models, or execute.

`/skills` lists name, description, source, and diagnostics; disabled skills show `[disabled]`, enabled skills draw no badge; it does not start a model turn. `/skills reload` rescans when idle and atomically adds or removes `load_skill` as model-invocable entries go 0↔N; a running turn returns `busy`. `/skills <name> [args]` is the explicit invoke path (use this for a skill named `help`). `/<name> [args]` works only after built-in commands miss, and only if that name is user-invocable. `/help` is always help. Space in the skills overlay writes `[skills].disabled`.

`$ARGUMENTS` is replaced once with the invoke args. `${SKILL_DIR}` is replaced with the canonical skill directory. There is no command substitution and no `$ARGUMENTS[n]` expansion. Loading reads only that `SKILL.md` through the existing Read policy (explicit Deny still wins; Ask still prompts). Scripts and reference files are not auto-run; later `read_file` / `bash` / MCP calls use the normal permission path.

`load_skill` is registered only when the catalog has at least one model-invocable skill. The system prompt lists those names and descriptions (not bodies).

In a session:

| Command | Effect |
| --- | --- |
| `/skills` | List name, description, source, and diagnostics; disabled skills show `[disabled]`, enabled skills draw no badge. No model turn. |
| `/skills reload` | Rescan when idle. A running turn returns `busy`. |
| `/skills <name> [args]` | Explicit invoke (use this when the name collides with a builtin such as `help`). |
| `/<name> [args]` | Works only after builtin slash commands miss, and only if the skill is user-invocable. `/help` is always help. |

`/clear` rediscovers the catalog. `/resume` uses the current catalog for new loads and does not rewrite skill bodies already in history. After `/compact` drops an old body, the model can `load_skill` again.

Limits: max depth 8, 10 000 directory entries per root, 256 KiB per `SKILL.md`, 256 skills in the catalog, 64 KiB catalog listing (oversize disables the model catalog, not user slash). No marketplace, file watcher, or bundled/plugin skills.

## Repository layout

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

After permission preflight (parse, preview, deny, and prompts stay one-call-at-a-time in batch order), auto-allow reads (`read_file`, `list_dir`, `grep`) in the same batch overlap. Same-path writes/replaces are serialized; `bash` does not run concurrently with other mutating tools. Relative paths are relative to cwd. Default bash is available (confirm / `--bypass`); tool-layer path deny does **not** constrain the shell. There is no OS sandbox: `bash` can still read denied paths (including `.env`) and write outside the workspace. Set `[workspace] bash_requires_sandbox = true` to deny all bash when no sandbox is available (including under `--bypass`). `write_file` / `search_replace` are constrained to cwd and `writable_roots`; paths outside that workspace are hard-denied and `--bypass` cannot override the boundary. `/rewind` does not restore workspace files. Default sensitive Deny rules apply only to read/edit tools (`**/.env`, `**/*.pem`, `**/.ssh/**`, …). Permission rules are `deny > ask > allow`; a missing `action` is deny, and `tool = "read"` with no `pattern` denies every read. Ask preview and enumeration do not read file contents; approval or `--bypass` only authorizes that call’s exact canonical path (call-wide only when the rule has no `pattern`).

```text
src/
├── tool.rs / dispatch.rs / bridge.rs / permission.rs / preview.rs / paths.rs
├── serde_lenient.rs                  # string numbers / bools from models
├── schema.rs                         # generate_schema from Args types
├── shell_state.rs / tasks.rs
└── implementations/
    ├── read_file.rs / list_dir.rs / grep.rs
    ├── write_file.rs / search_replace.rs / bash.rs / task_output.rs / kill_task.rs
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

## Development

```bash
cargo fmt
cargo test --workspace
```

Integration tests live in each crate’s `tests/` directory (SSE fixtures, tool behavior, persist, cancel, session UI).

## License

MIT
