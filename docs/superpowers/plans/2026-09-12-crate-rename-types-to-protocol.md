# 库 crate `types` 改名为 `protocol` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 把库 crate `types` 的目录、package 名和 Rust `use` 路径改成 `protocol`；README 与未落地 spec/plan 跟代码一致。消掉 crate 名与 `pub mod types` 的 E0659 撞名。

**Architecture:** 纯机械改名。`git mv` 保留历史。禁止全局替换单词 `types`：Cargo 用精确键/path；Rust 用 `(?<!crate::)types::`，并跳过 `crates/skills/` 与 `crates/protocol/src/lib.rs` / `src/types.rs`。不改 API、依赖图、feature。现有 workspace 测试就是合同，不写新行为测试。

**Tech Stack:** Rust 2021 workspace、Cargo、现有 `cargo test --workspace --offline`。

**Spec:** `docs/superpowers/specs/2026-09-12-crate-rename-types-to-protocol-design.md`

## Global Constraints

- 只改这一个库 crate。其它 7 个库 crate 与二进制 `nanobuild` 一律不动。
- 禁止全局替换单词 `types`。只按本节脚本的精确模式改 workspace crate 标识。
- 不改 `pub mod types`、`crates/protocol/src/types.rs`、`TypesError`、`crates/skills` 的内部模块 `mod types`。
- 不改 `NANOBUILD_API_KEY`、`NANOBUILD_HOME`、`NANOBUILD_MODEL`、`~/.nanobuild`、`nanobuild_user_dir()`、`DROP_PREFIX = "NANOBUILD_"`、`use nanobuild::`。
- 不把内部 crate 收进 `[workspace.dependencies]`。不调整 crate 边界。
- 已落地历史 spec/plan 不改，包括 `2026-09-12-crate-rename-drop-nanobuild-prefix` 的 spec 与 plan（那次终态快照里的「改后 = types」不要回写）。本 spec 正文里作为「现在」出现的 `types` 也不要回写。
- 每个任务都要把本节脚本重新写到 `/tmp/rename_types_crate.py` 再跑。子 agent 不共享上一任务的 `/tmp` 文件。
- `Cargo.toml` 用脚本改，不要手抄本计划里的片段当完整文件（片段只供核对）。
- TDD 不适用。不要写新测试。

```python
# rename_types_crate.py — 从仓库根运行。按文件类型做精确替换，禁止单词级 types。
from pathlib import Path
import re
import sys

SKIP_REL = {
    "crates/protocol/src/lib.rs",
    "crates/protocol/src/types.rs",
}

def skip_path(rel: str) -> bool:
    rel = rel.replace("\\", "/")
    if rel in SKIP_REL:
        return True
    if rel.startswith("crates/skills/"):
        return True
    return False

def rewrite_cargo(text: str) -> str:
    text = text.replace('types = { path = "../types" }', 'protocol = { path = "../protocol" }')
    text = text.replace('"crates/types"', '"crates/protocol"')
    text = text.replace('name = "types"', 'name = "protocol"')
    return text

def rewrite_rust(text: str) -> str:
    text = text.replace("use ::types::", "use protocol::")
    text = re.sub(r"(?<!crate::)types::", "protocol::", text)
    return text

def rewrite_readme(text: str) -> str:
    reps = [
        ("### `crates/types`", "### `crates/protocol`"),
        ("│   ├── types/", "│   ├── protocol/"),
        ("types[types]", "protocol[protocol]"),
        ("--> types", "--> protocol"),
        ("| `types` |", "| `protocol` |"),
        ("/ `types` /", "/ `protocol` /"),
        ("→ types", "→ protocol"),
        (", types", ", protocol"),
    ]
    for old, new in reps:
        text = text.replace(old, new)
    return text

def rewrite_pending_doc(text: str) -> str:
    text = text.replace("crates/types", "crates/protocol")
    text = text.replace("use types::", "use protocol::")
    text = text.replace("-p types", "-p protocol")
    return text

def rewrite(path: Path) -> bool:
    rel = str(path).replace("\\", "/")
    if skip_path(rel):
        return False
    text = path.read_text(encoding="utf-8")
    name = path.name
    if name == "Cargo.toml" or name == "Cargo.lock":
        new = rewrite_cargo(text)
    elif path.suffix == ".rs":
        new = rewrite_rust(text)
    elif name in {"README.md", "README.zh-CN.md"}:
        new = rewrite_readme(text)
    elif path.suffix == ".md":
        new = rewrite_pending_doc(text)
    else:
        new = text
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

对照（实施后必须一致）：

| 目录 | package | Rust extern `use` |
| --- | --- | --- |
| `crates/protocol` | `protocol` | `protocol` |
| `crates/sampler` | `sampler` | `sampler` |
| `crates/tools` | `tools` | `tools` |
| `crates/mcp` | `mcp` | `mcp` |
| `crates/skills` | `skills` | `skills` |
| `crates/agent` | `agent` | `agent` |
| `crates/chat` | `chat` | `chat` |
| `crates/shell` | `shell` | `shell` |
| `crates/nanobuild` | `nanobuild` | `nanobuild` |

`crates/protocol/src/lib.rs` 仍为：

```rust
pub mod conversation;
pub mod error;
pub mod types;

