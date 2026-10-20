# 库 crate 去掉 Tandrio 前缀 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 8 个库 crate 的目录、package 名和 Rust `use` 路径去掉 `tandrio-` / `tandrio_` 前缀；MCP fixture 二进制与查找环境变量同步去前缀；README 与未落地 spec/plan 跟代码一致。

**Architecture:** 纯机械改名。`git mv` 保留历史；Cargo `name`/`path`/`[[bin]]` 与 Rust 标识符用同一张对照表一次性替换。不改 API、依赖图、feature。二进制 crate `crates/tandrio` 保持 `name = "tandrio"`。现有 workspace 测试就是合同，不写新行为测试。

**Tech Stack:** Rust 2021 workspace、Cargo、现有 `cargo test --workspace --offline`。

**Spec:** `docs/superpowers/specs/2026-09-12-crate-rename-drop-tandrio-prefix-design.md`

## Global Constraints

- 只改 8 个库 crate。二进制 crate 目录、`[package] name = "tandrio"`、`[[bin]] name = "tandrio"`、`use tandrio::` 一律不动。
- 禁止对 `tandrio` 做子串替换。只替换下表完整标识符。
- 不改 `TANDRIO_API_KEY`、`TANDRIO_HOME`、`TANDRIO_MODEL` 等用户环境变量，不改 `~/.tandrio`，不改 `tandrio_user_dir()`，不改 shell dump 的 `DROP_PREFIX = "TANDRIO_"`，不改测试里的 `TANDRIO_MCP_HTTP_*`。
- 不把内部 crate 收进 `[workspace.dependencies]`。不调整 crate 边界。
- 已实现 / 已落地的历史 spec 和 plan 不改（含 MVP、mcp-skills、compaction-full-replace、empty-session-discard、overlay、`2026-08-26` TUI）。
- 本计划与对照 spec 正文里作为「现在」出现的旧名字不要回写。
- 每个任务都要从本节把 `rename_crates.py` 重新写到 `/tmp/rename_crates.py` 再跑。子 agent 不共享上一任务的 `/tmp` 文件。
- `Cargo.toml` 也用同一脚本改，不要手抄本计划里的片段当完整文件（片段只供核对）。
- 替换必须按下面顺序（先长后短），避免 `tandrio_mcp_fixture_server` 被截成错误名字：

```python
# rename_crates.py — 对传入的文件做就地替换。从仓库根运行。
from pathlib import Path
import sys

REPLACEMENTS = [
    ("TANDRIO_MCP_FIXTURE_SERVER", "MCP_FIXTURE_SERVER"),
    ("TANDRIO_MCP_FIXTURE_FAULT", "MCP_FIXTURE_FAULT"),
    ("tandrio_mcp_fixture_server", "mcp_fixture_server"),
    ("tandrio_mcp_fixture_fault", "mcp_fixture_fault"),
    ("tandrio-types", "types"),
    ("tandrio-sampler", "sampler"),
    ("tandrio-tools", "tools"),
    ("tandrio-skills", "skills"),
    ("tandrio-agent", "agent"),
    ("tandrio-chat", "chat"),
    ("tandrio-shell", "shell"),
    ("tandrio-mcp", "mcp"),
    ("tandrio_types", "types"),
    ("tandrio_sampler", "sampler"),
    ("tandrio_tools", "tools"),
    ("tandrio_skills", "skills"),
    ("tandrio_agent", "agent"),
    ("tandrio_chat", "chat"),
    ("tandrio_shell", "shell"),
    ("tandrio_mcp", "mcp"),
]

def rewrite(path: Path) -> bool:
    text = path.read_text(encoding="utf-8")
    new = text
    for old, repl in REPLACEMENTS:
        new = new.replace(old, repl)
    if new != text:
        path.write_text(new, encoding="utf-8")
        return True
    return False

changed = []
for arg in sys.argv[1:]:
    p = Path(arg)
    if p.is_file() and rewrite(p):
        changed.append(str(p))
print("changed", len(changed))
for c in changed:
    print(c)
```

对照表（实施后必须一致）：

