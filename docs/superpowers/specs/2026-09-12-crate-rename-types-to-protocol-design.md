# 库 crate `types` 改名为 `protocol`

日期：2026-09-12
状态：待审核

范围：把刚去掉 `nanobuild-` 前缀的库 crate `types` 再改名为 `protocol`（目录、package 名、Rust `use` 路径）；`README.md` / `README.zh-CN.md`；尚未落地且之后还要执行的 spec / plan 中对该 crate 的引用。不取代任何既有功能规格。其它 7 个库 crate 与二进制 `nanobuild` 不动。

姊妹 spec：`2026-09-12-crate-rename-drop-nanobuild-prefix-design.md`（那次改名的快照，本文不回写）。

## 背景

去掉产品前缀后，该 crate 叫 `types`。同 crate 里还有 `pub mod types`（`ApiBackend` / `AuthScheme`），集成测试 `use types::*;` 会变成 rustc `E0659`。当时用 `use ::types::` 消歧，但 crate 名本身太泛，也容易和 `crates/skills` 的内部模块 `mod types` 在阅读时搅在一起。

OpenAI Codex 没有叫 `types` 的 crate。职责最接近的是目录 `protocol`、package `codex-protocol`，对话条目在 `codex_protocol::models`。按「库 crate 去掉产品前缀」的规则，短名是 `protocol`。

## 目标

1. 该 crate 的目录、package、`use` 路径从 `types` 改为 `protocol`。职责与公开 API 符号不变。
2. 消掉 crate 名与 `pub mod types` 的撞名；集成测试写 `use protocol::*;`，不再需要 `use ::types::`。
3. README 与未落地 spec / plan 中的该 crate 路径、`-p` 包名、`use` 示例与代码一致。
4. 纯改名：不改 API、依赖图、feature、运行时行为。

## 非目标

- 不改另外 7 个库 crate 的名字
- 不改二进制 crate `nanobuild`、`use nanobuild::`、CLI、用户环境变量、`~/.nanobuild`
- 不把该 crate 的内部模块 `pub mod types` 改名，不改文件 `src/types.rs`
- 不改 `TypesError` 以及 `crates/skills` 的内部模块 `mod types`
- 不把内部 crate 收进 `[workspace.dependencies]`
- 不调整 crate 边界
- 不改已实现 / 已落地的历史 spec 和 plan（含 `2026-09-12-crate-rename-drop-nanobuild-prefix` 的 spec/plan：那是当时快照）

## 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 新名字 | `protocol` | 对齐 Codex 的 `protocol` / `codex-protocol`；不与现有 `conversation` / `types` 模块撞名 |
| 不选 `sampling` | — | 和旁边的 `sampler` 太像 |
| 不选只改内部模块 | — | crate 名仍然空，也不跟 Codex 走 |
| 内部 `pub mod types` | 保留 | 撞名因 crate 改名消失；这次不顺手改模块布局 |
| `TypesError` | 保留 | 只在本 crate 内部使用；改名错误类型超出范围 |
| 替换粒度 | 只替换 **crate 标识**，禁止全局替换单词 `types` | `types` 是普通词，skills 内部模块、`pub mod types`、散文都会误伤 |
| 历史文档 | 已落地的不动 | 与前一次 crate 改名同一政策 |
| 搬目录 | `git mv` | 保留文件历史 |

## 命名对照

| 现在（目录 / package / `use`） | 改后 |
| --- | --- |
| `crates/types` / `types` / `types` | `crates/protocol` / `protocol` / `protocol` |

其余 workspace members 不变。`members` 里该行仍排第一，只把路径换成 `crates/protocol`。

## Cargo 与代码

### 要改

- `git mv crates/types crates/protocol`
- 根 `Cargo.toml`：`"crates/types"` → `"crates/protocol"`
- `crates/protocol/Cargo.toml`：`name = "types"` → `name = "protocol"`
- 各依赖方（`sampler` / `tools` / `agent` / `chat` / `shell` / `mcp` / `nanobuild`）的 `types = { path = "../types" }` → `protocol = { path = "../protocol" }`（含 `[dev-dependencies]` 里同样写法）
- 其它 crate 里指向该 workspace crate 的路径：
  - `use types::` / `use types::{` → `use protocol::` / `use protocol::{`
  - 限定路径 `types::Foo` / `types::conversation::…` → `protocol::…`
  - `pub use types::UsageCompleteness`（`chat`）→ `pub use protocol::UsageCompleteness`
- `crates/protocol/tests/*.rs`：`use ::types::` / `use ::types::*;` → `use protocol::` / `use protocol::*;`（crate 不再与 `pub mod types` 同名，不必保留前导 `::`）
- `Cargo.lock` 中该 package 名随 `cargo test` 改写，一并提交

### 不改（禁止子串/单词级替换 `types`）