pub use conversation::*;
pub use error::*;
pub use types::*;
```

---

### Task 1: 搬目录、改 Cargo、改 Rust crate 路径

**Files:**
- Move: `crates/types` → `crates/protocol`
- Modify: `Cargo.toml`（`members` 第一行）
- Modify: `crates/protocol/Cargo.toml`（`name`）
- Modify: `crates/sampler/Cargo.toml`、`crates/tools/Cargo.toml`、`crates/agent/Cargo.toml`、`crates/chat/Cargo.toml`、`crates/shell/Cargo.toml`、`crates/mcp/Cargo.toml`、`crates/nanobuild/Cargo.toml`（path 依赖键）
- Modify: `crates/{agent,chat,mcp,nanobuild,sampler,shell,tools}/**/*.rs` 中指向该 crate 的 `types::`；`crates/protocol/tests/*.rs` 的 `use ::types::`
- Do not modify: `crates/protocol/src/lib.rs`、`crates/protocol/src/types.rs`、`crates/skills/**`
- Modify: `Cargo.lock`（`cargo test` 会改写 package 名）

**Interfaces:**
- Consumes: 现有 `types` crate 公开 API（符号名不变，含 `TypesError`、`pub mod types`）
- Produces: package / extern crate 名 `protocol`；集成测试 `use protocol::*;`

- [ ] **Step 1: 记录基线 package 名**

Run:

```bash
cargo metadata --offline --format-version 1 --no-deps \
  | python3 -c 'import json,sys; d=json.load(sys.stdin); ids=set(d["workspace_members"]); print("\n".join(sorted(p["name"] for p in d["packages"] if p["id"] in ids)))'
```

Expected:

```
agent
chat
mcp
nanobuild
sampler
shell
skills
tools
types
```

- [ ] **Step 2: `git mv`（不要动其它 crate 目录）**

```bash
git mv crates/types crates/protocol
```

- [ ] **Step 3: 确认 workspace members 已失效**

Run: `cargo metadata --offline --format-version 1 --no-deps`

Expected: FAIL，找不到 `crates/types`。

- [ ] **Step 4: 重建脚本并改所有相关 `Cargo.toml`**

把 Global Constraints 的脚本写到 `/tmp/rename_types_crate.py`。然后：

```bash
python3 /tmp/rename_types_crate.py \
  Cargo.toml \
  crates/protocol/Cargo.toml \
  crates/sampler/Cargo.toml \
  crates/tools/Cargo.toml \
  crates/agent/Cargo.toml \
  crates/chat/Cargo.toml \
  crates/shell/Cargo.toml \
  crates/mcp/Cargo.toml \
  crates/nanobuild/Cargo.toml
```

Expected: 上列文件都 changed（`crates/mcp/Cargo.toml` 若只有 `types = { path = "../types" }` 也会 changed）。根 `members` 第一行是 `"crates/protocol"`，最后一行仍是 `"crates/nanobuild"`。

- [ ] **Step 5: 核对 Cargo.toml 终态（不要按片段重写整文件）**

- `crates/protocol/Cargo.toml`：`name = "protocol"`；依赖仍只有 `serde` / `serde_json` / `thiserror`（workspace），无内部 path 依赖
- `crates/agent/Cargo.toml`：`protocol = { path = "../protocol" }` 在 `[dependencies]`；`[dev-dependencies]` **只有** `skills` 与 `tempfile`
- `crates/nanobuild/Cargo.toml`：`name = "nanobuild"` 与 `[[bin]] name = "nanobuild"` 不变；`protocol` path 已更新；`sampler` 的 `test-util` 仍只在 `[dev-dependencies]`
- `crates/shell/Cargo.toml`：`[dependencies]` 与 `[dev-dependencies]` 里的 `types = { path = "../types" }` 都变成 `protocol = { path = "../protocol" }`
- 不要把内部 crate 写进根 `[workspace.dependencies]`

- [ ] **Step 6: 确认 package 名已换、编译仍因旧 `use types::` 失败**

Run: 与 Step 1 相同的 metadata 命令。

Expected:

```
agent
chat
mcp
nanobuild
protocol
sampler
shell
skills
tools
```

**不含** package `types`。

Run: `cargo check -p shell --offline`

Expected: FAIL，`unresolved import 'types'`（或找不到 crate `types`）。

- [ ] **Step 7: 对 Rust 源跑同一脚本（现场 `rg`，跳过 skills 与 protocol 库源）**

`/tmp/rename_types_crate.py` 应已在 Step 4 写好。脚本对 `crates/skills/`、`crates/protocol/src/lib.rs`、`crates/protocol/src/types.rs` 会自动 skip。

```bash
python3 /tmp/rename_types_crate.py $(rg -l 'use types::|use ::types::|(?<!crate::)types::' --glob '*.rs' crates)
```

Expected: `changed` 覆盖 agent/chat/mcp/nanobuild/sampler/shell/tools 以及 `crates/protocol/tests/*.rs`。下列文件 **不得** 出现在 changed 里：

- `crates/protocol/src/lib.rs`
- `crates/protocol/src/types.rs`
- `crates/skills/src/lib.rs` 及其它 `crates/skills/**`

`crates/protocol/tests/chat_completions.rs` 开头应变为：

```rust
use protocol::conversation::chat_completions::{
    encode_chat_completions, encode_chat_completions_with_options,
};
use protocol::*;
```

（`messages.rs` / `responses.rs` / `extension_display.rs` 同理：`use ::types::` 变成 `use protocol::`，去掉前导 `::`。）

`crates/chat/src/lib.rs` 的 `pub use types::UsageCompleteness` 变成 `pub use protocol::UsageCompleteness`。

- [ ] **Step 8: 手改核对保护项**

`crates/protocol/src/lib.rs` 必须仍是 Step 开头对照里的那 7 行（`pub mod types;` / `pub use types::*;`）。

`crates/skills/src/lib.rs` 仍为 `mod types;` 与 `pub use types::{` + `SkillError` 那组。

`crates/protocol/src/error.rs` 仍为 `pub enum TypesError`。

`crates/nanobuild/src/main.rs` 仍为 `use nanobuild::{Cli, EnvSnapshot};`。

- [ ] **Step 9: 跑 workspace 测试（现有合同；不新增测试）**

Run: `cargo test --workspace --offline`

Expected: PASS。`Cargo.lock` 中该 package 名为 `protocol`，没有库 package `types`。

- [ ] **Step 10: 定向 protocol 集成测试**

```bash
cargo test -p protocol --test chat_completions --offline
cargo test -p protocol --test messages --offline
cargo test -p protocol --test responses --offline
cargo test -p protocol --test extension_display --offline
```

Expected: PASS。

- [ ] **Step 11: crate 标识清零；内部模块仍在**

```bash
rg -n '"crates/types"|path = "\.\./types"|name = "types"' Cargo.toml crates/*/Cargo.toml
rg -n '^use ::types::' --glob '*.rs' crates
rg -n '^(pub )?use types::' --glob '*.rs' crates
```

第一条、第二条：无匹配。

第三条只允许这两处：

- `crates/protocol/src/lib.rs`：`pub use types::*;`
- `crates/skills/src/lib.rs`：`pub use types::{`

```bash
rg -n 'pub mod types' crates/protocol/src/lib.rs
rg -n 'mod types' crates/skills/src/lib.rs
rg -n 'TypesError' crates/protocol/src/error.rs
rg -n 'use nanobuild::' crates/nanobuild/src/main.rs
```

Expected: 都仍命中。

- [ ] **Step 12: Commit**

```bash
git add Cargo.toml Cargo.lock crates
git diff --cached --check
git commit -m "$(cat <<'EOF'
refactor: rename types crate to protocol

EOF
)"
```

只 add `Cargo.toml`、`Cargo.lock`、`crates/`。工作区里无关的 docs 脏文件不要 add。

---

### Task 2: README 中英对照

**Files:**
- Modify: `README.md`（目录树、Crate graph、mermaid、职责表、小节标题）
- Modify: `README.zh-CN.md`（对应段落）

**Interfaces:**
- Consumes: Task 1 的 `protocol` crate 名
- Produces: 文档与 `crates/protocol` 一致；`src/types.rs`、`### crates/nanobuild`、`cargo test -p nanobuild`、`NANOBUILD_*`、`~/.nanobuild` 不变