| 目录 | package | Rust `use` |
| --- | --- | --- |
| `crates/types` | `types` | `types` |
| `crates/sampler` | `sampler` | `sampler` |
| `crates/tools` | `tools` | `tools` |
| `crates/mcp` | `mcp` | `mcp` |
| `crates/skills` | `skills` | `skills` |
| `crates/agent` | `agent` | `agent` |
| `crates/chat` | `chat` | `chat` |
| `crates/shell` | `shell` | `shell` |
| `crates/tandrio` | `tandrio` | `tandrio` |

Fixture：`mcp_fixture_server` / `mcp_fixture_fault`；环境变量 `MCP_FIXTURE_SERVER` / `MCP_FIXTURE_FAULT`。

---

### Task 1: 搬目录、改 Cargo、改 Rust 标识符

**Files:**
- Move: `crates/tandrio-types` → `crates/types`
- Move: `crates/tandrio-sampler` → `crates/sampler`
- Move: `crates/tandrio-tools` → `crates/tools`
- Move: `crates/tandrio-agent` → `crates/agent`
- Move: `crates/tandrio-chat` → `crates/chat`
- Move: `crates/tandrio-shell` → `crates/shell`
- Move: `crates/tandrio-mcp` → `crates/mcp`
- Move: `crates/tandrio-skills` → `crates/skills`
- Modify: `Cargo.toml`（`members`）
- Modify: `crates/types/Cargo.toml`、`crates/sampler/Cargo.toml`、`crates/tools/Cargo.toml`、`crates/agent/Cargo.toml`、`crates/chat/Cargo.toml`、`crates/shell/Cargo.toml`、`crates/mcp/Cargo.toml`、`crates/skills/Cargo.toml`、`crates/tandrio/Cargo.toml`
- Modify: `crates/**/*.rs` 中含旧 crate 标识符的源与测试（git mv 之后路径如下）。不要改 `crates/tandrio/src/main.rs` 的 `use tandrio::`。
- Modify: `Cargo.lock`（`cargo test` 会改写 package 名）

git mv 之后含旧标识符的 `.rs` 文件：

