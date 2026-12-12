# Shell 命令 AST 只读前置判定与并行派发设计

日期：2026-11-30  
状态：待评审  
范围：`Cargo.toml`、`crates/tools`、`crates/shell`、`crates/tandrio`  
参考：`Qwen Code (HEAD 4e151380)`：`packages/core/src/core/coreToolScheduler.ts:1792-1826`（`isToolCallConcurrencySafe`）、`packages/core/src/utils/shellReadOnlyChecker.ts`（`isShellCommandReadOnly`）、`packages/core/src/utils/shellAstParser.ts`（`isShellCommandReadOnlyAST` / `classifyShellCommandSafety`）、`packages/core/src/utils/shell-safety-rules.ts`、`packages/core/src/utils/git-config-safety.ts`

## 1. 背景与动机（Intent & Why）

当前 Tandrio 在 [tool_calls.rs](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/tool_calls.rs#L663-L694) 的 `mutation_lock_key` 中将内置 `"bash"` 工具无条件映射为 `MutationLockKey::Exclusive`。只要模型在同一轮次返回多条只读探测命令（例如并行的 `git status`、`git diff`、`rg`、`find`），或将只读 `bash` 与 `read_file` / `list_dir` / `grep` 混合返回，调度器都会退化为逐条独占串行执行，白白浪费并行延迟收益。

本次改造目标是在派发前基于 **Shell AST 结构** 判断 `bash` 命令是否只读：

- **不采纳 Codex 直接信任模型的做法**（Codex 无条件认为 shell 可并行），而是严格依据命令内容判定，只有确认为只读的命令才允许并发；语法错误、未知命令、写操作或环境风险一律 fail-closed 按独占串行（`Exclusive`）处理。
- **与 Qwen Code 调度器有意识地取不同保守度**：Qwen Code 的调度分区（`coreToolScheduler.ts:1792-1826`，于 `coreToolScheduler.ts:1819` 调用同步正则版 `isShellCommandReadOnly`）是**故意**使用同步正则版判定只读的，原因有二——分区必须同步运行，且正则版刻意比 AST 版更保守；AST 版（`isShellCommandReadOnlyAST` / `isShellCommandReadOnlyASTInDirectory`）在 Qwen 中用于权限判定等场景（见 `permission-manager.ts:740-742`、`memory-scoped-agent-config.ts:350`、`hosted-monitor-session.ts:80`），而非调度分区。另外 Qwen 调度分区有一条例外：`source === 'code_mode'` 来源的 shell 调用（`canonicalName === ToolNames.SHELL && kind === Kind.Execute`，`coreToolScheduler.ts:1803-1810`；若入参被 hook 替换则 `isConcurrencySafe` 于 `L1878-1888` 屏蔽 `source` 使豁免失效，headless 分区亦不传 `source`）在调度分区中无条件并发。Tandrio 为原生 Rust 工程，直接引入原生 `tree-sitter` 与 `tree-sitter-bash` 在调度侧做**纯同步、微秒级** AST 判定——允许并发的命令范围比 Qwen 的同步正则调度器更宽（保守程度低于 Qwen 调度器，并非填补 Qwen 调度器的短板），以换取对 `rg`/`sort`/`tree`/`uniq`/`printf`、`2>&1` 等常见只读命令的更高并行度并规避正则版解析缺陷，同时在 Tandrio 侧额外通过移除 `cd`/顶层赋值、本地 `.git/config` 探测与 `ShellState.exports` 校验收紧安全边界。

同时，摸底现状发现两项必须在本设计内一并闭环的基础设施缺口：
1. `FileOpLock`（[file_op_lock.rs](file:///Users/wjs/work/ossp/tandrio/crates/tools/src/file_op_lock.rs#L23-L41)）仅有路径粒度的 `SharedPath` / `WritePath` 与全局独占 `Exclusive`，缺少“全局共享读（`SharedRead`）”模式；
2. `BashRegistry`（[bridge.rs](file:///Users/wjs/work/ossp/tandrio/crates/tools/src/bridge.rs#L34-L620)）按单槽位 `ActiveBashCallState` / `ForegroundSlot` 存储前台任务时，若两个前台只读 `bash` 并发，后者会覆盖前者，导致前者的 `ForegroundBashCleared` 丢失（`Ctrl+B` 状态卡死）且 `kill()` 漏杀进程组；同时，只读并发 `bash` 不应写回会话 `ShellState`（`cwd` / `exports`）。

---

## 2. 目标、非目标与反目标（Goals, Non-Goals, Anti-Goals）

### 目标（Goals）

1. 在 `crates/tools` 新增基于 `tree-sitter = "0.25"` + `tree-sitter-bash = "0.25"` 的同步 AST 安全分类器（`ShellCommandSafety::{ReadOnly, Write, Unknown}`），完整复刻 Qwen `shellAstParser.ts`、`shell-safety-rules.ts` 与 `git-config-safety.ts` 的 AST 遍历、子命令白/黑名单、参数展开拦截、`\\\n` 续行归一化复检与本地 `.git/config` 风险探测。
2. 适配 Tandrio 跨前台调用持久化 `ShellState`（`cwd` + `exports`）的会话语义：从只读根命令白名单中移除 `cd`，并将顶层变量赋值（`FOO=bar`）及改变当前 shell 会话状态的内建命令（`cd`/`pushd`/`popd`/`export`/`unset`/`readonly`/`declare`/`typeset`/`local`/`source`/`.`）统一判为非只读（`Unknown` -> `Exclusive`）；被判定为只读并发执行的 `bash` 通过 `ToolContext.read_only_bash = true` 跳过 `ShellState` 回写与临时状态文件生成。
3. 在 `crates/tools/src/file_op_lock.rs` 与 `crates/shell/src/session/tool_calls.rs` 引入全局共享读锁模式 `SharedRead`：允许多个只读 `bash` 之间、以及只读 `bash` 与 `SharedPath`（`read_file`/`list_dir`/`grep`）并发执行，同时与任意 `WritePath`（`write_file`/`edit_file`）和 `Exclusive`（非只读 `bash`、MCP 等）严格双向互斥并保持防饥饿 FIFO 排队。
4. 将 `crates/tools/src/bridge.rs` 中的 `BashRegistry` 从单槽位重构为按 `call_id` 维护多活前台表 + 按 `generation` 维护取消令牌表，修复并发前台 `bash` 互相覆盖导致的 `ForegroundBashCleared` 丢失（`Ctrl+B` 失效）与 `kill()` 漏杀问题。
5. 维持 `bash` 取消时的优雅异步收尾（`is_mutating_slot("bash", _) == true`），不因 `SharedRead` 降级而对 `BashTool` 任务直接调用裸 `JoinHandle::abort()`，确保进程组 `SIGTERM -> SIGKILL` 清理与 ACP `CommandHandle::release()` 协议完整执行。

### 非目标（Non-Goals）

1. 不修改流式阶段 `StreamToolDispatcher::is_early_eligible`（仍仅对内置 `read_file` / `grep` / `list_dir` 提前派发），避免在响应流完成前或 `StopReason::MaxTokens` 截断时提前派生外部子进程或弹出权限确认框。
2. 不修改 `bash` 的权限策略与默认自动放行表（`AUTO_ALLOW_TOOLS` 不变，`bash` 权限仍完全由既有 `PermissionPolicy`、会话授权和 `/always-approve` 决定）。
3. 不尝试提取 `bash` 命令访问的具体文件路径来降级为 `SharedPath`；也不移植本次无关的 `extractCommandRules` 通配符提取函数。

### 反目标（Anti-Goals）

1. 禁止信任模型自报任何 `read_only` 参数。
2. 禁止在语法错误（`root.has_error()`）、空串、未知命令、含展开的敏感命令参数或 `.git/config` 探测异常时 fail-open。
3. 禁止使用 Rust `regex` 不支持的 lookaround 语法（如 JS 的 `(?!\s*\()`）或存在指数回溯风险的正则。
4. 禁止在远程工作区（`!commands.is_native()` 或 `logical_operation == true`）读取本机文件系统伪造 `.git/config` 探测结果；远程工作区遇到 `git diff` / `git status` 必须 fail-closed 返回 `Unknown`。

---

## 3. 约束条件（Constraints）

- **解析器零锁线程复用**：`tree_sitter::Language` 通过 `OnceLock` 初始化一次；`tree_sitter::Parser` 通过 `thread_local! { static PARSER: RefCell<Option<Parser>> }` 线程内复用，若初始化或 `parse` 失败一律 fail-closed 返回 `Unknown`。
- **`\\\n` 行续接绕过防护**：`tree-sitter-bash` 对双引号内 `"$\\\n(touch ...)"` 不会像真实 `/bin/sh` 那样折叠续行再识别命令替换；当初始判定为 `ReadOnly` 且命令含 `"\\\n"` 时，必须对 `command.replace("\\\n", "")` 做单次复检（通过布尔参数限制仅复检一层，避免构造输入递归），复检非 `ReadOnly` 则降级为 `Unknown`。
- **有效工作目录与持久化环境变量对齐**：
  - 本地 `.git/config` 风险探测必须读取 `ctx.bridge.shell_state()` 当前非空的 `cwd`（为空时回退 `ctx.cwd`），与 `BashTool::run` 实际 `cd` 的目录严格一致；`git config` 子进程设置 `1s` 超时与 `64KiB` 输出上限，退出码 `1` 视为无风险，其余非零退出/超时/I/O 错误/格式异常一律按有风险（`Unknown`）fail-closed。
  - **跨回合 `ShellState.exports` 防护**（我们的默认决定 / Our Call）：`ShellState` 结构体字段保持不变（仅 `cwd` 与 `exports: String`，确保跨 crate 构造兼容性），新增只读解析方法 `ShellState::parse_exports(&self) -> Option<Vec<(String, String)>>` 解析 `apply_dump` 生成的 `export K='V'\n` 文本。在非空 `exports` 下，若文本无法完整解析，或命中 `has_unsafe_shell_env_override`：
    1. 移除了本地只读 Git 命令不会触发且常由 IDE/SSH 终端注入的远端认证变量（`GIT_SSH`、`GIT_SSH_COMMAND`、`GIT_ASKPASS`）；
    2. 对纯高危劫持变量（`GIT_EXTERNAL_DIFF`、`GIT_DIR`、`GIT_WORK_TREE`、`GIT_COMMON_DIR`、`GIT_INDEX_FILE`、`GIT_EXEC_PATH`、`GIT_CONFIG`、`GIT_CONFIG_PARAMETERS`、`GIT_CONFIG_COUNT`、`LD_PRELOAD`、`DYLD_INSERT_LIBRARIES`、`IFS`），只要在 `exports` 或宿主 `std::env` 中非空，即无条件拦截判为非只读（`Unknown` -> `Exclusive`）；
    3. 对用户配置类变量（`GIT_CONFIG_GLOBAL`、`GIT_CONFIG_SYSTEM`、`GIT_CONFIG_NOSYSTEM`、`RIPGREP_CONFIG_PATH`、`BASH_ENV`、`ENV`），仅当其在 `exports` 中的值与宿主当前 `std::env::var(k)` 不一致（即会话内被新增或篡改）时才 fail-closed 拦截，避免 `apply_dump` 捕获开发者启动配置后在下一轮全部误杀；
    同时将解析出的 `exports` 环境变量叠加到 `git -C <cwd> config` 子进程（不使用 `.env_clear()`，保持与 `wrap_restore_only` 一致）。
  - **同批次前序可变槽位防 TOCTOU 降级**（我们的默认决定 / Our Call）：在 `Coordinator::dispatch_selected` 调用 `preflight_one` 时，若同批前序槽位 `0..index` 中存在尚未完成且锁键可变或尚未完成 preflight 的槽位（`(0..index).any(|k| !self.slots[k].finished && (self.slots[k].lock_key.is_mutating() || pending.contains(&k)))`，注意不看 `slot.mutating`，以免 `SharedRead` 只读 `bash` 阻塞后续 `git status`/`git diff`），则直接向本条 `bash` 传入 `GitConfigProbe::UnavailableFailClosed`，避免基于过期目录或旧 `.git/config` 误将排在写操作之后的 `git diff`/`git status` 判为 `SharedRead`（且不阻塞其他可安全确认只读的 `ls`/`cat` 等命令，也不推迟权限弹窗时机）。
- **既有单测向后兼容**：`ToolContext::new(...)` 中 `read_only_bash` 默认 `false`，直接调用 `BashTool::run` 的底层测试维持原有 `capture_shell_state = !immediate_bg` 行为不变；仅由调度器对 `MutationLockKey::SharedRead` 的 `bash` 显式注入 `with_read_only_bash(true)`。
- **离线构建约束说明**：当前本地 Cargo 缓存尚无 `tree-sitter` / `tree-sitter-bash`，在实施阶段合入 `Cargo.toml` 变更时需先执行一次联网 `cargo fetch` 写入 `Cargo.lock` 与本地缓存，随后即可继续 `--offline` 增量编译与测试。

---

## 4. 方案对比与选型（Approaches）

| 维度 | 方案 A（选定）：原生 `tree-sitter` + `tree-sitter-bash` | 方案 B（放弃）：纯 Rust Shell 解析器（如 `brush-parser`） | 方案 C（放弃）：`crates/tools` 自研轻量 Bash AST |
| --- | --- | --- | --- |
| **AST 语义一致性** | 与 Qwen `shellAstParser.ts` 共用完全相同的 `tree-sitter-bash` 语法节点名、字段名与 `has_error()` 语义，可 1:1 复刻全部安全规则与回归测试集 | AST 结构与 `tree-sitter-bash` 不同，`hasError`、拼接展开与 `${two@P}` 等边界需重新适配，存在语义偏差风险 | Bash 引号、嵌套 `$()`、heredoc、续行、参数展开边界极多，极易遗漏绕过或误杀 |
| **运行模式与性能** | 纯同步微秒级解析，无需 WASM / 异步初始化 | 纯同步，但规则需重写验证 | 纯同步 |
| **依赖与体积代价** | 引入 2 个 crate（Release 约增 0.8~1.2MB，首次 C 编译 1~2s；复用既有 `cc` 链路，同机 Codex 亦采用 `0.25`） | 同样需首次联网拉依赖；无 C 编译 | 零外部依赖 |

**结论**：采用方案 A（`tree-sitter = "0.25"` + `tree-sitter-bash = "0.25"`，在根 `Cargo.toml` 的 `[workspace.dependencies]` 中声明并在 `crates/tools/Cargo.toml` 引用）。

---

## 5. 详细设计（Chosen Design）

### 5.1 `crates/tools`：Shell AST 只读判定模块（`crates/tools/src/shell_ast/`）

在 `crates/tools/src/shell_ast/` 下拆分三个子文件并在 `crates/tools/src/lib.rs` 导出公共 API：
- `crates/tools/src/shell_ast/mod.rs`：Parser 线程局部复用、AST 遍历与命令安全分类；
- `crates/tools/src/shell_ast/safety_rules.rs`：`sed` / `awk` 线性扫描分类器与 glob/brace 展开检测；
- `crates/tools/src/shell_ast/git_config.rs`：仓库本地 `diff.external` / `core.fsmonitor` 风险探测。

#### 5.1.1 公共类型与入口签名

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellCommandSafety {
    ReadOnly,
    Write,
    Unknown,
}

#[derive(Debug, Clone)]
pub enum GitConfigProbe<'a> {
    /// 纯语法分类，跳过本地 Git 配置检查（对应 Qwen `classifyShellCommandSafety`）。
    Skip,
    /// 在本地实际工作目录与已解析的会话环境变量下执行 `git -C <dir> config` 风险探测。
    LocalDir {
        cwd: &'a Path,
        /// `ShellState.exports` 的解析结果；`None` 表示非空但无法安全解析（此时探测将 fail-closed）。
        env: Option<Vec<(String, String)>>,
    },
    /// 远程、非原生命令后端，或同批次前序存在未完成的 `Exclusive`/`WritePath` 槽位；无法安全探测目标工作区 Git 配置，涉及 `git diff` / `git status` 时一律 fail-closed。
    UnavailableFailClosed,
}

pub fn classify_shell_command_safety(command: &str) -> ShellCommandSafety;
pub fn classify_shell_command_safety_with_probe(
    command: &str,
    git_probe: GitConfigProbe<'_>,
) -> ShellCommandSafety;
pub fn is_shell_command_read_only_ast(command: &str, git_probe: GitConfigProbe<'_>) -> bool;
```

判定基本原则：
- `command.trim().is_empty()` -> `Unknown`（对应 `is_shell_command_read_only_ast` 返回 `false`）；
- `parse_shell_command(command)` 失败、`root.named_child_count() == 0`、`root.has_error()` 或 `root.named_children` 中不存在任何非 `"comment"` 节点（即纯 `# ...` 注释串）-> `Unknown`；
- 合并策略 `merge_safety(results)`：`Write` 优先级高于 `Unknown`，全部为 `ReadOnly` 才返回 `ReadOnly`（保证在复合语句如 `ls && rm a` 中仍能识别出 `Write`，同时绝不将 `Unknown` 放宽为 `ReadOnly`）；
- **双引号续行复检**：仅在最外层（`allow_continuation_recheck = true`）且初判为 `ReadOnly` 且 `command.contains("\\\n")` 时，对 `command.replace("\\\n", "")` 调用内部函数（`allow_continuation_recheck = false`），若复检结果不是 `ReadOnly` 则降级为 `Unknown`；
- 仅当 `safety == ShellCommandSafety::ReadOnly` 时才进入 `.git/config` 风险探测，探测有风险或不可用时降级为 `Unknown`。

#### 5.1.2 AST 语句节点、重定向与展开规则（对齐 `shellAstParser.ts` + Tandrio 会话语义适配）

1. **只读根命令白名单（32 个，已剔除 `cd`）**：
   `awk`, `basename`, `cat`, `column`, `cut`, `df`, `dirname`, `du`, `echo`, `find`, `git`, `grep`, `head`, `less`, `ls`, `more`, `printenv`, `printf`, `ps`, `pwd`, `rg`, `ripgrep`, `sed`, `sort`, `stat`, `tail`, `tree`, `uniq`, `wc`, `which`, `where`, `whoami`（注：`less` / `more` 列入集合但会在命令级规则中被强制降级为 `Unknown`，与 Qwen 行为完全一致）。
   - 写根命令列表：`chgrp`, `chmod`, `chown`, `cp`, `install`, `ln`, `mkdir`, `mkfifo`, `mknod`, `mv`, `rename`, `rm`, `rmdir`, `shred`, `touch`, `truncate`, `unlink`（未带 `--help`/`--version` 判 `Write`，带则判 `Unknown`）。
   - 会话状态修改命令（`cd`, `pushd`, `popd`, `export`, `unset`, `readonly`, `declare`, `typeset`, `local`, `source`, `.`）：不在只读白名单中，其中 `cd` 等被明确归类为非只读（`Unknown`），迫使修改 `cwd` / 环境变量的命令独占串行以保护共享 `ShellState`。

2. **语句节点分派（`evaluate_statement_safety`）**：
   - `"command"` -> `evaluate_command_safety(node)`；
   - `"comment"` -> `ReadOnly`（允许脚本中出现 `# 说明\ngit status`；若整段输入仅含注释则已在根节点门禁判为 `Unknown`）；
   - `"pipeline" | "list" | "subshell" | "compound_statement" | "negated_command"` -> 合并所有 `named_children`（floor 为 `ReadOnly`）；
   - `"redirected_statement"` -> 合并非 `*_redirect` 子语句的安全性与 `evaluate_redirection_safety(node)`；
   - `"variable_assignment" | "variable_assignments"` -> **Tandrio 适配**：与 Qwen 允许纯 `FOO=bar` 不同，Tandrio 的前台 `bash` 会在会话级 `ShellState.exports` 中持久化环境变量，因此统一按 `merge_safety(&[Unknown, evaluate_substitutions(node)])` 处理（既防止环境污染并发竞态，又保留对 `FOO=$(rm a)` 判 `Write`）；
   - `"function_definition"` -> `Unknown`；
   - 其他任意节点（如 `if_statement`、`while_statement`、`for_statement`、`case_statement`、`declaration_command` 等）-> floor 为 `Unknown`，并递归合并所有 `named_children`（使 `if true; then rm target; fi` 仍判为 `Write`，`if true; then git status; fi` 判为 `Unknown`）。

3. **重定向规则（`evaluate_redirection_safety`）**：
   - 遍历所有 `type.ends_with("_redirect")` 的子节点，先对重定向节点自身合并 `evaluate_substitutions(redirect)`（拦截 `cat < $(curl evil)` 与 `< <(rm target)`）；
   - 对 `file_redirect`：查找第一个非 `file_descriptor` 的操作符子节点：
     - `>`, `>>`, `&>`, `&>>`, `>|` -> `Write`；
     - `>&`：读取 `destination` 字段并剥离外层引号：若匹配纯数字或 `-`（如 `2>&1`、`>&-`）则安全跳过；若含 `$`, `` ` ``, `*`, `?`, `(`, `)`, `[`, `]`, `{`, `}` 判 `Unknown`，否则判 `Write`（如 `echo >& out`）；
     - `<>` 等未明确允许的非只读写操作符 -> `Unknown`（注：`herestring_redirect` `<<<`、`heredoc_redirect` `<<`/`<<-`、输入 `file_redirect` `<` 均不触发写，同时 `heredoc_redirect` 本身会在遍历 `named_children` 时检查内嵌 `$()`，例如 `cat <<EOF\n$(rm target)\nEOF` 会被 `evaluate_substitutions` 捕获为 `Write`）。

4. **命令节点求值、AST 还原解引与展开防护（`evaluate_command_safety`）**：
   - 获取 `name` 字段文本 `raw_root` 与小写化 `root`：若 `name` 不存在（如纯重定向 `> out`）基线 `ReadOnly` 再合并重定向与替换检查；否则要求 `command_name` 必须是不含引号、反斜杠或展开字符的裸小写 `word`（`!raw_root.contains(['\'', '"', '\\', '$', '`']) && raw_root == root`），从而拦下 `'ls'`、`\ls`、`"rm"`、`LS -la` 等非裸命令名并判为 `Unknown`。
   - **AST 感知的参数解引（`unquote_argument`）**：禁止使用简单剥外层引号的 `stripOuterQuotes`（会漏过 `find . -''delete`、`find . -\delete`、`git diff --''output=pwned`、`sort --\output=pwned`）。按 AST 节点类型还原 `/bin/sh` 真实字面量参数：`raw_string` 去单引号；`string` 还原 `\$`、`` \` ``、`\"`、`\\` 并折叠 `\\\n`；`word` / `number` 还原 POSIX 反斜杠转义（移除 `\\\n`，`\c -> c`）；`concatenation` 逐子段还原后拼接。
   - **前导环境变量赋值**：若 `command` 包含 `variable_assignment` 子节点（如 `FOO=bar ls`、`GIT_EXTERNAL_DIFF=... git diff`），将基线与 `Unknown` 合并。
   - **替换与 `${...}` / `$'...'` 展开**：对非 `*_redirect` 子节点运行 `evaluate_substitutions`：
     - 若存在最外层 `command_substitution` 或 `process_substitution`，以 `Unknown` 为底并递归合并其 `named_children` 的 `evaluateStatementSafety`；
     - 若无替换节点，检查所有 `expansion` 子孙节点是否包含连续的 `@` 子节点与 `P` 子节点（拦截 `${two@P}` prompt 展开注入），命中则判 `Unknown`。
   - **敏感命令的参数展开/通配符降级**：若 `result == ReadOnly` 且 `root` 属于 `{awk, find, git, printf, rg, ripgrep, sed, sort, tree, uniq}`，只要任一参数 AST 节点内部含 `simple_expansion`、`expansion`、`arithmetic_expansion`、`ansi_c_string`（`$'...'`）、`translated_string`（`$"..."`）、`brace_expression` 或 `extglob_pattern`，或 `word`/`concatenation` 中的未转义字符含 glob（`[`/`*`/`?`）或 brace 展开（`{a,b}` / `{1..2}`；已转义 `\{` 如 `git status \{\{\{` 仍保持 `ReadOnly`），立即降级为 `Unknown`。
   - **内置子命令与标志专用规则**（完全对齐 `shellAstParser.ts:754-1052` 并补全 Git 前缀与远端防线）：
     - `git`：禁止前置选项（如 `-C`、`-p`、`--paginate`、`--config-env`、`--`）；屏蔽外部 helper 选项及其 Git `parse-options` 无歧义前缀缩写（`--ext-diff`/`--filters`/`--show-signature`/`--textconv`/`--open-files-in-pager`、`grep` 含 `-O` 短参数簇、`log`/`show` 的 `%G[?GKFPST]`）；`git diff/log/show` 检查 `--output`、`git blame` 禁 `--output`；`git remote` 区分只读 `show -n`/`get-url`/无子动作 与连网 `show`/写动作/`prune`；`git branch` 区分列表标志、创建/删除/修改标志、`--format`/`--sort` 消费；写子命令支持 `--help`/`--dry-run`/`-n` 降级为 `Unknown`。
     - `find`：支持 `--` 与 `--help`/`--version` 降级 `Unknown`；安全消费带值谓词；拦截 `-delete`、`-fls`/`-fprint`/`-fprintf` 判 `Write`；检查 `-exec`/`-execdir`/`-ok`/`-okdir` 被调命令（命中写根命令或 `kill`/`killall`/`pkill` 合并其风险，其余合并 `Unknown`）。
     - `sed` & `awk`：调用 `safety_rules.rs` 线性扫描器（详见 5.1.3）。
     - `sort` / `tree`：检查 `-o` / `--output`（含 `--o*`、`-?o*` 组合短参、`sort --co*` 缩写）。
     - `uniq`：消费 `-f`/`--skip-fields`/`-s`/`--skip-chars`/`-w`/`--check-chars` 后统计位置参数个数，`>= 2` 判 `Write`。
     - `printf`：拦截含 `v` 的短选项（如 `-v`、`-xv`）判 `Unknown`。
     - `rg` / `ripgrep`：拦截 `--pre`/`--hostname-bin`/`--search-zip`/`-z`（含组合短参如 `-iz`）判 `Unknown`。
     - `less` / `more`：判 `Unknown`（交互分页器内可触发 `!shell`）。
     - `tee`：有文件名参数（或 `--` 后参数）判 `Write`，否则 `Unknown`；`dd`：含 `of=` 参数判 `Write`，否则 `Unknown`。
     - `kill` / `killall` / `pkill`：探活信号 `0`/`SIG0`、列表/帮助选项或带展开的参数判 `Unknown`，其余判 `Write`。

#### 5.1.3 `safety_rules.rs` 与 `git_config.rs` 实现细节

- **`safety_rules.rs`**：
  - `classify_sed_command_safety(args)` 与 `classify_sed_script_safety(script)`：逐字符线性扫描地址（数字、`$`、`/regex/`）与命令字（`s` 命令支持任意非空白非反斜杠分隔符），禁止 `e`/`E`/`r`/`R`、识别 `w`/`W` 及 `s///w` 为 `Write`，白名单放行 `[dDgGhHlnNpPqQxz=]` 与 `s///[0-9gIpM]*`，检查选项 `-i`/`-I`/`--in-place` 为 `Write`、`-f`/`--file` 为 `Unknown`，保留剩余参数兼容性扫描。所有正则表达式均为无回溯基础模式，避免 O(n²) 开销。
  - `classify_awk_command_safety(args)` 与 `classify_awk_script_safety(script)`：使用线性状态机拆分语句（正确跳过 `"..."` 字符串、`/regex/` 正则字面量、`#` 注释），对每条语句按线性扫描检测静态重定向写入 `print`/`printf ... > "file"`（**不使用 JS 版 `AWK_STATIC_WRITE` 中的 `(?!\s*\()` negative lookahead**，改为解析 `print`/`printf` 后先校验非 `(` 紧随再扫描顶层字符串/非 `>`/`|` 字符直到 `>`/`>>` + `"..."` 结束），同时拦截 `@` 扩展、`system(...)` / `close(...)` / `getline` 及未知 `>`/`|`（如表达式 `1 > "0"` 或管道）。
  - `has_shell_brace_expansion(text)` 与 `has_shell_pattern_expansion(text)`：与 Qwen 完全一致的花括号深度/逗号/`..` 扫描及 `[*?` 字符类检查。
- **`git_config.rs`**：
  - `local_git_config_makes_command_unsafe(root_node, git_probe)`:
    - 遍历 AST 中所有 `command` 节点：记录是否出现 `cd` / `pushd`（虽主分类已将 `cd`/`pushd` 降级为 `Unknown`，此检查作为纵深防御保留）；收集是否出现 `git diff` 以及会触发索引 `core.fsmonitor` 的只读子命令（`diff` / `status` / `grep` / `describe`）。
    - 若既无 `git diff` 也无上述索引探测子命令，直接返回 `false`（不启动任何 `git` 子进程）。
    - 若出现 `cd`/`pushd` 或 `GitConfigProbe::UnavailableFailClosed`，直接 fail-closed 返回 `true`。
    - 若为 `GitConfigProbe::Skip`，返回 `false`。
    - 若为 `GitConfigProbe::LocalDir { cwd, env }`：
      - 若 `env` 为 `None`（即 `ShellState.exports` 非空但无法严格解析），直接 fail-closed 返回 `true`；
      - 验证 `cwd.is_dir()` 后，使用独立子线程超时等待或带管道容量限制（最多读取 `64KiB`，超时 `1000ms` 则 `kill()` + `wait()` 回收子进程）的方式执行 `git -C <cwd> config --includes --show-scope --null --get-regexp ^diff\.external$|^core\.fsmonitor$`；若 `env` 为 `Some(pairs)` 且非空，直接调用 `.envs(pairs)` 叠加在继承的宿主进程环境之上（**禁止调用 `.env_clear()`**），并显式 `.env_remove("GIT_CONFIG")` 防止 `$GIT_CONFIG` 绕过本地 `.git/config` 探测。退出码为 `1`（无匹配项）返回无风险；退出码非 `0`、超时、超缓冲或解析 `\0` 分隔记录失败一律 fail-closed 视为有风险；仅当有效作用域为 `local` 或 `worktree` 且 `diff.external` 非空或 `core.fsmonitor` 非布尔开关值（`true`/`false`/`yes`/`no`/`on`/`off`/`0`/`1`）时返回 `true`。

---

### 5.2 `crates/tools/src/file_op_lock.rs`：引入 `WaitKind::SharedRead`

在 `WaitKind` 新增全局共享读变体：

```rust
enum WaitKind {
    SharedRead,
    SharedPath(String),
    WritePath(String),
    Exclusive,
}
```

#### 5.2.1 4x4 冲突矩阵

| 请求 / 持有 | `SharedRead` | `SharedPath(b)` | `WritePath(b)` | `Exclusive` |
|---|---|---|---|---|
| **`SharedRead`** | **兼容** | **兼容** | **冲突** | **冲突** |
| **`SharedPath(a)`** | **兼容** | **兼容** | `file_paths_overlap(a, b)` | **冲突** |
| **`WritePath(a)`** | **冲突** | `file_paths_overlap(a, b)` | `file_paths_overlap(a, b)` | **冲突** |
| **`Exclusive`** | **冲突** | **冲突** | **冲突** | **冲突** |

#### 5.2.2 状态与接口扩展

- `LockInner` 新增 `active_global_readers: HashSet<u64>`（记录所有持有 `SharedRead` 的请求 ID）。
- `activate` / `deactivate` / `release_id` / `FileOpLockReleaser::release_if_active` 同步维护 `active_global_readers`。
- `conflicts_with_active`:
  - `WaitKind::SharedRead` -> `self.exclusive_owner.is_some() || !self.active_writers.is_empty()`（允许与 `SharedRead`、`SharedPath` 并发）；
  - `WaitKind::WritePath(_)` -> 在原有基础上额外检查 `!self.active_global_readers.is_empty()`；
  - `WaitKind::Exclusive` -> 在原有基础上额外检查 `!self.active_global_readers.is_empty()`。
- `held_by_current_task` 保持只检查 `exclusive_owner` 与 `active_writers`（`SharedRead` 本身可重入兼容其他 `SharedRead`/`SharedPath`，不会死锁）。
- `FileOpLock` 新增：
  - `pub fn reserve_shared_read(&self) -> PendingFileOpLock`
  - `pub async fn wait_for_shared_read(&self) -> FileOpLockGuard`
- `process_queue` 公平唤醒逻辑天然适用：若队首有等待的 `WritePath("a.rs")`（被活跃的 `SharedRead` 或 `SharedPath("a.rs")` 阻塞），后续到来的 `SharedRead` 因 `wait_queue` 中存在冲突等待者而入队排在 `WritePath("a.rs")` 之后，防止写者饥饿与读写乱序；同时，与 `WritePath("a.rs")` 不冲突的 `SharedPath("b.rs")` 仍可继续并发推进。

---

### 5.3 `crates/tools`：并发前台 `BashRegistry` 与只读无状态回写

#### 5.3.1 `BashRegistry` 多活前台支持（[bridge.rs](file:///Users/wjs/work/ossp/tandrio/crates/tools/src/bridge.rs#L39-L620)）

将 `BashRegistry` 内部单槽位状态升级为按 `call_id` 索引的多活集合：
- **状态表**：`state: Arc<Mutex<Vec<ForegroundBashEntry>>>`（保留插入序），每个条目记录 `call_id: String` 与状态（`Spawned { pgid, transfer_tx }` / `Transferring` / `Transferred` / `Finishing`）；
  - 为保持向后兼容，`ActiveBashCallState` 枚举类型保留公开导出，其现有公开用途（`pub use bridge::ActiveBashCallState`）不受破坏；内部改为多条目管理。
- **取消令牌表**：`slots: Arc<Mutex<Vec<ForegroundSlot>>>`（按 `generation: u64` 索引，`arm()` 追加、`disarm(generation)` 移除对应 `generation`，不再覆盖并发兄弟前台 `bash` 的 `CancellationToken`）。
- **核心行为**：
  1. `register_foreground(call_id, pgid)`：向条目表插入（或替换同 `call_id` 的旧条目）`Spawned`，触发 `emit_spawned(&call_id)` 并返回 `ForegroundBashGuard`；
  2. `mark_finishing` / `rollback_transfer` / `mark_transferred` / `finish_transferred` / `clear_foreground`：均严格按 `call_id` 精准定位并更新/移除对应条目，不再受并发只读 `bash` 干扰；其中 `clear_foreground(call_id)` 仅对匹配 `call_id`（处于 `Spawned` / `Finishing` / `Transferring`）的条目移除并触发 `emit_cleared(call_id)`，`finish_transferred(call_id)` 移除 `Transferred` 条目；
  3. `kill()`：在持有 `state` 锁期间遍历所有处于 `Spawned` 的条目并向每个 `-pgid` 发送 `libc::SIGTERM`，随后取消 `slots` 中所有活跃 `CancellationToken`；
  4. `kill_active_call(target_call_id)`：精准查找 `call_id == target_call_id` 且处于 `Spawned` 的条目并发送 `SIGTERM`；
  5. `active_calls()`：返回所有处于 `Spawned` 状态的 `call_id` 列表；
  6. `transfer()` / `transfer_all()`：
     - `transfer()` 保留原有单条转移契约（`Spawned == 1` 才允许，大于 `1` 返回 `Other("multiple foreground bash commands are running")`）；
     - `transfer_all()`（供 TUI `Ctrl+B` 使用）按插入顺序逐条尝试将当前所有 `Spawned` 条目转入后台：后台槽位（32 上限）满或单条失败时仅将失败条目通过 `rollback_transfer` 留回前台并累计 `remaining_foreground`，**绝不整批回滚**已转入后台的任务；等待前一条期间若兄弟条目已自然结束/转移则跳过，不计入 `remaining_foreground`；TUI 作用域绑定到当前正在查看的会话（根会话或活跃子代理视图），并在转后台成功返回时释放 `SharedRead` 锁。
  7. 保留遗留兼容方法 `register(pgid)` / `clear(pgid)` 的原有语义（以兼容旧测试）。

#### 5.3.2 `ToolContext.read_only_bash` 与 `BashTool` 跳过状态捕获（[tool.rs](file:///Users/wjs/work/ossp/tandrio/crates/tools/src/tool.rs#L94-L185)、[bash.rs](file:///Users/wjs/work/ossp/tandrio/crates/tools/src/implementations/bash.rs#L1489-L2160)）

- `ToolContext` 新增字段 `pub read_only_bash: bool`（`ToolContext::new(...)` 初始化为 `false`）及链式构建方法 `pub fn with_read_only_bash(mut self, read_only: bool) -> Self`。
- `BashTool::run` 在 `ctx.read_only_bash && !immediate_bg` 时：
  - 仍调用 `snapshot_state(&self.state, ctx)` 获取并恢复当前 `ShellState` 快照（保证只读命令也能读到前序 `cd` / `export` 生效的工作目录和环境变量）；
  - **外部后端路径（`run_external`）**：设 `spec.capture_shell_state = false`（只读命令即使返回状态快照也不应用，或者在 `finish_foreground` 中仅当 `!ctx.read_only_bash` 时调用 `apply_snapshot`）；
  - **原生路径**：不创建 `private_state_file()`、使用 `snapshot.wrap_restore_only(&args.command)` 包装命令，退出时不调用 `apply_state_dump`。若只读命令带 `block_until_ms` 且转为后台，同样传 `state_file = None`（只读命令不含状态变更，无需 state file）。

---

### 5.4 `crates/shell/src/session/tool_calls.rs`：调度器接线

1. **`MutationLockKey` 扩展**（[tool_calls.rs](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/tool_calls.rs#L319-L346)）：
   - 新增 `MutationLockKey::SharedRead`；
   - `is_mutating(&self)`：`matches!(self, Self::WritePath(_) | Self::Exclusive)`（`SharedRead` 返回 `false`）；
   - `conflicts_with_edit(&self, edit: &Self)`：新增 `(Self::SharedRead, Self::WritePath(_)) | (Self::WritePath(_), Self::SharedRead) => true`，确保只读 `bash` 与前序/后序 `edit_file` / `write_file` 在 `Coordinator::edit_ready` 中正确等待；
   - `reserve_mutation_lock`：`MutationLockKey::SharedRead => Some(lock.reserve_shared_read())`。

2. **取消收尾语义保护（`is_mutating_slot`）**：
   - 将 `is_mutating_slot(tool_name, lock_key)` 更新为：
     ```rust
     fn is_mutating_slot(tool_name: &str, lock_key: &MutationLockKey) -> bool {
         tool_name == "todo_write" || tool_name == "bash" || lock_key.is_mutating()
     }
     ```
   - **关键原因**：`Coordinator::harvest_or_cancel`（[tool_calls.rs](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/tool_calls.rs#L2136-L2164)）对 `mutating == false` 的槽位会直接执行 `handle.abort()` + `ready(())` 立即返回并外置释放锁。而 `BashTool` 持有子进程组 `ChildOwnershipGuard` 或远程 ACP `CommandHandle`，必须通过 `cancel` 令牌走 `SIGTERM -> SIGKILL -> reap` 与 `handle.release()` 异步收尾（即 `handle.await`）；保持 `"bash"` 恒为 `mutating == true`（且因此 `spawn_prepared_call` 对其 `lock_releaser` 传 `None`），确保进程清理与锁释放绝对严密。

3. **有效的 `cwd`、`ShellState.exports` 安全检查与 `GitConfigProbe` 计算**：
   - 在 `crates/tools/src/shell_state.rs` 新增 `pub fn parse_exports(&self) -> Option<Vec<(String, String)>>` 与高危环境覆写键检测辅助函数 `pub fn has_unsafe_shell_env_override(exports: &[(String, String)]) -> bool`：
     - 对纯高危劫持键（`GIT_EXTERNAL_DIFF`、`GIT_DIR`、`GIT_WORK_TREE`、`GIT_COMMON_DIR`、`GIT_INDEX_FILE`、`GIT_EXEC_PATH`、`GIT_CONFIG`、`GIT_CONFIG_PARAMETERS`、`GIT_CONFIG_COUNT`、`LD_PRELOAD`、`DYLD_INSERT_LIBRARIES`、`IFS`），若在 `exports` 或当前进程 `std::env` 中存在非空值即返回 `true`；
     - 对用户配置覆写键（`GIT_CONFIG_GLOBAL`、`GIT_CONFIG_SYSTEM`、`GIT_CONFIG_NOSYSTEM`、`RIPGREP_CONFIG_PATH`、`BASH_ENV`、`ENV`），仅当其在 `exports` 中的值与当前 `std::env::var(k)` 不一致（`std::env::var(k).ok().as_deref() != Some(v)`）时返回 `true`；
     - 移除 `GIT_SSH` / `GIT_SSH_COMMAND` / `GIT_ASKPASS`（本地只读 git 子命令不使用，且 `git remote show` 须显式携带 `-n` 才视为只读，避免触发远端认证变量与网络访问）。
   - 在 `Coordinator::dispatch_selected` 调用 `preflight_one` 时传入 `has_unfinished_mutating_ahead: bool`：即 `(0..index).any(|k| !self.slots[k].finished && (self.slots[k].lock_key.is_mutating() || pending.contains(&k)))`（严格检查锁键可变性或尚未进入 preflight 的前序槽位，**不检查 `slot.mutating`**，从而使 `[bash("git status"), bash("git diff")]` 等连续只读 `bash` 仍可并行，而 `[bash("cd other_repo"), bash("git diff")]` 或 `[write_file(".git/config", ...), bash("git diff")]` 正确触发 `UnavailableFailClosed`）。
   - 在 `preflight_one` 内新增异步判定函数 `classify_builtin_bash_lock_key`：
     - 先读取 `ctx.bridge.shell_state().lock()`：若 `!exports.is_empty()` 且 `parse_exports()` 返回 `None`，或 `parse_exports()` 为 `Some(parsed)` 且命中 `has_unsafe_shell_env_override(&parsed)`（以及 `exports` 为空时宿主环境仍命中无条件高危键 `has_unsafe_shell_env_override(&[])`），直接返回 `MutationLockKey::Exclusive`（fail-closed）；
     - 若 `logical || !ctx.bridge.commands().is_native() || has_unfinished_mutating_ahead`：传入 `GitConfigProbe::UnavailableFailClosed` 执行纯同步 AST 判定；
     - 否则取 `shell_state.cwd`（为空时回退 `ctx.cwd`）与解析出的 `env`，通过 `tokio::task::spawn_blocking` 在阻塞线程池中运行 `GitConfigProbe::LocalDir` 探测并通过 `tokio::select!` 响应 `cancel` 取消信号，避免 `1000ms` 超时子进程阻塞 Tokio async worker。
   - 保留 `mutation_lock_key(tool, cwd, args, remote)` 与 `mutation_lock_key_with_probe` 供 `SelectedCall::edit_keys` 与单元测试调用。
   - 对内置 `"bash"`：仅当 `bash_probe` 为 `Ok(probe)`、成功提取 `args.get("command").and_then(serde_json::Value::as_str)` 为 `Some(cmd)` 且 `tools::is_shell_command_read_only_ast(cmd, probe)` 为 `true` 时，返回 `MutationLockKey::SharedRead`，否则一律返回 `MutationLockKey::Exclusive`。

4. **`execute_prepared` 注入 `read_only_bash`**：
   - 在 `execute_prepared` 构造 `tool_ctx` 后，当 `name == "bash" && matches!(prepared.origin, ToolOrigin::Builtin) && matches!(prepared.lock_key, MutationLockKey::SharedRead)` 时，调用 `.with_read_only_bash(true)`。

---

## 6. 留给实现者的细节与验证范围（Left to Builder）

### 默认决策汇总（Our Calls）

1. **解析器选型**：采用原生 `tree-sitter = "0.25"` + `tree-sitter-bash = "0.25"`，线程局部缓存 `Parser` 实例。
2. **会话状态改变类命令处理**：由于 Tandrio 前台 `bash` 会持久化 `ShellState`（`cwd` + `exports`），设计上将 `cd` 从只读命令白名单移除，并将顶层赋值（`FOO=bar`）统一归为非只读（`Unknown` -> `Exclusive`）；已判定为只读并行的 `bash` 不回写 `ShellState`（`read_only_bash = true`）。
3. **派发阶段与权限**：流式提前派发（`is_early_eligible`）保持不变，仅在 `finish_batch` 阶段并发调度只读 `bash`；不修改任何 `bash` 权限策略或自动允许列表。
4. **`bash` 取消收尾策略**：只读 `bash` 在 `Coordinator` 中仍标记为 `slot.mutating = true`，保证取消时等待 `SIGTERM -> SIGKILL` 与 ACP `release()` 完成，不直接裸 `abort()`。
5. **同批次前序可变槽位防 TOCTOU（Builder Check & 审核修订）**：当同批 `0..index` 存在尚未完成且锁键可变或仍在等待 preflight 的槽位（`!s.finished && (s.lock_key.is_mutating() || pending.contains(&k))`，不看 `s.mutating`）时，后序 `bash` 传入 `GitConfigProbe::UnavailableFailClosed`（不阻塞权限弹窗，也不误串行化 `[git status, git diff]`，仅对排在写操作之后的 `git diff`/`git status` 保守降级为 `Exclusive`）。
6. **跨回合 `ShellState.exports` 防护（Builder Check & 审核修订）**：保持 `ShellState` 仅含 `cwd` + `exports: String` 不变，新增 `ShellState::parse_exports()` 与差分敏感的 `has_unsafe_shell_env_override`；纯高危键在 `exports` 或宿主环境中非空即拦截，用户配置键（如 `RIPGREP_CONFIG_PATH`、`GIT_CONFIG_GLOBAL`）仅在会话内被修改时拦截，无法解析时整体 fail-closed 退回 `Exclusive`，放行时以 `.envs(pairs)` 叠加传给 `git -C <cwd> config` 探测子进程。
7. **`SharedRead` 并发度与多条前台 `Ctrl+B` 交互约定**：不对 `SharedRead` 增设并发上限（由模型同批调用数自然限定）；多条只读命令并发时，`Ctrl+B` 作用域绑定当前查看的会话（根会话或活跃子代理视图，且对 `can_background_bash = false` 的只读角色子代理隐藏入口并拒绝触发），通过 `transfer_all()` 逐条将全部前台命令转入后台，遇到 32 后台槽位上限时保留无法转移的条目在前台而不整批回滚，并在 toast 中明确报告成功/留存条数。

### 既有测试适配说明

- [tool_calls.rs](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/tool_calls.rs#L6185-L6187) 中的 `mutation_lock_key_maps_all_tools_accurately` 此前用 `{"command": "ls"}` 断言 `bash` 返回 `MutationLockKey::Exclusive`：实现后需更新为同时覆盖只读命令（`"ls"` -> `MutationLockKey::SharedRead`，仍断言 `is_mutating_slot("bash", &key) == true`）与写/未知命令（`"rm -rf tmp"` / `"python -c pass"` -> `MutationLockKey::Exclusive`）。
- [tool_calls.rs](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/tool_calls.rs#L5607) 中的 `edit_wait_uses_lock_path_overlap` 传入 `("bash", r#"{"command":"pwd"}"#, true)`：因为 `SharedRead.conflicts_with_edit(&WritePath)` 同样返回 `true`，该既有断言保持精确成立。

### 四层验证测试矩阵

1. **`crates/tools` — AST 规则与性能测试（新增 `crates/tools/tests/shell_ast.rs` 或单元模块）**：
   - 完整迁移 Qwen `shellAstParser.test.ts` 的只读、`write`、`unknown` 用例集（含 `#8582` 双引号 `\\\n` 绕过与 `${two@P}`、PR #4386 变量赋值与重定向内部命令替换、`awk`/`sed`/`find`/`git` 各子场景、10,000 次重复对抗输入无超时）；
   - 验证 Tandrio 特有差异与防御增强：`cd /tmp`、`FOO=bar`、`export X=1`、`pushd` 与纯注释 `# only comment` 均判为 `Unknown`（非只读）；`# check\ngit status` 为 `ReadOnly`；`find . -''delete`、`find . -\delete`、`find . $'-delete'`、`git diff --''output=pwned`、`git diff --\ext-diff`、`sort --\output=pwned input`、`rg --\pre=sh pat`、`'ls'`、`\ls` 均严格拦截（`Write` 或 `Unknown`）；
   - 验证 `.git/config` 本地仓库探测（`diff.external` 降级 `git diff` 而不影响 `git status`；`core.fsmonitor` 降级 `git status`/`git diff`/`git grep` 而不影响 `git log`；`include.path` 生效；`GIT_CONFIG_GLOBAL` 叠加 `env` 时仍保留 `PATH` 生效且显式移除 `GIT_CONFIG`；`GitConfigProbe::UnavailableFailClosed` 对 `git diff`/`git status` 降级而对 `ls` 放行）。
2. **`crates/tools` — `FileOpLock::SharedRead` 与 `BashRegistry` 单元测试**：
   - `SharedRead` 与 `SharedRead` / `SharedPath` 并发就绪（`is_ready() == true`）；
   - `SharedRead` 与 `WritePath` / `Exclusive` 严格互斥；
   - 排队中的 `WritePath` 阻塞后续 `SharedRead`，防止写饥饿与读写乱序；
   - `BashRegistry` 两个并发 `register_foreground` 各自触发 `ForegroundBashSpawned` / `ForegroundBashCleared`、不互相覆盖；并发 2 个时 `transfer()` 拒绝而 `transfer_all()` 逐条全部转入后台（32 上限满时转不走的留前台不整批回滚）；退出 1 个后剩余 1 个可正常 `transfer()`；`kill()` 信号终止所有活跃并发前台进程组。
3. **`crates/tools` — `BashTool` `read_only_bash` 状态隔离测试**：
   - `read_only_bash = true` 时继承读取前序 `ShellState.cwd` / `exports`，但不创建/修改 `ShellState` 且运行可观察命令不污染会话状态。
4. **`crates/shell` — `tool_calls.rs` 端到端批次并发与读写栅栏集成测试**：
   - 真实 Git 仓库下同批 `[bash("git status"), bash("git diff"), read_file("a.txt")]` 真正并发启动（验证 `slot.mutating == true` 不会自阻并行）；
   - 只读 `bash` 与 `read_file` / `grep` / `list_dir` 并发执行；
   - `[write_file("a.txt"), bash("cat a.txt")]` 与 `[bash("cat a.txt"), write_file("a.txt")]` 严格按槽位顺序串行且能读到预期版本；
   - 同批次前序依赖防护：`[bash("cd other-repo"), bash("git diff")]` 与 `[write_file(".git/config", ...), bash("git diff")]` 中，`git diff` 因前序未完成写/独占槽位而走 `UnavailableFailClosed` 串行执行；
   - 跨回合高危环境防护：前序执行 `export GIT_EXTERNAL_DIFF=...` 或 `export LD_PRELOAD=...` 后，下一轮只读形态的 `git diff` / `ls` 降级为 `Exclusive`；
   - `[bash("python3 -c '...'"), read_file("a.txt")]`（`Unknown` 兜底 `Exclusive`）与 `[bash("rm -f tmp"), read_file("a.txt")]` 严格串行；
   - 并发只读 `bash` 在取消时能完整等待并终止所有活跃进程，无泄漏。
5. **全量验证命令**：`CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools -p shell --offline`。