| 位置 | 为什么 |
| --- | --- |
| `crates/protocol/src/lib.rs` 的 `pub mod types;`、`pub use types::*;` | 内部模块 |
| `crates/protocol/src/types.rs` 文件名与模块内容 | 内部模块 |
| `crates/skills/src/types.rs`、`mod types`、`use crate::types::`、`pub use types::{SkillError, …}` | skills 自己的模块，该 crate **不依赖** `protocol` |
| `TypesError`、`TypesError::…` | 错误类型名，不是 crate 名 |
| 注释、README 职责说明里的英文单词 types（如 “Internal conversation types”） | 散文 |
| 历史 spec/plan 正文里作为「当时」出现的 `types` / `nanobuild-types` | 快照 |

判定规则：只改 **workspace crate 标识**（Cargo `name` / `path` / `members`，以及其它 crate 里的 extern crate 路径）。`use crate::types` 和 `pub mod types` 一律不动。

`pub use types::` 是歧义点：`chat` 里那行是 workspace crate，要改；`skills` 与 `protocol` 源码里的是本 crate 模块，不改。按文件所属 crate 判断，不要一条正则打全仓库。

## 文档

### 必改

`README.md` 与 `README.zh-CN.md`：

- 目录树 `types/` → `protocol/`
- 依赖列表末尾的 `types` → `protocol`（`shell → … types`、`mcp → tools, types` 等）
- mermaid：节点 `types[types]` → `protocol[protocol]`；所有 `--> types` 与 `types` 作为节点的边改到 `protocol`；不要增删边，不要动 `bin[nanobuild]`
- 职责表 crate 列 `` `types` `` → `` `protocol` ``
- 小节标题 `### crates/types` → `### crates/protocol`；文内 `src/types.rs` **保留**（那是内部模块文件）

产品向的 `NANOBUILD_*`、`~/.nanobuild`、命令 `nanobuild`、`cargo test -p nanobuild`、`### crates/nanobuild` 不变。

### 未落地 spec / plan

只改同时满足以下条件的文件：

1. spec 状态含「待审核」或「待实现」或「待实施」，或与之对应、仍要执行的 plan
2. 正文出现该库 crate 的目录、package 名、`use types::`（指 workspace crate）、或 `cargo test -p types` / `git add crates/types`

当前已知命中（实施时再 `rg`，没有命中就跳过）：

| 文件 | 例子 |
| --- | --- |
| `plans/2026-09-10-tui-run-status-diamond.md` | `use types::InvocationOutcome;` → `use protocol::InvocationOutcome;`（`` `nanobuild` library crate `` 不改） |
| `plans/2026-09-11-tui-transcript-chrome.md` | `crates/types/src/conversation.rs` → `crates/protocol/src/conversation.rs`；`git add crates/types` → `git add crates/protocol` |
| `plans/2026-09-11-tui-session-rename.md` | `crates/types/src/…` → `crates/protocol/src/…` |

`crates/nanobuild/src/...` 与 `cargo test -p nanobuild` 不改。

### 不改

- `2026-09-12-crate-rename-drop-nanobuild-prefix` 的 spec 与 plan（对照表里的「改后 = types」是那次的终态快照）
- MVP、mcp-skills、compaction-full-replace、empty-session-discard、overlay、`2026-08-26` TUI、resume-picker-polish
- 本 spec 正文里作为「现在」出现的旧名 `types` 不要在实施时回写

## 错误与兼容

仓库内一次性改名，不对旧 package 名 `types` 做 Cargo alias。漏改的 extern `use types::` 由编译失败暴露。`crates/skills` 与 `protocol` 内部模块仍叫 `types`，这是故意的。

## 验证

1. `cargo test --workspace --offline` 通过（现有测试，不新增行为用例）。
2. `cargo test -p protocol --test chat_completions --offline`、`--test messages`、`--test responses`、`--test extension_display` 通过；测试里是 `use protocol::`，不是 `use ::types::`。
3. `cargo metadata --offline --format-version 1 --no-deps` 的 workspace package 名为：`agent` `chat` `mcp` `nanobuild` `protocol` `sampler` `shell` `skills` `tools`。**没有** package `types`。二进制仍是 `nanobuild`。
4. `crates/` 内不得再有 workspace crate 路径 `"crates/types"`、`path = "../types"`、`name = "types"`（package）、以及其它 crate 里的 extern `use types::` / `use ::types::`。
5. 必须仍在：`crates/protocol/src/lib.rs` 的 `pub mod types`；`crates/skills` 的 `mod types` / `pub use types::{`（SkillError 那组）；`TypesError`；`use nanobuild::`；`NANOBUILD_API_KEY` / `NANOBUILD_HOME` / `nanobuild_user_dir`。

## 实施顺序

1. `git mv crates/types crates/protocol`
2. 改根 `members` 与各 `Cargo.toml` 的 `name` / path 依赖键
3. 按「crate 标识」规则改 Rust `use` 与限定路径（skills 源码与 `protocol` 的 `src/lib.rs` / `src/types.rs` 跳过）
4. 改 README 与未落地 spec / plan
5. 跑验证清单