```
crates/agent/src/agent.rs
crates/agent/src/builder.rs
crates/agent/src/prompt.rs
crates/agent/tests/prompt.rs
crates/agent/tests/skills_prompt.rs
crates/chat/src/actor.rs
crates/chat/src/commands.rs
crates/chat/src/compact.rs
crates/chat/src/handle.rs
crates/chat/src/lib.rs
crates/chat/src/persist.rs
crates/chat/src/rewind.rs
crates/chat/src/rewind_txn.rs
crates/chat/src/session_preview.rs
crates/chat/src/usage.rs
crates/chat/tests/extension_context.rs
crates/chat/tests/persist.rs
crates/mcp/src/adapter.rs
crates/mcp/src/client.rs
crates/mcp/src/lib.rs
crates/mcp/src/output.rs
crates/mcp/src/runtime.rs
crates/mcp/tests/catalog.rs
crates/mcp/tests/http_client.rs
crates/mcp/tests/output.rs
crates/mcp/tests/runtime.rs
crates/mcp/tests/stdio_client.rs
crates/sampler/src/actor.rs
crates/sampler/src/budget.rs
crates/sampler/src/client.rs
crates/sampler/src/config.rs
crates/sampler/src/events.rs
crates/sampler/src/handle.rs
crates/sampler/src/models.rs
crates/sampler/src/scripted.rs
crates/sampler/src/stream/chat_completions.rs
crates/sampler/src/stream/messages.rs
crates/sampler/src/stream/mod.rs
crates/sampler/src/stream/responses.rs
crates/sampler/tests/chat_completions_sse.rs
crates/sampler/tests/messages_sse.rs
crates/sampler/tests/responses_sse.rs
crates/shell/src/extensions.rs
crates/shell/src/host.rs
crates/shell/src/lib.rs
crates/shell/src/session/actor.rs
crates/shell/src/session/commands.rs
crates/shell/src/session/compact.rs
crates/shell/src/session/events.rs
crates/shell/src/session/handle.rs
crates/shell/src/session/mentions.rs
crates/shell/src/session/mod.rs
crates/shell/src/session/rewind_cmd.rs
crates/shell/src/session/rewind_state.rs
crates/shell/src/session/spawn.rs
crates/shell/src/session/stationarity.rs
crates/shell/src/session/tool_calls.rs
crates/shell/src/session/turn.rs
crates/shell/tests/agents_md_discovery.rs
crates/shell/tests/cancel.rs
crates/shell/tests/extension_ops.rs
crates/shell/tests/extensions_e2e.rs
crates/shell/tests/mcp_lifecycle.rs
crates/shell/tests/mcp_policy.rs
crates/shell/tests/parity_matrix.rs
crates/shell/tests/policy.rs
crates/shell/tests/rewind.rs
crates/shell/tests/session_tui_events.rs
crates/shell/tests/skills_history.rs
crates/shell/tests/subscribe.rs
crates/shell/tests/tool_lifecycle.rs
crates/shell/tests/turn_loop.rs
crates/skills/tests/discovery.rs
crates/skills/tests/load.rs
crates/skills/tests/parse.rs
crates/tools/src/bridge.rs
crates/tools/src/dispatch.rs
crates/tools/src/implementations/load_skill.rs
crates/tools/src/lib.rs
crates/tools/src/presentation.rs
crates/tools/src/registry.rs
crates/tools/src/shell_state.rs
crates/tools/src/tool.rs
crates/tools/tests/agents_md.rs
crates/tools/tests/bash.rs
crates/tools/tests/bridge.rs
crates/tools/tests/dynamic_registry.rs
crates/tools/tests/edit_tools.rs
crates/tools/tests/load_skill.rs
crates/tools/tests/readonly_tools.rs
crates/types/tests/chat_completions.rs
crates/types/tests/extension_display.rs
crates/types/tests/messages.rs
crates/types/tests/responses.rs
crates/tandrio/src/cli.rs
crates/tandrio/src/config.rs
crates/tandrio/src/extensions_e2e_tests.rs
crates/tandrio/src/extensions_ui.rs
crates/tandrio/src/headless.rs
crates/tandrio/src/lib.rs
crates/tandrio/src/permission_headless.rs
crates/tandrio/src/permission_ui.rs
crates/tandrio/src/session_ui.rs
crates/tandrio/src/session_ui_tests.rs
crates/tandrio/src/tui/activity.rs
crates/tandrio/src/tui/activity_header.rs
crates/tandrio/src/tui/app.rs
crates/tandrio/src/tui/mod.rs
crates/tandrio/src/tui/render.rs
crates/tandrio/src/tui/scrollback.rs
crates/tandrio/src/tui/slash.rs
crates/tandrio/src/tui/tool_display.rs
crates/tandrio/src/tui/tool_renderers/edit.rs
crates/tandrio/src/tui/tool_renderers/execute.rs
crates/tandrio/src/tui/tool_renderers/list.rs
crates/tandrio/src/tui/tool_renderers/mcp.rs
crates/tandrio/src/tui/tool_renderers/read.rs
crates/tandrio/src/tui/tool_renderers/search.rs
crates/tandrio/src/tui/tool_renderers/skill.rs
crates/tandrio/src/tui/tool_renderers/task.rs
crates/tandrio/src/tui/transcript.rs
crates/tandrio/src/tui/turn_status.rs
crates/tandrio/tests/cli_config.rs
crates/tandrio/tests/headless.rs
crates/tandrio/tests/mcp_config.rs
crates/tandrio/tests/skills_cli.rs
```

**Interfaces:**
- Consumes: 现有 8 个库 crate 的公开 API（符号名不变）
- Produces: 短 package 名；`mcp::fixture_server_bin()` / `fixture_fault_bin()` 读 `MCP_FIXTURE_SERVER` / `MCP_FIXTURE_FAULT`，查找 `mcp_fixture_server` / `mcp_fixture_fault`

- [ ] **Step 1: 记录基线 package 名**

Run:

```bash
cargo metadata --offline --format-version 1 --no-deps \
  | python3 -c 'import json,sys; print("\n".join(sorted(p["name"] for p in json.load(sys.stdin)["packages"] if p["name"].startswith("tandrio"))))'
```

Expected: 恰好这些行（顺序可按 sort）：

```
tandrio
tandrio-agent
tandrio-chat
tandrio-mcp
tandrio-sampler
tandrio-shell
tandrio-skills
tandrio-tools
tandrio-types
```

- [ ] **Step 2: `git mv` 八个库目录（不要动 `crates/tandrio`）**

```bash
git mv crates/tandrio-types crates/types
git mv crates/tandrio-sampler crates/sampler
git mv crates/tandrio-tools crates/tools
git mv crates/tandrio-agent crates/agent
git mv crates/tandrio-chat crates/chat
git mv crates/tandrio-shell crates/shell
git mv crates/tandrio-mcp crates/mcp
git mv crates/tandrio-skills crates/skills
```

