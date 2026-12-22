# Configuration

General configuration priority is **CLI flags > `TANDRIO_*` env > `~/.tandrio/config.toml` > built-in defaults**. For `context_window` and `max_completion_tokens`, when none of the first three layers sets a value, Tandrio first attempts discovery from `{base_url}/models` and then falls back to the built-in default.

`/settings` writes `follow_up_behavior`, `model`, `auto_compact_threshold_percent`, `theme`, `run_edit_cards`, and `show_timestamps`. CLI flags and `TANDRIO_*` still win on the next launch.

In `/settings`, open **Appearance → Theme** and use ↑/↓ to preview
`oscura` (default dark), `terminal` (terminal background and body text),
`paper` (warm light), `neon-pink` (dark plum with pink accents),
and `kitty-pink` (light pink with cocoa text and coral accents).
Press Enter to apply the highlighted theme and save it in `config.toml`.
The list stays open so you can compare more themes. Esc or ← returns to
Settings with the last saved theme.

The API key is never a CLI flag. It comes from `TANDRIO_API_KEY` or `api_key` in the toml. With `auth = "none"`, Tandrio requires no API key and adds no automatic authentication header. Explicit `headers` still apply.

```toml
# ~/.tandrio/config.toml
api = "chat_completions"          # or "responses" / "messages"
base_url = "https://api.openai.com/v1"
api_key = "..."
model = "gpt-5"
context_window = 256000
max_completion_tokens = 8192
auto_compact_threshold_percent = 85
# follow_up_behavior = "steer"  # default. Use "queue" to defer Enter until the turn ends.

# theme = "oscura"                 # oscura | terminal | paper | neon-pink | kitty-pink
# run_edit_cards = "expanded"      # or "collapsed"; bash and edit_file only
# show_timestamps = "on"           # or "off"; one clock on each user message

# Optional provider compatibility fields
# auth = "api_key"                # default, or "none" to disable automatic authentication
# headers = { "x-tenant" = "acme", "x-token" = "$TENANT_TOKEN", "x-dyn" = "!pass show tenant" }
# query_params = { "api-version" = "2024-05-01" }            # merged into every endpoint URL
# model_discovery = true          # set false to skip {base_url}/models entirely
# models_url = "https://catalog.example/v1/models"           # separate catalog endpoint
# models_inherit_request_config = false                       # trust cross-origin catalog with inference credentials
# include_stream_options = true   # set false for servers rejecting stream_options

# Implicit provider's /model list when this file has no [[providers]] (not {base_url}/models). Startup still uses top-level `model`.
# [[models]]
# id = "gpt-5"
# name = "GPT-5"                    # optional; defaults to id
# # context_window = 256000         # optional; overrides discovery when switching
# # max_completion_tokens = 8192
# [[models]]
# id = "gpt-5-mini"
# name = "GPT-5 Mini"

# Named providers. A file with no [[providers]] stays the implicit provider above.
# [[providers]]
# id = "openai"
# api = "chat_completions"         # or "responses" / "messages"
# base_url = "https://api.openai.com/v1"
# api_key = "..."
# [[providers.models]]
# id = "gpt-5"
# name = "GPT-5"                    # optional; defaults to id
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
# trusted_roots = ["/absolute/path/project"]
# restricted_roots = ["/absolute/path/another-project"]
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

# [tools]
# mode = "auto"                    # "auto" (default) | "inline" | "catalog"
# eager = ["read_file", "bash"]    # optional explicit allowlist; non-listed tools stay deferred behind tool_search + tool_call

# [small_model]
# provider = "ollama"              # provider id from [[providers]] (e.g. local Ollama with auth = "none"), or "default" for top-level provider
# model = "qwen3:8b"               # model id under that provider; invalid/missing config emits a non-fatal warning, falls back to main for approval/difficulty, and skips session auto-title
```