- [ ] **Step 1: 重建脚本并对两个 README 跑替换**

把 Global Constraints 的脚本重新写到 `/tmp/rename_types_crate.py`，然后：

```bash
python3 /tmp/rename_types_crate.py README.md README.zh-CN.md
```

Expected: 两个文件都 changed。抽查（**不要**用缩略 mermaid 覆盖原文）：

目录树：`│   ├── protocol/`，下面仍是 `sampler/` … `nanobuild/`。

依赖列表：

```text
shell   → agent, chat, sampler,
                    mcp, tools, protocol
mcp     → tools, protocol
agent   → tools, protocol
tools   → protocol
chat    → protocol
sampler → protocol
```

组合根句里是 `` `mcp` / `protocol` / `tools` ``。

mermaid：节点 `protocol[protocol]`；边 `sampler --> protocol`、`tools --> protocol`、`mcp --> protocol`、`agent --> protocol`、`chat --> protocol`、`shell --> protocol`、`bin --> protocol`。下列边必须仍在：`mcp --> tools`、`agent --> tools`、`shell --> agent`、`shell --> chat`、`shell --> sampler`、`shell --> tools`、`shell --> mcp`、`bin --> shell`（写作 `bin[nanobuild] --> shell`）、以及 `bin` 到 `agent`/`chat`/`sampler`/`tools`/`mcp`。不要增删边，不要补 `skills` 节点。