- [ ] **Step 3: 确认 workspace members 已失效**

Run: `cargo metadata --offline --format-version 1 --no-deps`

Expected: FAIL，报找不到 `crates/tandrio-types`（或其它旧 member 路径）。

- [ ] **Step 4: 用同一脚本改所有 `Cargo.toml`（含根 members）**

先把 Global Constraints 的脚本写到 `/tmp/rename_crates.py`。然后：

```bash
python3 /tmp/rename_crates.py \
  Cargo.toml \
  crates/types/Cargo.toml \
  crates/sampler/Cargo.toml \
  crates/tools/Cargo.toml \
  crates/agent/Cargo.toml \
  crates/chat/Cargo.toml \
  crates/shell/Cargo.toml \
  crates/mcp/Cargo.toml \
  crates/skills/Cargo.toml \
  crates/tandrio/Cargo.toml
```

Expected: 除 `crates/types/Cargo.toml` 与 `crates/skills/Cargo.toml` 可能只改 `name` 外，其余 listed 文件都 changed。根 `members` 变成：

```toml
members = [
    "crates/types",
    "crates/sampler",
    "crates/tools",
    "crates/agent",
    "crates/chat",
    "crates/shell",
    "crates/mcp",
    "crates/skills",
    "crates/tandrio",
]
```

`"crates/tandrio"` 这一行必须仍在（脚本不替换裸 `tandrio`）。

- [ ] **Step 5: 核对 Cargo.toml 终态（不要按片段重写整文件）**

打开改过的文件，确认：

- `crates/types/Cargo.toml`：`name = "types"`，无内部 path 依赖
- `crates/skills/Cargo.toml`：`name = "skills"`，无内部 path 依赖
- `crates/sampler/Cargo.toml`：`name = "sampler"`；`types = { path = "../types" }`；dev-dep `sampler = { path = ".", features = ["test-util"] }`
- `crates/tools/Cargo.toml`：`name = "tools"`；`skills` / `types` 的 path 指向 `../skills`、`../types`
- `crates/agent/Cargo.toml`：`name = "agent"`；`[dependencies]` 有 `skills`/`tools`/`types`；`[dev-dependencies]` **只有** `skills` 与 `tempfile`（不要把 `tools`/`types` 抄进 dev-deps）
- `crates/chat/Cargo.toml`：`name = "chat"`；`tools` / `types` path 已更新
- `crates/mcp/Cargo.toml`：`name = "mcp"`；`[[bin]]` 为 `mcp_fixture_server` / `mcp_fixture_fault`；`path` 仍是 `src/bin/fixture_server.rs` / `fixture_fault.rs`；`required-features = ["fixture-server"]` 仍只在 server bin
- `crates/shell/Cargo.toml`：`name = "shell"`；deps 为 `agent` `chat` `mcp` `sampler` `skills` `tools` `types`；dev-deps 里 `sampler` 仍带 `features = ["test-util"]`
- `crates/tandrio/Cargo.toml`：`name = "tandrio"` 与 `[[bin]] name = "tandrio"` 不变；库依赖短名 + 新 path；`[dev-dependencies]` 的 `sampler` 仍带 `features = ["test-util"]`，且不要在 `[dependencies]` 里给 `sampler` 加这个 feature

- [ ] **Step 6: 确认 package 名已换、编译仍因旧 `use` 失败**

Run:

```bash
cargo metadata --offline --format-version 1 --no-deps \
  | python3 -c 'import json,sys; d=json.load(sys.stdin); ids=set(d["workspace_members"]); print("\n".join(sorted(p["name"] for p in d["packages"] if p["id"] in ids)))'
```

Expected: 恰好

```
agent
chat
mcp
tandrio
sampler
shell
skills
tools
types
```

**不含** `tandrio-types` 等旧库名。

Run: `cargo check -p shell --offline`

Expected: FAIL，`unresolved import 'tandrio_…'`（或找不到 crate `tandrio_agent` 等）。

- [ ] **Step 7: 对 `crates/` 下匹配到的 `.rs` 再跑同一脚本**