`[tools]` controls how tool schemas are exposed to the model. Resident built-in tools stay inline within the 48,000-byte total and 10,000-byte per-tool specification budget (external/MCP inline descriptions are capped at 200 bytes with a `tool_search` pointer). Under `mode = "auto"` (default), deferred MCP tools remain inline while they fit inside the remaining 48,000-byte budget and switch atomically to the compact `<deferred_tools>` catalog once they overflow; `mode = "inline"` fills per-tool within budget, and `mode = "catalog"` defers all `should_defer` tools. Setting `eager = [...]` keeps only the named tools (plus `always_load` tools `tool_search` and `tool_call`) in the initial tool table; custom `[subagents.roles.<name>]` entries that specify `allowed_tools` must include `"tool_search"` and `"tool_call"` if the role needs to call deferred tools or tools outside `eager`.

| Env | Default |
| --- | --- |
| `TANDRIO_API_KEY` | (required unless `auth = "none"`) |
| `TANDRIO_BASE_URL` | `https://api.openai.com/v1` |
| `TANDRIO_MODEL` | `gpt-5` |
| `TANDRIO_CONTEXT_WINDOW` | `256000` |
| `TANDRIO_MAX_COMPLETION_TOKENS` | `8192` |
| `TANDRIO_AUTO_COMPACT_THRESHOLD` | `85` |
| `TANDRIO_HOME` | `~/.tandrio` (user skills live in `$TANDRIO_HOME/skills`) |

### Authentication

Set `auth` at the top level for the implicit provider or inside each `[[providers]]` entry. The default `"api_key"` follows the effective API, including a `--api` override on the implicit provider.

| API | Header added with `auth = "api_key"` |
| --- | --- |
| `chat_completions`, `responses` | `Authorization: Bearer <key>` |
| `messages` | `x-api-key: <key>` |

For an unauthenticated local proxy, set `auth = "none"`. For a gateway that uses a different header, disable automatic authentication and supply the required header explicitly. For example, a Messages relay that expects Bearer credentials can use this configuration.

```toml
api = "messages"
base_url = "https://relay.example/v1"
auth = "none"
headers = { Authorization = "Bearer $RELAY_TOKEN" }
```

**Migrating existing configurations**

Tandrio rejects the removed `auth_scheme` field. Replace `auth_scheme = "none"` with `auth = "none"`. For `bearer` or `x_api_key` matching the table above, remove the field or set `auth = "api_key"`. For other combinations, use `auth = "none"` with explicit `headers` as shown above. Direct Anthropic Messages access also requires `headers = { "anthropic-version" = "2023-06-01" }`.

### Reloading providers and models

In an interactive Tandrio session, save `config.toml` and run `/reload`. After AGENTS.md, skills, and subagent roles reload successfully, Tandrio refreshes the provider and model list and reapplies the current provider and model. Wait for confirmation before sending the next prompt. Changes to headers, authentication, API endpoint, and model limits apply to subsequent requests. Startup CLI and environment overrides keep their usual precedence.

Changing the startup model leaves the current session on its selected model. If the selected provider or model was removed, Tandrio keeps its live connection and warns you. Use `/model` to choose a replacement. A configuration read or parse error keeps the previous catalog. Opening `/model` also refreshes the list without automatically switching endpoints. Restart Tandrio to apply startup-only settings.

### Request headers and query parameters

Configured query params override same-name keys already present in `base_url`.

**Unified `headers` and default `User-Agent`:** Both providers (the top-level implicit provider or `[[providers]]`) and models (`[[models]]` or `[[providers.models]]`) support a `headers` table. Raw entries merge `provider.headers` → `model.headers` with ASCII case-insensitive name matching, so model-level entries override provider-level entries and preserve the model entry's spelling. Duplicate case-variant keys within a single table or protected transport/framing/`Content-Type` headers (`content-type`, `host`, `content-length`, `transfer-encoding`, `connection`, `te`, `trailer`, `upgrade`, `expect`, `proxy-connection`, `proxy-authorization`) are rejected at config load time. Header names are validated at config load time, while values are evaluated once per logical sampling call, one-shot request, or model-discovery request (sampling retries reuse the same resolved values, except for a single 401 command-refresh retry described below):