表格第一行 crate 列：`` `protocol` ``。职责英文仍以 `Protocol-agnostic` 开头（那是散文，不是 crate 名）。

小节标题：`### crates/protocol`。文内 `src/types.rs` **保留**。句子 `Internal conversation types plus one encoder per backend.` / `内部对话类型 + 每种 backend 一个编码器。` 保留（单词 types / 中文「类型」不是 crate 名）。

`NANOBUILD_API_KEY`、`NANOBUILD_HOME`、`~/.nanobuild`、`### crates/nanobuild` 保持。

- [ ] **Step 2: 确认 README 没有旧库 crate 路径，保护项仍在**

```bash
rg -n 'crates/types|types\[types\]|### `crates/types`' README.md README.zh-CN.md
rg -n 'src/types.rs' README.md README.zh-CN.md
rg -n 'cargo test -p nanobuild' README.md README.zh-CN.md
rg -n 'NANOBUILD_API_KEY|NANOBUILD_HOME' README.md README.zh-CN.md
```

Expected: 第一条无匹配；后三条仍命中。

- [ ] **Step 3: Commit**

```bash
git add README.md README.zh-CN.md
git diff --cached --check
git commit -m "$(cat <<'EOF'
docs: rename types crate to protocol in README

EOF
)"
```

---