`/tmp/rename_crates.py` 应已在 Step 4 写好。用 `rg` 现场枚举，不要只信 Files 静态名单（例如 `crates/mcp/tests/runtime.rs` 里有字符串 `tandrio-mcp-server`，替换后变成 `mcp-server`，测试只断言 `last_error` 非空，不断言该路径字面量）：

```bash
python3 /tmp/rename_crates.py $(rg -l 'tandrio_(types|sampler|tools|mcp|skills|agent|chat|shell)|TANDRIO_MCP_FIXTURE|tandrio_mcp_fixture|tandrio-(types|sampler|tools|mcp|skills|agent|chat|shell)' --glob '*.rs' crates)
```

Expected: `changed` 等于这次 `rg -l` 的文件集合。`crates/tandrio/src/main.rs` 不得出现。`crates/tools/src/anchored.rs` 的 `.tandrio-tmp-`、`tandrio-mvp` 测试字符串、`TANDRIO_MCP_HTTP_*` 不得被改。

- [ ] **Step 8: 手改核对 fixture 与 tempfile 前缀**

`crates/mcp/src/lib.rs` 必须是：

```rust
pub fn fixture_server_bin() -> PathBuf {
    fixture_bin("MCP_FIXTURE_SERVER", "mcp_fixture_server")
}

pub fn fixture_fault_bin() -> PathBuf {
    fixture_bin("MCP_FIXTURE_FAULT", "mcp_fixture_fault")
}
```

panic 文案必须含：

```text
cargo build -p mcp --bins --features fixture-server
```

`crates/tools/src/shell_state.rs` 的 tempfile 前缀必须是 `shell-`（由 `tandrio-shell-` 替换而来）：

```rust
builder.prefix("shell-");
```

`crates/tandrio/src/main.rs` 仍为 `use tandrio::{Cli, EnvSnapshot};`。
`crates/tools/src/shell_state.rs` 的 `const DROP_PREFIX: &str = "TANDRIO_";` 不动。
`crates/agent/src/prompt.rs` 的 `tandrio_user_dir` 与 `TANDRIO_HOME` 不动。

- [ ] **Step 9: 跑 workspace 测试（现有合同；不新增测试）**

Run: `cargo test --workspace --offline`

Expected: PASS。`Cargo.lock` 中库 package 名变为短名。不要预设 `MCP_FIXTURE_SERVER` / `TANDRIO_MCP_FIXTURE_SERVER`。

- [ ] **Step 10: 定向 fixture 测试**

Run:

```bash
cargo test -p mcp --test stdio_client --offline
cargo test -p shell --test extensions_e2e --offline
```

Expected: PASS。

- [ ] **Step 11: `crates/` 旧标识符必须为 0 命中；产品向标识仍在**

Run:

```bash
rg -n 'tandrio-(types|sampler|tools|mcp|skills|agent|chat|shell)|tandrio_(types|sampler|tools|mcp|skills|agent|chat|shell)|tandrio_mcp_fixture_|TANDRIO_MCP_FIXTURE_' crates
```

Expected: 无匹配。

Run:

```bash
rg -n 'use tandrio::' crates
rg -n 'TANDRIO_HOME|TANDRIO_API_KEY|tandrio_user_dir' crates
```

Expected: `use tandrio::` 仍在 `crates/tandrio/src/main.rs` 与 `crates/tandrio/tests/*.rs`；`TANDRIO_HOME` / `TANDRIO_API_KEY` / `tandrio_user_dir` 仍在。

- [ ] **Step 12: Commit**

```bash
git add Cargo.toml Cargo.lock crates
git diff --cached --check
git commit -m "$(cat <<'EOF'
refactor: drop tandrio prefix from library crates

EOF
)"
```

---

### Task 2: README 中英对照

**Files:**
- Modify: `README.md`（验证段落、Repository layout、Crate graph、What each crate owns、小节标题）
- Modify: `README.zh-CN.md`（对应段落）

**Interfaces:**
- Consumes: Task 1 的短 crate 名
- Produces: 当前文档与 `cargo test -p shell` / `crates/types` 一致；`cargo test -p tandrio`、`TANDRIO_*`、`~/.tandrio`、`### crates/tandrio`（二进制）不变

- [ ] **Step 1: 重建脚本并对两个 README 跑替换**

把 Global Constraints 的脚本重新写到 `/tmp/rename_crates.py`，然后：