- **Value resolution (local `Config` mode):** A value starting with `!` runs the trimmed command (`value[1..].trim()`) via `/bin/sh -c` in the active workspace root directory (empty stdin, stderr discarded; on non-Unix platforms `!cmd` emits a load warning and is omitted at runtime) and uses its trimmed stdout. Any other value expands `$NAME` / `${NAME}` environment-variable templates (where `NAME` matches `[A-Za-z_][A-Za-z0-9_]*`), with `$$` escaping a literal `$` and `$!` escaping a leading `!`. Bare strings without `$` or leading `!` are always sent as literals. If any referenced environment variable is missing or empty, or if a value is an explicit empty string (`""`), or if a `!cmd` fails, times out, or produces empty trimmed output, the header is omitted. Resolved values with invalid header characters fail sampling/one-shot requests before sending HTTP traffic (with dynamic/sensitive values redacted from errors) and fall back silently during config-based model discovery.
- **Model-level removal semantics & auth header replacement:** An explicit `""` on a model-level header deletes the provider-level header of the same case-insensitive name; similarly, a model-level header whose `$VAR` is missing/empty or whose `!cmd` fails is omitted rather than falling back to the provider-level value. Configured headers replace generated auth headers (`Authorization`, `x-api-key`) with the same case-insensitive name. Writing `Authorization = "Bearer $RELAY_TOKEN"` omits the header when `RELAY_TOKEN` is unset or empty, preserving the generated auth header instead of sending a literal variable name.
- **Command sharing, timeout, backoff, and cache invalidation:** Concurrent evaluations of the same `(command_cwd, !cmd)` within the same cache generation share a single in-process task (cancelling or timing out a caller stops its wait without killing the shared execution for other waiters), and multiple commands in one request are evaluated in parallel. Each command has a 10-second timeout and a 64 KiB stdout limit. Reaching the timeout or exceeding the output limit terminates the process group and reaps the direct child. Non-empty trimmed outputs are cached in memory per `(command_cwd, cmd_text)`; failures, timeouts, or empty outputs omit the header and record a 30-second failure backoff (logs record only the failure category, never command text or output). If a sampling or one-shot request carrying `!cmd` headers receives HTTP `401`, Tandrio invalidates the command cache entries used by that request, re-evaluates headers, and retries once (`FatalAuth` applies if the retry also returns `401`). `/model` clears the full command cache and backoff when it successfully replaces the provider catalog (opening `/model` reads only local config and never runs `!cmd`); `/reload` clears them when reloading agents, roles, and skills completes with no resource errors. `/settings`, ACP provider enumeration, and failed or partial reloads preserve the current cache.
- **Redirects, redaction, ACP literal mode, and `User-Agent` insertion order:** Requests carrying expanded dynamic values (`$VAR` or `!cmd`) or literal sensitive headers (e.g., `Authorization`, `x-api-key`, `Cookie`, or names containing `token`/`secret`/`key`/`auth`) are restricted to same-origin redirects only (cross-origin redirects are blocked for streaming sampling, one-shot requests, and config-based model discovery). Request error redaction records dynamic header values and sensitive literal header values so benign non-sensitive literals (e.g., `X-Tenant = "acme"`) do not corrupt normal error text. Dynamic ACP endpoint overrides (and standard ACP discovery) run in `Literal` mode: non-empty values are sent verbatim without reading environment variables or running `!cmd` commands (and standard ACP discovery disables redirects). Request headers are assembled in order: generated auth headers → resolved `headers` → applicable prompt-cache session headers → built-in client default `User-Agent: tandrio/<version>` (e.g., `tandrio/0.1.0`, or the caller-supplied `reqwest::Client`'s own `User-Agent` when embedding `sampler`). Default `User-Agent` cannot be suppressed (setting `User-Agent = ""` falls back to the default), only overridden with a non-empty `User-Agent`.
- **Legacy keys (`extra_headers`, `env_http_headers`):** Deprecated with a short compatibility window. Every occurrence in top-level config or any `[[providers]]` entry emits a migration warning on load (deduplicated in TUI and forwarded in ACP `CredentialState.warnings`), independent of whether an implicit `default` provider is synthesized or whether that provider passes validation or is selected. Legacy values are merged below `headers` in order `extra_headers` → `env_http_headers` → `headers`.

`context_window` is the local budget for the model's combined input and output length. Discovery matches the configured `model` in an OpenAI-compatible model catalog and recognizes camelCase/snake_case `contextWindow` / `context_window`, vLLM's `max_model_len`, and corresponding maximum-output fields. Set `model_discovery = false` to skip the catalog entirely, or `models_url` to point discovery at a catalog served from a different address than the inference `base_url`. Same-origin catalogs inherit inference auth, headers, and query params. Cross-origin catalogs do not receive them by default; set `models_inherit_request_config = true` only when that catalog is trusted. Query params embedded directly in `models_url` are always retained. Session creation does not wait for discovery; the sampler resolves the catalog before processing its first queued request while still handling cancellation immediately. An unavailable catalog, missing model, or missing capability fields falls back silently; explicit configuration always wins over discovery. For every request, the configured or discovered completion limit is also capped to the estimated remaining context, with safety room for provider chat templates. A context-overflow error triggers one history-compaction attempt, but inference response headers and error text never mutate model capabilities. Output-side token truncation is reported separately and does not trigger history compaction.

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

## Workspace trust

The interactive startup card records the canonical directory in `[workspace].trusted_roots` or `[workspace].restricted_roots` in the user configuration (`$TANDRIO_HOME/config.toml`, normally `~/.tandrio/config.toml`). The latter suppresses the question while keeping the usual restrictions for an untrusted workspace. Remove the directory from the saved list to be asked again. Changes apply to the exact directory. Verified Tandrio-managed worktrees can also inherit trust from the source repository.

If `writable_roots` adds directories, Tandrio checks the workspace and each additional directory. It asks separately for each undecided directory and saves each answer for that directory only. The configured permission mode applies only when all directories are trusted. A restricted directory keeps the workspace restricted.

Choosing **Stay restricted**, closing the card, or skipping it keeps this workspace restricted for this TUI launch, even if another session grants trust. A failed save also keeps it restricted. The next launch reads the saved settings again.

Headless `-p` runs use the same trust settings without showing the card. A permission mode such as `--bypass` cannot grant workspace trust. ACP does not show this card.

## Subagent limits

```toml
[subagents]
max_resident = 6
```

`max_resident` defaults to `6` and limits how many subagents can stay resident across the entire session tree. Idle subagents count toward the limit. The root session does not. Set `max_resident = 0` to disable subagent creation.

## Subagent prompts

With `fork_turns: none` the child starts fresh. The default `prompt_mode: extend` adds role instructions to the built-in prompt. Use `prompt_mode: full` to replace the built-in prose. Tandrio still supplies safety and interaction rules, Git guidance in repositories, tool guidance, enabled instruction files, applicable coordination details and any output schema. A child reports decisions to its parent.

Use `fork_turns: all` when the child needs the parent conversation. It inherits the parent's prompt and declarations. The host supplies the child's identity, task and restrictions in a fork reminder. The role body does not replace that inherited prompt.

## Subagent model selection

The `small` grade uses the provider and model in `[small_model]`. The `default` grade inherits the parent's current model. When `[small_model]` is absent or unavailable, the tool omits the `model` parameter and roles using `@small` inherit the parent model (with a visible notice pointing to `/model --small <model>`).

| Built-in role | Role file setting | Default history |
| --- | --- | --- |
| `explorer` | `model: "@small"` | Fresh context |
| `reviewer` | `model: "@default"` | Fresh context |
| `default` | No binding | Full parent history |

For a fresh context, a role pinned to a specific model takes precedence (falling back to the parent model with a visible notice and parent history if `fork_turns` was omitted and that model is unavailable). Otherwise Tandrio uses a model explicitly requested by the user, then the role's grade. For an unbound role the caller can supply a grade or omit it to inherit the parent model. A full-history fork (`fork_turns = "all"`) inherits the parent model and rejects an explicit `model` argument.

To request a particular model, use a direct instruction such as `Use ollama/qwen3:8b for the reviewer` or `Use ollama/qwen3:8b for the subagent`. The host matches the current user message against the configured catalog. When several providers expose the same bare model ID, Tandrio prefers the parent session's provider; otherwise use `provider/model` (candidates are listed in the ambiguity error). The tool accepts only grades, even when the user names a model.

Use a standalone instruction for each choice. Replace `reviewer` with the name of a custom role to target it. A single choice applies to that role for this turn. If you specify different models for the same role, Tandrio assigns them in the order of the corresponding spawn calls. Prefer separate role names when the tasks must be distinguished independently of call order.

The host reads the current user's instructions and in-turn human messages. It skips fenced examples, quoted lines and recognized conditional or historical statements. A prohibition such as `Don't let the reviewer use ollama/qwen3:8b` cancels that role's matching choice. Restrictions on tools or edits leave model choices intact. Say `Cancel that` to clear all earlier selections. The parser recognizes a limited set of English and Chinese phrasings. An unrecognized sentence leaves existing choices in place. A recognized request for a missing or ambiguous model fails before launch. An exact provider prefix takes priority over a model ID containing a slash.

In ACP, granting a provider access for auxiliary tasks alone does not enable the `small` subagent grade. The provider needs ordinary sampling authorization. The tool schema follows availability on subsequent turns, including after a model catalog refresh.

### Live delegation checks

Run `python3 scripts/verify_delegation_live.py --route local/main --small local/fast` with two distinct routes from named providers in your configuration. This runs real model requests and can incur charges. Each case uses an isolated test workspace and session with edits, Bash and MCP denied. Use `--case lookup` to run only the branch indicator question, `--case lines` to check a single line read, `--deferred` to exercise tool discovery, or `--repeat 3` to repeat the checks. The script reports tool calls, child routes and failed checks without printing provider credentials.

## Auxiliary `[small_model]`, `--auto` / `/permissions auto`, and `/effort auto`

`[small_model]` points auxiliary tasks (session auto-title generation, `/effort auto` prompt difficulty estimation, and Stage 1 of `--auto` / `/permissions auto` approval classification) and the subagent `small` grade at a configured provider/model pair.

You can configure `[small_model]` interactively without editing `config.toml` by hand:

- **Slash command:** `/model --small <model>` sets `[small_model]` (bare model IDs prefer the current session's provider when ambiguous and list candidates otherwise), and `/model --small none` clears it.
- **Model picker:** Inside `/model`, press `Space` on a focused row to set or clear `[small_model]` (marked with `[small]`), or `Ctrl+X` to clear it, without changing the current main model.

Both entry points update `[small_model]` in `config.toml` while preserving all other settings, and take effect immediately for subsequent auto-titles, `small` subagent spawns, `--auto` / `/permissions auto` classifications, and `/effort auto` calls without restarting or running `/reload`.

You can also configure `[small_model]` directly in `config.toml`:

```toml
[[providers]]
id = "ollama"
api = "chat_completions"
base_url = "http://127.0.0.1:11434/v1"
auth = "none"
[[providers.models]]
id = "qwen3:8b"

[small_model]
provider = "ollama"
model = "qwen3:8b"
```

When using the implicit top-level provider (no `[[providers]]` array), set `provider = "default"` and list the model under `[[models]]`. Invalid `[small_model]` shapes or unknown provider/model ids emit a warning in `ProviderCatalog.warnings` and, when `[small_model]` is unconfigured or invalid, `--auto` approval classification and `/effort auto` difficulty estimation fall back to the main session model without aborting startup; **session auto-title generation is excluded from this fallback** — when `[small_model]` is unconfigured (or invalid, or unavailable in the current connection), auto-title does not call any model and keeps the existing truncated user-message preview. Under ACP, any distinct `small_model` provider authorizes only its auxiliary scope on demand via `ConnectionAuth::register_aux_scope` and `ConnectionAuth::aux_sampling_access`, honoring connection disables, endpoint overrides, and revocation without granting main-turn or subagent login bypass.

- **`--auto` and `/permissions auto`:** Auto checks each action in the current workspace and rechecks permissions before execution.
  - **Policy and trust.** Explicit denials and workspace write boundaries still apply. Untrusted workspaces, destructive shell operations, and commands with unresolved targets, unsafe startup environments, or unverified Git helpers require human approval. An explicit ask rule requires confirmation for each call. It does not offer a reusable session grant. When an approval is required for `write_file`, the TUI shows a bounded, redacted preview of the proposed text without reading the old contents for display.
  - **Verified actions.** Ordinary workspace edits, built-in safe tools and verified reads can run without calling an approval model. Common Git inspections include `git diff --stat`, `git diff docs/acp/usage.md`, `git status --short`, `git log --oneline -10` and `git show HEAD`. A literal `cd` to the current directory or a verified subdirectory followed by `&&` is supported. Queries such as `cd src && git diff file.rs` use the effective directory for both the Git check and the path rules. Git checks include executable identity, local configuration, repository scope and applicable file rules. For `git diff`, Tandrio checks the paths changed in the requested comparison and any explicitly named paths. An unchanged tracked file such as `.env.example` does not block an unrelated diff. The old and new paths of a rename are both checked. Listing all tracked files still checks the full listing. Directory searches check actual entries. Ripgrep case flags retain the usual file filters. `--hidden` includes dotfiles, `--no-ignore` and `-u` disable ignore files, and `-uu` does both. Glob overrides can widen the set of paths checked. A rule such as `**/.env` does not by itself prove that a search reads an environment file. A working-tree diff can refresh the index and retains its normal execution lock.
  - **AI review.** Routine project commands such as `npm run build`, `pnpm lint`, `cargo metadata --format-version 1 --no-deps` and `python3 -m pytest -q` go to the classifier. The same applies to text processing pipelines and informational commands. In a trusted workspace, an unfamiliar executable or reader flag goes directly to AI review when the shell structure, environment and candidate paths pass policy checks. Auto reviews the original request before asking the agent to change its approach. For ambiguous file operands, both read and edit rules apply to the resolved path and its aliases. For example, `rustfmt --check` reads the listed files, while ordinary `rustfmt` also requires edit access. A broad Bash allow rule cannot skip this review. Project scripts can run code and still need review. A separate Git installation outside the workspace can also require review. The TUI shows `Reviewing command…` or `Reviewing tool…`. The classifier receives a redacted transcript and tool context including user-authored prompts. It excludes assistant prose, tool outputs, attachments, skill bodies and detected credentials. The first request uses a distinct `[small_model]` with a 10s timeout, or the main model with a 30s timeout. A block gets a second review on the same endpoint. Insufficient small-model context can trigger a main-model review. Each review has a 30s timeout and requires a structured tool response.
  - **Recovery and manual confirmation.** In the interactive TUI, an AI refusal leaves the tool unexecuted and returns the reason to the agent. The agent may continue other work or take a safer approach but must not reproduce the refused action through another tool. Retrying the same action in that turn requires confirmation, even if the agent changes the description. Changing permission mode also invalidates queued decisions that relied on the previous mode. Three consecutive refusals or 20 distinct refused actions escalate to manual review. Starting an automatically approved tool such as `read_file` breaks the refusal streak without clearing earlier refusals or reviewer outages. Classifier failure immediately asks for confirmation. After two consecutive failures Tandrio stops calling the classifier for that turn. Verified actions can still run. These counters reset on the next turn. Headless `-p --auto` denies operations requiring a human decision. ACP retains the client approval workflow.
  - **Privacy:** The main-model review sends the redacted approval context to the configured main provider. If the small model is local and the main provider is remote, a fallback sends that context off-machine.
  - `--auto`, `--bypass`, and `--accept-edits` are mutually exclusive CLI flags (combining any two exits with code 2); in the TUI, `Shift+Tab` and `/settings` cycle `default` → `accept-edits` → `auto` → `always-approve`.
- **`/effort auto`:** On reasoning-capable models, `/effort auto` classifies per-turn prompt difficulty (`simple` / `medium` / `complex`, clamped to the model's supported thinking levels) via `[small_model]` (or the active main model when `[small_model]` is unconfigured, 4s timeout) and falls back cleanly to the clamped `default_thinking_level` on timeout, error, or unavailability. `/effort auto` is persisted per session in `<session>.config.json` (never written to `config.toml`), displays `auto` in the model footer and `auto (base: <level>)` in `/status`, restores on `--resume`, `/resume`, and ACP `session/load` on reasoning-capable models, and resets on `/new`, `/clear`, switching to a non-reasoning model, or `/rewind` to a non-reasoning model.