### Task 3: 未落地 spec / plan 中的 crate 路径

**Files:**（没有 `crates/types` / `use types::`（workspace crate）/ `-p types` 的跳过）

- Modify if matches: `docs/superpowers/plans/2026-09-10-tui-run-status-diamond.md`
- Modify if matches: `docs/superpowers/plans/2026-09-11-tui-transcript-chrome.md`
- Modify if matches: `docs/superpowers/plans/2026-09-11-tui-session-rename.md`

也对这些文件跑一遍 `rg`（无命中则不要为了改而改、不要 git add）：

- `docs/superpowers/specs/2026-09-08-tui-activity-group-design.md`
- `docs/superpowers/specs/2026-09-10-tui-run-status-diamond-design.md`
- `docs/superpowers/specs/2026-09-11-tui-transcript-chrome-design.md`
- `docs/superpowers/specs/2026-09-11-tui-copy-status-model-design.md`
- `docs/superpowers/specs/2026-09-11-tui-session-rename-design.md`
- `docs/superpowers/specs/2026-09-11-tui-file-mentions-design.md`
- `docs/superpowers/specs/2026-09-11-tui-queue-pane-design.md`
- `docs/superpowers/plans/2026-09-08-tui-activity-group.md`
- `docs/superpowers/plans/2026-09-11-tui-copy-status-model.md`
- `docs/superpowers/plans/2026-09-11-tui-file-mentions.md`
- `docs/superpowers/plans/2026-09-11-tui-queue-pane.md`

已知当前命中：

| 文件 | 例子 |
| --- | --- |
| `plans/2026-09-10-tui-run-status-diamond.md` | `use types::InvocationOutcome;` → `use protocol::InvocationOutcome;`（`` `nanobuild` library crate `` 不改） |
| `plans/2026-09-11-tui-transcript-chrome.md` | `crates/types/src/conversation.rs` → `crates/protocol/src/conversation.rs`；`crates/types/tests/*.rs` → `crates/protocol/tests/*.rs`；`git add crates/types` → `git add crates/protocol` |
| `plans/2026-09-11-tui-session-rename.md` | `crates/types/src/…` → `crates/protocol/src/…` |

**不要改：** overlay、mcp-skills、compaction、empty-session-discard、MVP、`2026-08-26`、resume-picker-polish、`2026-09-12-crate-rename-drop-nanobuild-prefix` 的 spec/plan、本 types-to-protocol spec。`crates/nanobuild/src/...` 与 `cargo test -p nanobuild` 不改。

工作区若仍有无关脏 spec（activity-group-design、diamond-design），先 `rg`：无 `crates/types` 则不要 `git add`。

**Interfaces:**
- Consumes: Task 1 的 `protocol` 路径
- Produces: 未落地 plan 里的 `crates/protocol` / `use protocol::` 可按新 crate 执行

- [ ] **Step 1: 重建脚本，只传入 Task 3 清单里实际有命中的文件**

把 Global Constraints 的脚本重新写到 `/tmp/rename_types_crate.py`。先 `rg` 确认命中，再跑。对已知三份 plan：

```bash
python3 /tmp/rename_types_crate.py \
  docs/superpowers/plans/2026-09-10-tui-run-status-diamond.md \
  docs/superpowers/plans/2026-09-11-tui-transcript-chrome.md \
  docs/superpowers/plans/2026-09-11-tui-session-rename.md
```