```bash
python3 /tmp/rename_crates.py README.md README.zh-CN.md
```

Expected: 两个文件都 changed。抽查（只核对这些点；**不要**用下面的缩略 mermaid 覆盖原文，脚本会保留全部边）：

`README.md` 验证句变为：

```text
`cargo test -p shell --test extensions_e2e` and `cargo test -p tandrio extensions_e2e_tests` against loopback `mcp_fixture_server` / `fixture_fault`
```

目录树变为：

```text
│   ├── types/
│   ├── sampler/
│   ├── tools/
│   ├── mcp/
│   ├── skills/
│   ├── agent/
│   ├── chat/
│   ├── shell/
│   └── tandrio/             # the `tandrio` binary
```

依赖列表变为：

```text
shell   → agent, chat, sampler,
          mcp, tools, types
mcp     → tools, types
agent   → tools, types
tools   → types
chat    → types
sampler → types
```

mermaid：节点标签变为 `types[types]`、`sampler[sampler]`、`tools[tools]`、`mcp[mcp]`、`agent[agent]`、`chat[chat]`、`shell[shell]`、`bin[tandrio]`。下列边必须仍在：`mcp --> types`、`agent --> types`、`shell --> chat`、`shell --> sampler`、`shell --> tools`、`shell --> types`、`shell --> mcp`、以及 `bin` 到 `shell`/`agent`/`chat`/`sampler`/`types`/`tools`/`mcp`。不要增删边，也不要补 `skills` 节点。

表格 crate 列：`` `types` ``、`` `sampler` ``、`` `tools` ``、`` `mcp` ``、`` `agent` ``、`` `chat` ``、`` `shell` ``、`` `Tandrio` ``。

小节标题：`### crates/types` … `### crates/shell`；`### crates/tandrio` (binary) / `### crates/tandrio`（二进制）保持。

`TANDRIO_API_KEY`、`TANDRIO_HOME`、`~/.tandrio` 保持。

`README.zh-CN.md` 做同样抽查（验证句、目录树、依赖、mermaid、表格、小节标题）。

- [ ] **Step 2: 确认 README 没有旧库 crate 名，且二进制包命令仍在**

Run:

```bash
rg -n 'tandrio-(types|sampler|tools|mcp|skills|agent|chat|shell)|tandrio_(types|sampler|tools|mcp|skills|agent|chat|shell)|tandrio_mcp_fixture_' README.md README.zh-CN.md
rg -n 'cargo test -p tandrio ' README.md README.zh-CN.md
rg -n 'TANDRIO_API_KEY|TANDRIO_HOME' README.md README.zh-CN.md
```

Expected: 第一条无匹配；第二条仍命中 `cargo test -p tandrio extensions_e2e_tests`；第三条仍命中用户配置变量。

- [ ] **Step 3: Commit**

```bash
git add README.md README.zh-CN.md
git diff --cached --check
git commit -m "$(cat <<'EOF'
docs: rename library crates in README

EOF
)"
```

---

### Task 3: 未落地 spec / plan 中的 crate 路径

**Files:**（没有旧库 crate 名的文件跳过，不要为了改而改）

- Modify if matches: `docs/superpowers/specs/2026-09-08-tui-activity-group-design.md`
- Modify if matches: `docs/superpowers/specs/2026-09-10-tui-run-status-diamond-design.md`
- Modify if matches: `docs/superpowers/specs/2026-09-11-tui-transcript-chrome-design.md`
- Modify if matches: `docs/superpowers/specs/2026-09-11-tui-copy-status-model-design.md`
- Modify if matches: `docs/superpowers/specs/2026-09-11-tui-session-rename-design.md`
- Modify if matches: `docs/superpowers/specs/2026-09-11-tui-file-mentions-design.md`
- Modify if matches: `docs/superpowers/specs/2026-09-11-tui-queue-pane-design.md`
- Modify if matches: `docs/superpowers/plans/2026-09-08-tui-activity-group.md`
- Modify if matches: `docs/superpowers/plans/2026-09-10-tui-run-status-diamond.md`
- Modify if matches: `docs/superpowers/plans/2026-09-11-tui-transcript-chrome.md`
- Modify if matches: `docs/superpowers/plans/2026-09-11-tui-copy-status-model.md`
- Modify if matches: `docs/superpowers/plans/2026-09-11-tui-session-rename.md`
- Modify if matches: `docs/superpowers/plans/2026-09-11-tui-file-mentions.md`
- Modify if matches: `docs/superpowers/plans/2026-09-11-tui-queue-pane.md`

