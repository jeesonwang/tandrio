# MCP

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
| `startup_timeout_sec` | both | One budget shared by transport setup, the `initialize` handshake and the first `tools/list` (including pagination). |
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

For legacy SSE connections (v1 only), the GET event stream owns the connection. After EOF, queued messages drain and a late POST response cannot reopen the stream. A failed request may already have run on the server. Check its effects before retrying.

Status values: `disabled`, `connecting`, `ready`, `failed`, `auth required`, `stopped`. Connecting still accepts Ctrl-C. The session startup budget is 30s, including retirement of previous clients, with up to 4 concurrent connects. Child processes get 2s to exit gracefully. If exit cannot be confirmed after forced termination, shutdown reports an error. `/rewind` cannot undo remote MCP side effects. Status, errors, Debug, and JSONL omit URL query, header values, env values, bearer tokens, and config fingerprints.

Not in this release: MCP resources/prompts/sampling, MCP Apps, native audio forwarding, a shared connection pool, or writing MCP config back from slash commands.

Joint automated verification (2026-09-09): `cargo test -p shell --test extensions_e2e` and `cargo test -p tandrio extensions_e2e_tests` against loopback `mcp_fixture_server` / `fixture_fault` and scripted Chat Completions / Responses / Messages. Tests do not connect to a real MCP login or paid model. Interactive TUI `/mcps` reconnect, `/skills review`, Ctrl-C, clear/resume, and narrow-terminal layout were **not manually driven** in that run.