若清单里其它文件 `rg` 也有 `crates/types` 或 workspace `use types::`，一并传入。Expected: 上表有命中的文件 changed。

抽查 transcript-chrome plan：`crates/nanobuild/src/tui/app.rs` 仍在；`crates/protocol/src/conversation.rs` 已替换。抽查 diamond plan：`` `nanobuild` library crate `` 仍在；`use protocol::InvocationOutcome;` 已替换。

- [ ] **Step 2: 确认未落地清单无旧 crate 路径；历史文档仍保留**

```bash
rg -n 'crates/types|use types::InvocationOutcome|-p types' \
  docs/superpowers/plans/2026-09-10-tui-run-status-diamond.md \
  docs/superpowers/plans/2026-09-11-tui-transcript-chrome.md \
  docs/superpowers/plans/2026-09-11-tui-session-rename.md
```

Expected: 无匹配。

```bash
rg -l 'crates/types|nanobuild-types' \
  docs/superpowers/specs/2026-09-12-crate-rename-drop-nanobuild-prefix-design.md \
  docs/superpowers/plans/2026-09-12-crate-rename-drop-nanobuild-prefix.md \
  docs/superpowers/specs/2026-08-18-nanobuild-mvp-design.md
```

Expected: 这些历史/快照文件仍列出。

- [ ] **Step 3: Commit**

只 add 实际 changed 的文件。若某文件脚本未改，不要 `git add`。

```bash
git add docs/superpowers/plans/2026-09-10-tui-run-status-diamond.md \
  docs/superpowers/plans/2026-09-11-tui-transcript-chrome.md \
  docs/superpowers/plans/2026-09-11-tui-session-rename.md
git diff --cached --check
git commit -m "$(cat <<'EOF'
docs: update pending specs for protocol crate name

EOF
)"
```

---

### Task 4: 收尾验证

**Files:** 无新文件。核对 Task 1–3 的产物。

**Interfaces:**
- Consumes: 前三任务的树
- Produces: spec「验证」五条全部满足

- [ ] **Step 1: workspace 测试仍绿**

Run: `cargo test --workspace --offline`

Expected: PASS。不要预设 fixture 环境变量。

再跑 spec 点名的四个 integration test（应已含在 workspace 里，再确认一遍）：

```bash
cargo test -p protocol --test chat_completions --offline
cargo test -p protocol --test messages --offline
cargo test -p protocol --test responses --offline
cargo test -p protocol --test extension_display --offline
```

Expected: PASS。

- [ ] **Step 2: metadata 含 `protocol`、不含 package `types`**

Run: 与 Task 1 Step 1 相同的 metadata 命令。

Expected:

```
agent
chat
mcp
nanobuild
protocol
sampler
shell
skills
tools
```

二进制仍是 `nanobuild`。

- [ ] **Step 3: 代码侧 crate 标识清零；内部模块与产品前缀仍在**

```bash
rg -n '"crates/types"|path = "\.\./types"|name = "types"' Cargo.toml crates/*/Cargo.toml
rg -n '^use ::types::' --glob '*.rs' crates
rg -n '^(pub )?use types::' --glob '*.rs' crates
rg -n 'NANOBUILD_API_KEY' crates/nanobuild/src/config.rs
```

Expected: 第一、二条无匹配；第三条仅 `crates/protocol/src/lib.rs` 与 `crates/skills/src/lib.rs`；第四条仍命中。

```bash
rg -n 'crates/types|types\[types\]' README.md README.zh-CN.md
```

Expected: 无匹配。`src/types.rs` 在 README 中仍在。

- [ ] **Step 4: 若 Task 4 没有代码改动则不另开 commit。** 若发现漏改，回到对应任务修，再跑 Step 1–3，把修复补进该任务的 commit（或补一个 `fix:` commit）。