已知当前命中（实施时再 `rg` 一次）：

| 文件 | 例子 |
| --- | --- |
| `specs/2026-09-11-tui-transcript-chrome-design.md` | `` `tandrio-shell` 的 `SUMMARY_BUDGET_RESERVE_TOKENS` `` → `` `shell` `` |
| `plans/2026-09-08-tui-activity-group.md` | `use tandrio_shell::SessionEvent;` → `use shell::SessionEvent;` |
| `plans/2026-09-10-tui-run-status-diamond.md` | `use tandrio_types::InvocationOutcome;` → `use types::InvocationOutcome;`（`tandrio` library crate 那句不改） |
| `plans/2026-09-11-tui-transcript-chrome.md` | `crates/tandrio-chat` → `crates/chat`；`cargo test -p tandrio-chat` → `cargo test -p chat`；`tandrio_shell::SUMMARY_BUDGET_RESERVE_TOKENS` → `shell::SUMMARY_BUDGET_RESERVE_TOKENS`；`git add crates/tandrio-types` → `git add crates/types`。`crates/tandrio/src/...` 与 `cargo test -p tandrio` 不改 |
| `plans/2026-09-11-tui-copy-status-model.md` | `crates/tandrio-sampler` → `crates/sampler`；`crates/tandrio-shell` → `crates/shell` |
| `plans/2026-09-11-tui-session-rename.md` | `crates/tandrio-types` → `crates/types`；`crates/tandrio-shell` → `crates/shell`；`crates/tandrio-chat` → `crates/chat` |
| `plans/2026-09-11-tui-file-mentions.md` | `crates/tandrio-shell` → `crates/shell` |
| `plans/2026-09-11-tui-queue-pane.md` | `crates/tandrio-shell` → `crates/shell` |

**不要改：** overlay、mcp-skills、compaction、empty-session-discard、MVP、`2026-08-26`。activity-group / diamond 的 **spec** 当前可能无库 crate 名：先 `rg`，没有命中就跳过，不要为了改而改。

**Interfaces:**
- Consumes: Task 1 短名
- Produces: 未落地 plan 里的路径 / `-p` / `use` 可按新 crate 执行

- [ ] **Step 1: 重建脚本，对 spec 清单里的 spec+plan 全部传入（无命中则 changed 为 0）**

把 Global Constraints 的脚本重新写到 `/tmp/rename_crates.py`。先 `rg` 确认哪些文件有旧库 crate 名，再跑：

```bash
python3 /tmp/rename_crates.py \
  docs/superpowers/specs/2026-09-08-tui-activity-group-design.md \
  docs/superpowers/specs/2026-09-10-tui-run-status-diamond-design.md \
  docs/superpowers/specs/2026-09-11-tui-transcript-chrome-design.md \
  docs/superpowers/specs/2026-09-11-tui-copy-status-model-design.md \
  docs/superpowers/specs/2026-09-11-tui-session-rename-design.md \
  docs/superpowers/specs/2026-09-11-tui-file-mentions-design.md \
  docs/superpowers/specs/2026-09-11-tui-queue-pane-design.md \
  docs/superpowers/plans/2026-09-08-tui-activity-group.md \
  docs/superpowers/plans/2026-09-10-tui-run-status-diamond.md \
  docs/superpowers/plans/2026-09-11-tui-transcript-chrome.md \
  docs/superpowers/plans/2026-09-11-tui-copy-status-model.md \
  docs/superpowers/plans/2026-09-11-tui-session-rename.md \
  docs/superpowers/plans/2026-09-11-tui-file-mentions.md \
  docs/superpowers/plans/2026-09-11-tui-queue-pane.md
```

Expected: 上表有命中的文件 changed。抽查 `tui-transcript-chrome.md`：`crates/tandrio/src/tui/app.rs` 仍在；`crates/chat/src/actor.rs` 已替换。抽查 diamond plan：`tandrio library crate` / `` `Tandrio` library crate `` 仍在。

- [ ] **Step 2: 确认未落地清单无旧库名；历史文档仍保留旧名**

Run:

```bash
rg -n 'tandrio-(types|sampler|tools|mcp|skills|agent|chat|shell)|tandrio_(types|sampler|tools|mcp|skills|agent|chat|shell)' \
  docs/superpowers/specs/2026-09-08-tui-activity-group-design.md \
  docs/superpowers/specs/2026-09-10-tui-run-status-diamond-design.md \
  docs/superpowers/specs/2026-09-11-tui-transcript-chrome-design.md \
  docs/superpowers/specs/2026-09-11-tui-copy-status-model-design.md \
  docs/superpowers/specs/2026-09-11-tui-session-rename-design.md \
  docs/superpowers/specs/2026-09-11-tui-file-mentions-design.md \
  docs/superpowers/specs/2026-09-11-tui-queue-pane-design.md \
  docs/superpowers/plans/2026-09-08-tui-activity-group.md \
  docs/superpowers/plans/2026-09-10-tui-run-status-diamond.md \
  docs/superpowers/plans/2026-09-11-tui-transcript-chrome.md \
  docs/superpowers/plans/2026-09-11-tui-copy-status-model.md \
  docs/superpowers/plans/2026-09-11-tui-session-rename.md \
  docs/superpowers/plans/2026-09-11-tui-file-mentions.md \
  docs/superpowers/plans/2026-09-11-tui-queue-pane.md
```

Expected: 无匹配。

Run:

```bash
rg -l 'tandrio-types|tandrio-shell|tandrio_mcp' docs/superpowers/specs/2026-08-18-tandrio-mvp-design.md docs/superpowers/specs/2026-09-08-mcp-skills-design.md docs/superpowers/plans/2026-09-08-mcp-skills.md
```

Expected: 这三个历史文件仍列出（旧名保留）。

- [ ] **Step 3: Commit**

```bash
# 只 add Step 1 实际 changed 的文件，例如：
git add docs/superpowers/specs/2026-09-11-tui-transcript-chrome-design.md \
  docs/superpowers/plans/2026-09-08-tui-activity-group.md \
  docs/superpowers/plans/2026-09-10-tui-run-status-diamond.md \
  docs/superpowers/plans/2026-09-11-tui-transcript-chrome.md \
  docs/superpowers/plans/2026-09-11-tui-copy-status-model.md \
  docs/superpowers/plans/2026-09-11-tui-session-rename.md \
  docs/superpowers/plans/2026-09-11-tui-file-mentions.md \
  docs/superpowers/plans/2026-09-11-tui-queue-pane.md
git diff --cached --check
git commit -m "$(cat <<'EOF'
docs: update pending specs for short crate names

EOF
)"
```

只 add 实际 changed 的文件。若某文件本来无旧名、脚本未改，不要 `git add` 它。

---

### Task 4: 收尾验证

**Files:** 无新文件。核对 Task 1–3 的产物。

**Interfaces:**
- Consumes: 前三任务的树
- Produces: spec「验证」五条全部满足

- [ ] **Step 1: workspace 测试仍绿**

Run: `cargo test --workspace --offline`

Expected: PASS。

- [ ] **Step 2: metadata 短名**

Run:

```bash
cargo metadata --offline --format-version 1 --no-deps \
  | python3 -c 'import json,sys; d=json.load(sys.stdin); ids=set(d["workspace_members"]); print("\n".join(sorted(p["name"] for p in d["packages"] if p["id"] in ids)))'
```

Expected: 恰好

```
agent
chat
mcp
tandrio
sampler
shell
skills
tools
types
```

二进制仍是 `tandrio`，没有 `tandrio-types` 等旧库名。

- [ ] **Step 3: 全仓库代码侧旧库名清零；用户配置前缀仍在**

Run:

```bash
rg -n 'tandrio-(types|sampler|tools|mcp|skills|agent|chat|shell)|tandrio_(types|sampler|tools|mcp|skills|agent|chat|shell)|tandrio_mcp_fixture_|TANDRIO_MCP_FIXTURE_' crates README.md README.zh-CN.md
rg -n 'TANDRIO_API_KEY' crates/tandrio/src/config.rs
```

Expected: 第一条无匹配；第二条仍命中。

- [ ] **Step 4: 若 Task 4 没有代码改动则不另开 commit。** 若发现漏改，回到对应任务修，再跑 Step 1–3，把修复补进该任务的 commit（或补一个 `fix:` commit）。
