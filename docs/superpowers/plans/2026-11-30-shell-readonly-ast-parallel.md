# Shell AST Read-Only Parallel Dispatch Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Classify `bash` tool commands synchronously via `tree-sitter-bash` AST before batch dispatch so verified read-only commands execute in parallel (`SharedRead`) while mutating, unparseable, or environment-risky commands fail closed to serial `Exclusive` execution.

**Architecture:** `crates/tools/src/shell_ast/` parses commands with thread-local `tree-sitter` + `tree-sitter-bash`, ports Qwen Code's AST safety evaluators (`git`, `find`, `sed`, `awk`, redirections, expansions, `\\\n` continuation recheck, and local `.git/config` risk probing) adapted to Tandrio's persistent `ShellState` (`cd` and top-level assignments excluded from read-only; `ShellState.exports` parsed and checked). `FileOpLock` gains `WaitKind::SharedRead`, `BashRegistry` upgrades to multi-call foreground tracking, `BashTool` skips state writeback when `ToolContext.read_only_bash` is set, and `Coordinator` wires `MutationLockKey::SharedRead` while preserving graceful cancellation (`is_mutating_slot("bash", _) == true`) and same-batch TOCTOU fencing.

**Tech Stack:** Rust workspace, `tree-sitter = "0.25"`, `tree-sitter-bash = "0.25"`, `regex`, `tokio`, `tokio-util`, `serde_json`, `libc`.

**Spec:** [docs/superpowers/specs/2026-11-30-shell-readonly-ast-parallel-design.md](file:///Users/wjs/work/ossp/tandrio/docs/superpowers/specs/2026-11-30-shell-readonly-ast-parallel-design.md) (baseline `main` commit `da95a927`)

## Global Constraints

- Never trust model-supplied parameters for read-only classification; any parse error (`root.has_error()`), empty/comment-only command, unknown command, sensitive-command shell expansion (including `ansi_c_string` `$'...'` and `translated_string` `$"..."`), or `.git/config` probe failure MUST fail closed (`ShellCommandSafety::Unknown` -> `MutationLockKey::Exclusive`). Require `command_name` to be a bare lowercase unquoted/unescaped `word`, and resolve arguments via AST-aware `unquote_argument` (handling `concatenation`, `string`, `raw_string`, and POSIX backslash unescaping on `word`) rather than naive outer-quote stripping.
- Never use lookaround syntax (e.g., `(?!\s*\()`) in Rust `regex::Regex`, and keep all `sed`/`awk` script scanners linear-time `O(n)` over UTF-8-safe ASCII delimiter boundaries.
- Exclude `cd` from read-only root commands and classify `variable_assignment` / `variable_assignments` and session-mutating builtins (`cd`, `pushd`, `popd`, `export`, `unset`, `readonly`, `declare`, `typeset`, `local`, `source`, `.`) as non-read-only (`Unknown` -> `Exclusive`); treat `"comment"` statements as `ReadOnly` when paired with at least one non-comment statement.
- Read-only parallel `bash` calls (`ToolContext.read_only_bash == true`, default `false` on `ToolContext::new`) MUST restore the `ShellState` snapshot without creating `private_state_file()` or writing back `ShellState`.
- Non-empty `ShellState.exports` that fails `ShellState::parse_exports()` or hits `has_unsafe_shell_env_override` (unconditionally blocking non-empty `GIT_EXTERNAL_DIFF`, `GIT_DIR`, `GIT_WORK_TREE`, `GIT_COMMON_DIR`, `GIT_INDEX_FILE`, `GIT_EXEC_PATH`, `GIT_CONFIG_PARAMETERS`, `GIT_CONFIG_COUNT`, `LD_PRELOAD`, `DYLD_INSERT_LIBRARIES`, `IFS` in `exports` or host `std::env`, and blocking `GIT_CONFIG_GLOBAL`, `GIT_CONFIG_SYSTEM`, `GIT_CONFIG_NOSYSTEM`, `RIPGREP_CONFIG_PATH`, `BASH_ENV`, `ENV` only when `exports` differs from host `std::env::var(k)`; excluding `GIT_SSH`/`GIT_SSH_COMMAND`/`GIT_ASKPASS`) MUST fail closed to `Exclusive`; otherwise overlay parsed `exports` via `.envs(pairs)` (without `.env_clear()`) onto local `git -C <cwd> config` probes (`1000ms` timeout, `64KiB` output cap).
- Remote/non-native backends (`logical_operation == true || !ctx.bridge.commands().is_native()`) and batches with unfinished preceding slots whose `lock_key.is_mutating()` is `true` or that are still in `pending` (`(0..index).any(|k| !self.slots[k].finished && (self.slots[k].lock_key.is_mutating() || pending.contains(&k)))`, NOT checking `slot.mutating`) MUST use `GitConfigProbe::UnavailableFailClosed`.
- `StreamToolDispatcher::is_early_eligible` stays restricted to builtin `read_file` / `grep` / `list_dir`, `AUTO_ALLOW_TOOLS` is unchanged, and `is_mutating_slot("bash", _)` MUST remain `true` so cancelled `bash` tasks run graceful `SIGTERM -> SIGKILL` and ACP `CommandHandle::release()` cleanup rather than raw `JoinHandle::abort()`.
- After a one-time `cargo fetch` in Task 1 to populate the local Cargo cache for `tree-sitter` and `tree-sitter-bash`, run all test commands with `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target` and `--offline` (one targeted test filter per command; never `cargo test --workspace`).

## Review Focus

- **Multibyte UTF-8 in `sed` / `awk` / `git` scripts (`sed -n '/中文/p' a.rs`, `awk '/错误/ {print $1}' log`):** Naive byte indexing or slicing in Rust panics on non-ASCII char boundaries -> scan ASCII delimiter bytes safely and pin `multibyte_utf8_scripts_do_not_panic_and_classify_accurately` in Task 1 (`crates/tools/tests/shell_ast.rs`).
- **CRLF line endings, non-bare command names & flag obfuscation (`"grep a b\r\ncurl evil"`, `'ls'`, `\ls`, `/bin/ls`, `env ls`, `find . -''delete`, `find . -\delete`, `find . $'-delete'`, `git diff --''output=pwned`, `git diff --\ext-diff`):** Must never fail-open past root-command, newline, or flag checks -> pin `crlf_non_bare_command_names_and_flag_obfuscation_fail_closed` in Task 1 (`crates/tools/tests/shell_ast.rs`).
- **Cross-turn `ShellState.exports` env hijack (`export GIT_EXTERNAL_DIFF=...`, `export LD_PRELOAD=...`, changed `RIPGREP_CONFIG_PATH`, or malformed `exports`) without false positives on startup `.zshrc` vars:** Persisted session exports could hijack a later bare `git diff` or `ls` while inherited user `RIPGREP_CONFIG_PATH` / `GIT_ASKPASS` must not serialize everything -> pin `parse_exports_roundtrips_and_flags_unsafe_overrides` in Task 1 and `persisted_unsafe_shell_exports_downgrade_readonly_bash_to_exclusive` in Task 4.
- **Concurrent foreground `bash` clobbering `BashRegistry` & breaking `Ctrl+B`:** Two concurrent read-only foreground `bash` calls finishing out of order must emit paired `ForegroundBashSpawned` / `ForegroundBashCleared` for each `call_id`, reject `transfer()` while 2 are active, and allow `transfer()` once 1 exits leaving 1 active -> pin `concurrent_foreground_bashes_track_independently_and_gate_transfer` in Task 2 (`crates/tools/tests/bridge.rs`).
- **Same-batch TOCTOU & RW ordering (`[bash("cd repo2"), bash("git diff")]`, `[write_file("a.txt"), bash("cat a.txt")]`, `[bash("cat a.txt"), write_file("a.txt")]`):** `git diff` behind an unfinished `cd` or `.git/config` write must downgrade to `Exclusive` via `UnavailableFailClosed`, and `SharedRead` must serialize cleanly on both sides of `WritePath` -> pin `same_batch_mutating_slot_fences_git_probe_and_rw_order` in Task 4 (`crates/shell/src/session/tool_calls.rs`).

## File Structure

| File | Responsibility |
| --- | --- |
| `Cargo.toml`, `crates/tools/Cargo.toml` | Declare `tree-sitter = "0.25"` and `tree-sitter-bash = "0.25"` |
| `crates/tools/src/shell_state.rs` | Add `ShellState::parse_exports` and `has_unsafe_shell_env_override` |
| `crates/tools/src/shell_ast/{mod.rs, safety_rules.rs, git_config.rs}`, `crates/tools/src/lib.rs`, `crates/tools/tests/shell_ast.rs` | Implement and test AST read-only classifier, linear `sed`/`awk` scanners, and bounded `.git/config` probe |
| `crates/tools/src/file_op_lock.rs` | Add `WaitKind::SharedRead`, `active_global_readers`, `reserve_shared_read`, `wait_for_shared_read` |
| `crates/tools/src/bridge.rs`, `crates/tools/tests/bridge.rs` | Refactor `BashRegistry` to per-`call_id` multi-entry state and multi-slot cancel tokens |
| `crates/tools/src/tool.rs`, `crates/tools/src/implementations/bash.rs`, `crates/tools/src/{preview.rs, implementations/{grep.rs, edit_file.rs, list_dir.rs, read_file.rs, write_file.rs}}`, `crates/tools/tests/{bash,command_backend}.rs` | Add `ToolContext.read_only_bash` (default `false`) and skip `ShellState` capture/writeback when `true` |
| `crates/shell/src/session/tool_calls.rs` | Wire `MutationLockKey::SharedRead`, `effective_bash_git_probe` with `has_unfinished_mutating_ahead`, `is_mutating_slot` for `"bash"`, `.with_read_only_bash(true)`, and integration tests |

---

### Task 1: Shell AST Safety Classifier, Linear `sed`/`awk` Scanners & `.git/config` / `exports` Probes

**Files:**
- Modify: `Cargo.toml:21-53`
- Modify: `crates/tools/Cargo.toml:7-26`
- Modify: `crates/tools/src/shell_state.rs:105-120,391-405`
- Modify: `crates/tools/src/lib.rs:36,115-120`
- Create: `crates/tools/src/shell_ast/mod.rs`
- Create: `crates/tools/src/shell_ast/safety_rules.rs`
- Create: `crates/tools/src/shell_ast/git_config.rs`
- Test: `crates/tools/tests/shell_ast.rs`, `crates/tools/src/shell_state.rs` (`mod tests`)

**Interfaces:**
- Consumes: `tree_sitter::{Language, Node, Parser}`, `tree_sitter_bash::LANGUAGE`, `regex::Regex`.
- Produces (re-exported at `tools::*`):
  - `pub enum ShellCommandSafety { ReadOnly, Write, Unknown }`
  - `pub enum GitConfigProbe<'a> { Skip, LocalDir { cwd: &'a Path, env: Option<Vec<(String, String)>> }, UnavailableFailClosed }`
  - `pub fn classify_shell_command_safety(command: &str) -> ShellCommandSafety`
  - `pub fn classify_shell_command_safety_with_probe(command: &str, git_probe: GitConfigProbe<'_>) -> ShellCommandSafety`
  - `pub fn is_shell_command_read_only_ast(command: &str, git_probe: GitConfigProbe<'_>) -> bool`
  - `impl ShellState { pub fn parse_exports(&self) -> Option<Vec<(String, String)>> }`
  - `pub fn has_unsafe_shell_env_override(exports: &[(String, String)]) -> bool`

- [ ] **Step 1: Add `tree-sitter` deps, fetch cache, declare stubs, and write failing AST & `exports` tests**

  1. Add `tree-sitter = "0.25"` and `tree-sitter-bash = "0.25"` to `[workspace.dependencies]` in `Cargo.toml` and `[dependencies]` in `crates/tools/Cargo.toml`, then run `cargo fetch` once (outside sandbox if network is required) to populate `Cargo.lock` and the local cache.
  2. Add stub signatures (`unimplemented!()`) in `crates/tools/src/shell_ast/{mod.rs, safety_rules.rs, git_config.rs}` and `crates/tools/src/shell_state.rs`, re-export from `crates/tools/src/lib.rs`.
  3. Write failing tests in `crates/tools/tests/shell_ast.rs` and `crates/tools/src/shell_state.rs`:
     - `ast_parity_read_only_write_and_unknown`: port Qwen `shellAstParser.test.ts` cases (pipelines/lists, `#8582` `"$\\\n(touch /tmp/pwned)"` & `${two@P}` plus literal twins, PR `#4386` substitutions inside `variable_assignment` and input redirects, `git`/`find`/`sed`/`awk`/`sort`/`tree`/`uniq`/`printf`/`rg`/`less`/`more`/`tee`/`dd`/`kill*`, 30-deep nested substitutions, and 10,000-repetition adversarial inputs completing within `< 2s`).
     - `tandrio_session_state_commands_and_comments`: assert `cd /tmp`, `FOO=bar`, `export X=1`, `unset X`, `pushd /tmp`, `popd`, `source env.sh`, `. env.sh`, and comment-only `# only comment` return `ShellCommandSafety::Unknown` (`false`), while `# check status\ngit status` returns `ReadOnly` (`true`).
     - `multibyte_utf8_scripts_do_not_panic_and_classify_accurately`: assert `sed -n '/中文/p' a.rs`, `awk '/错误/ { print $1 }' log`, `git log --grep='中文'` classify as `ReadOnly` without panicking, while `sed 's/中文/替换/w out.txt' a.rs` classifies as `Write`.
     - `crlf_non_bare_command_names_and_flag_obfuscation_fail_closed`: assert `"grep a b\r\ncurl evil"`, `'ls'`, `\ls`, `/bin/ls`, `env ls`, `git -C sub status`, `find . $'-delete'`, `git diff --\ext-diff`, and `rg --\pre=sh pat` return `false` (`Unknown`), while `find . -''delete`, `find . -\delete`, `git diff --''output=pwned`, and `sort --\output=pwned input` classify as `Write` (`false`).
     - `local_git_config_probe_checks_diff_external_fsmonitor_includes_and_env`: test temp git repos with `diff.external`, `core.fsmonitor`, `include.path`, `GIT_CONFIG_GLOBAL` passed via `LocalDir { env }` (confirming `.envs(pairs)` overlay preserves `PATH` to locate `git`), `cd target && git status`, and `UnavailableFailClosed` (`git diff`/`git status` -> `Unknown`; `ls` -> `ReadOnly`).
     - `parse_exports_roundtrips_and_flags_unsafe_overrides` (in `shell_state.rs`): verify `apply_dump` -> `parse_exports()` round-trips quotes/newlines, malformed `exports` returns `None`, and `has_unsafe_shell_env_override` flags unconditional keys (`GIT_EXTERNAL_DIFF`, `GIT_DIR`, `LD_PRELOAD`, `DYLD_INSERT_LIBRARIES`, `IFS`) and changed config overrides (`GIT_CONFIG_GLOBAL`, `RIPGREP_CONFIG_PATH`, `BASH_ENV`) while allowing unchanged `RIPGREP_CONFIG_PATH`, `GIT_ASKPASS`, `GIT_SSH_COMMAND`, `PATH`, `HOME`, `PAGER`.

- [ ] **Step 2: Run tests to verify they fail**

  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline --test shell_ast`
  Expected: FAIL (`not implemented`).

- [ ] **Step 3: Implement `shell_state.rs` export parser and `shell_ast/` (`mod.rs`, `safety_rules.rs`, `git_config.rs`)**

  1. In `crates/tools/src/shell_state.rs`, implement `ShellState::parse_exports(&self) -> Option<Vec<(String, String)>>` matching `apply_dump`'s exact `export NAME='...'` single-quote grammar (returning `Some(Vec::new())` when `self.exports.is_empty()` and `None` on any syntax mismatch) and delta-aware `has_unsafe_shell_env_override(exports: &[(String, String)]) -> bool` (unconditional check on both `exports` and `std::env` for `GIT_EXTERNAL_DIFF`/`GIT_DIR`/`GIT_WORK_TREE`/`GIT_COMMON_DIR`/`GIT_INDEX_FILE`/`GIT_EXEC_PATH`/`GIT_CONFIG_PARAMETERS`/`GIT_CONFIG_COUNT`/`LD_PRELOAD`/`DYLD_INSERT_LIBRARIES`/`IFS`; mismatch check vs `std::env::var(k)` for `GIT_CONFIG_GLOBAL`/`GIT_CONFIG_SYSTEM`/`GIT_CONFIG_NOSYSTEM`/`RIPGREP_CONFIG_PATH`/`BASH_ENV`/`ENV`).
  2. In `crates/tools/src/shell_ast/safety_rules.rs`, implement linear `classify_sed_command_safety`, `classify_sed_script_safety`, `classify_awk_command_safety`, `classify_awk_script_safety`, `has_shell_brace_expansion`, and backslash-aware `has_shell_pattern_expansion` using byte/char-boundary-safe ASCII scanning and non-lookaround `regex::Regex` (for `AWK_STATIC_WRITE`, parse `print`/`printf` followed by non-`(` and linear scan to `>`/`>>` + `"..."`).
  3. In `crates/tools/src/shell_ast/git_config.rs`, implement `local_git_config_makes_command_unsafe(root: Node<'_>, probe: GitConfigProbe<'_>) -> bool` scanning AST `command` nodes for `cd`/`pushd` and `git diff`/`git status`, running `git -C <cwd> config --includes --show-scope --null --get-regexp '^diff\.external$|^core\.fsmonitor$'` with `.envs(pairs)` overlay (NO `.env_clear()`) when `env` is `Some(pairs)` non-empty, `64KiB` output cap, `1000ms` timeout (`kill()` + `wait()` on expiry), and fail-closed error handling.
  4. In `crates/tools/src/shell_ast/mod.rs`, initialize `tree_sitter::Language` via `OnceLock` and `tree_sitter::Parser` via `thread_local! { RefCell<Option<Parser>> }`; implement bare-`word` lowercase `command_name` enforcement, AST-aware `unquote_argument` (unquoting `raw_string`, `string`, POSIX-escaped `word`/`number`, and `concatenation`), `ansi_c_string`/`translated_string` in `SHELL_EXPANSION_TYPES`, `"comment"` -> `ReadOnly` (requiring at least one non-`"comment"` child at root), `evaluate_statement_safety`, `evaluate_command_safety`, `evaluate_redirection_safety`, `evaluate_substitutions`, per-command evaluators (`git`, `find`, `sed`, `awk`, `sort`, `tree`, `uniq`, `printf`, `rg`/`ripgrep`, `less`/`more`, `tee`, `dd`, `kill`/`killall`/`pkill`, write root commands), 32-command `READ_ONLY_ROOT_COMMANDS` (without `cd`), `variable_assignment`/`variable_assignments` -> `merge_safety(&[Unknown, evaluate_substitutions(node)])`, and single-depth `\\\n` continuation recheck (`allow_continuation_recheck: bool`).

- [ ] **Step 4: Run tests to verify they pass**

  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline --test shell_ast`
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline shell_state`
  Expected: PASS (all cases passing).

- [ ] **Step 5: Commit**

  ```bash
  git add Cargo.toml Cargo.lock crates/tools/Cargo.toml crates/tools/src/lib.rs crates/tools/src/shell_state.rs crates/tools/src/shell_ast crates/tools/tests/shell_ast.rs
  git commit -m "feat(tools): add tree-sitter-bash AST read-only command classifier"
  ```

---

### Task 2: `FileOpLock::SharedRead` 4-Mode Barrier & Multi-Call `BashRegistry`

**Files:**
- Modify: `crates/tools/src/file_op_lock.rs:22-415`
- Modify: `crates/tools/src/bridge.rs:34-435`
- Test: `crates/tools/src/file_op_lock.rs` (`mod tests`), `crates/tools/tests/bridge.rs`

**Interfaces:**
- Consumes: `std::collections::{HashMap, HashSet, VecDeque}`, `tokio::sync::oneshot`.
- Produces:
  - `FileOpLock::reserve_shared_read(&self) -> PendingFileOpLock`
  - `FileOpLock::wait_for_shared_read(&self) -> FileOpLockGuard`
  - Multi-call `BashRegistry` preserving all existing public method signatures (`arm`, `disarm`, `register_foreground`, `mark_finishing`, `rollback_transfer`, `mark_transferred`, `finish_transferred`, `clear_foreground`, `register`, `clear`, `kill`, `kill_active_call`, `active_calls`, `transfer`) and `ActiveBashCallState` public export.

- [ ] **Step 1: Write failing `SharedRead` lock tests and concurrent `BashRegistry` tests**

  1. In `crates/tools/src/file_op_lock.rs` `mod tests`, add:
     - `shared_read_runs_concurrently_with_shared_read_and_shared_path`: reserve two `SharedRead` and one `SharedPath("a.rs")`, assert all `is_ready()` and hold simultaneously.
     - `shared_read_conflicts_with_write_path_and_exclusive`: active `SharedRead` blocks `reserve_write_path("any.rs")` and `reserve_exclusive()`, and active `WritePath` / `Exclusive` blocks `reserve_shared_read()`.
     - `shared_read_waits_behind_queued_write_path_without_starvation`: active `SharedPath("a.rs")` -> queued `WritePath("a.rs")` (`!is_ready()`) -> queued `SharedRead` (`!is_ready()`), verifying release order `["writer", "shared_read"]`.
     - `releaser_releases_active_shared_read_holder`: `p = reserve_shared_read(); r = p.releaser(); g = p.wait().await;` then `w = reserve_write_path("a.rs")`; `r.release_if_active()` unblocks `w` before `g` drops, and late `drop(g)` is a no-op.
  2. In `crates/tools/tests/bridge.rs`, add `concurrent_foreground_bashes_track_independently_and_gate_transfer`:
     - Register `"call-1"` (pgid `101`) and `"call-2"` (pgid `102`) concurrently -> assert two `ForegroundBashSpawned` events, `active_calls()` contains both, `transfer()` returns `Err(TransferError::Other(_))`;
     - Drop guard for `"call-1"` -> assert `ForegroundBashCleared { call_id: "call-1" }` while `"call-2"` remains active; `transfer()` now delivers `TransferRequest` to `"call-2"`;
     - Verify `arm()` / `disarm(gen)` on two concurrent slots keeps each slot's `CancellationToken` independent, and `kill()` cancels both tokens.

- [ ] **Step 2: Run tests to verify they fail**

  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline file_op_lock`
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline --test bridge concurrent_foreground_bashes`
  Expected: FAIL (`reserve_shared_read` missing; `BashRegistry` second registration overwrites first).

- [ ] **Step 3: Implement `WaitKind::SharedRead` in `file_op_lock.rs` and multi-call `BashRegistry` in `bridge.rs`**

  1. In `crates/tools/src/file_op_lock.rs`: add `WaitKind::SharedRead`, `LockInner::active_global_readers: HashSet<u64>`, symmetric `conflicts_with` (`SharedRead` compatible only with `SharedRead` and `SharedPath`), update `activate`/`deactivate`/`release_id`/`conflicts_with_active`/`FileOpLockReleaser::release_if_active`, and expose `reserve_shared_read` + `wait_for_shared_read`.
  2. In `crates/tools/src/bridge.rs`: replace `state: Arc<Mutex<ActiveBashCallState>>` and `slot: Arc<Mutex<Option<ForegroundSlot>>>` with `entries: Arc<Mutex<Vec<ForegroundBashEntry>>>` and `slots: Arc<Mutex<Vec<ForegroundSlot>>>` (keeping `pub enum ActiveBashCallState` intact for re-export); implement per-`call_id` transitions, `kill()` iterating all `Spawned` pgids + cancelling all `slots`, `kill_active_call(target_call_id)` targeting only matching `call_id`, `active_calls()` returning all `Spawned` IDs, `transfer()` succeeding iff `Spawned` count `== 1` (erroring when `> 1`, preserving `AlreadyTransferred` / `AlreadyFinishing` / `NoActiveSpawnedBash` priorities when `0`), and preserving `register(pgid)` / `clear(pgid)`.

- [ ] **Step 4: Run tests to verify they pass**

  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline file_op_lock`
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline --test bridge`
  Expected: PASS (all cases passing).

- [ ] **Step 5: Commit**

  ```bash
  git add crates/tools/src/file_op_lock.rs crates/tools/src/bridge.rs crates/tools/tests/bridge.rs
  git commit -m "feat(tools): add SharedRead lock mode and multi-call BashRegistry tracking"
  ```

---

### Task 3: `ToolContext.read_only_bash` & Stateless Read-Only Execution in `BashTool`

**Files:**
- Modify: `crates/tools/src/tool.rs:94-260`
- Modify: `crates/tools/src/implementations/bash.rs:951-1085,1489-2290`
- Modify (`read_only_bash: false` in test `ToolContext` struct literals): `crates/tools/src/preview.rs:368`, `crates/tools/src/implementations/grep.rs`, `crates/tools/src/implementations/edit_file.rs`, `crates/tools/src/implementations/list_dir.rs`, `crates/tools/src/implementations/read_file.rs`, `crates/tools/src/implementations/write_file.rs`
- Test: `crates/tools/tests/bash.rs`, `crates/tools/tests/command_backend.rs`

**Interfaces:**
- Produces:
  - `pub read_only_bash: bool` on `ToolContext` (defaults to `false` in `ToolContext::new`)
  - `pub fn with_read_only_bash(mut self, read_only: bool) -> Self` on `ToolContext`

- [ ] **Step 1: Write failing `read_only_bash` state-isolation tests**

  1. In `crates/tools/tests/bash.rs`, add `read_only_bash_restores_shell_state_without_mutating_it`: seed `ShellState` with `cwd = subdir` and `exports = "export FOO='bar'\n"`; execute `BashTool` with `ctx.with_read_only_bash(true)` running `pwd && printf ':%s' "$FOO" && cd .. && export FOO=baz`; assert output reflects `subdir:bar` while `ShellState` afterward still has `cwd == subdir` and `exports == "export FOO='bar'\n"`.
  2. In `crates/tools/tests/command_backend.rs`, add `read_only_bash_sets_capture_shell_state_false_on_external_backend`: record `CommandSpec.capture_shell_state` via a mock `CommandBackend` and assert `false` when `ctx.with_read_only_bash(true)` and `true` when `read_only_bash == false`.

- [ ] **Step 2: Run tests to verify they fail**

  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline --test bash read_only_bash`
  Expected: FAIL (`no method named with_read_only_bash`).

- [ ] **Step 3: Add `ToolContext.read_only_bash` and skip `ShellState` capture/writeback in `BashTool`**

  1. Add `pub read_only_bash: bool` (initialized `false` in `ToolContext::new`) and `with_read_only_bash` to `crates/tools/src/tool.rs`, and add `read_only_bash: false` to all struct-literal test contexts in `crates/tools/src/`.
  2. In `crates/tools/src/implementations/bash.rs`:
     - When `ctx.read_only_bash && !immediate_bg`:
       - In `run_external`: set `spec.capture_shell_state = false` and pass `ctx.read_only_bash` into `finish_foreground` so `apply_snapshot` is skipped even if an external/mock backend populates `exit.shell`;
       - In native foreground/`has_wait` path: skip `private_state_file()`, use `snapshot.wrap_restore_only(&args.command)`, pass `state_file = None` (including if promoted to background via `block_until_ms` or `transfer`), and skip `apply_state_dump`.

- [ ] **Step 4: Run tests to verify they pass**

  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline --test bash read_only_bash`
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline --test command_backend read_only_bash`
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline --lib`
  Expected: PASS (all cases passing).

- [ ] **Step 5: Commit**

  ```bash
  git add crates/tools/src/tool.rs crates/tools/src/implementations/bash.rs crates/tools/src/preview.rs crates/tools/src/implementations/grep.rs crates/tools/src/implementations/edit_file.rs crates/tools/src/implementations/list_dir.rs crates/tools/src/implementations/read_file.rs crates/tools/src/implementations/write_file.rs crates/tools/tests/bash.rs crates/tools/tests/command_backend.rs
  git commit -m "feat(tools): skip shell state capture for read-only bash calls"
  ```

---

### Task 4: Scheduler Wiring, Same-Batch TOCTOU Fencing & Parallel Execution Tests (`crates/shell`)

**Files:**
- Modify: `crates/shell/src/session/tool_calls.rs:319-346,663-694,740-750,1118,1891,2433-2603,2874-2884,5748,6185-6187`
- Test: `crates/shell/src/session/tool_calls.rs` (`mod tests`)

**Interfaces:**
- Consumes from Tasks 1–3: `tools::{has_unsafe_shell_env_override, is_shell_command_read_only_ast, GitConfigProbe}`, `FileOpLock::reserve_shared_read`, `ToolContext::with_read_only_bash`.
- Internal scheduler contracts in `crates/shell/src/session/tool_calls.rs`:
  - `MutationLockKey::SharedRead` (`is_mutating` -> `false`; `conflicts_with_edit` -> `true` vs `WritePath(_)`; `reserve_mutation_lock` -> `Some(lock.reserve_shared_read())`)
  - `is_mutating_slot(tool_name, lock_key)` -> `tool_name == "todo_write" || tool_name == "bash" || lock_key.is_mutating()`
  - `effective_bash_git_probe` + `mutation_lock_key_with_probe` + `preflight_one(..., has_unfinished_mutating_ahead: bool)`

- [ ] **Step 1: Update `mutation_lock_key_maps_all_tools_accurately` and add failing concurrency/barrier tests**

  In `crates/shell/src/session/tool_calls.rs` `mod tests`:
  1. Update `mutation_lock_key_maps_all_tools_accurately` around L6185: `{"command":"ls"}` -> `MutationLockKey::SharedRead` with `is_mutating_slot("bash", &key) == true`; add `{"command":"rm -rf tmp"}` and `{}` -> `MutationLockKey::Exclusive`.
  2. Add 5 deterministic tests (using barriers/latches on a mock `CommandBackend` or `FileBackend` rather than sleep timing):
     - `readonly_bash_calls_execute_in_parallel_and_with_read_file`: inside a real initialized temp git repo, run batch `[bash("git status"), bash("git diff"), read_file("a.txt")]`; verify both `bash` calls enter `CommandBackend::spawn` concurrently before either returns (proving `slot.mutating == true` on `SharedRead` `git status` does NOT falsely trigger `UnavailableFailClosed` on `git diff`), and `read_file` runs alongside them without blocking.
     - `mutating_or_unknown_bash_serializes_exclusively`: batch `[bash("python3 -c pass"), bash("ls")]` and `[bash("rm -f tmp"), read_file("a.txt")]`; assert the second call does not start until the first `Exclusive` call finishes.
     - `same_batch_mutating_slot_fences_git_probe_and_rw_order`:
       - `[write_file("a.txt", "V2"), bash("cat a.txt")]` -> `cat` runs after write and observes `"V2"`;
       - `[bash("cat a.txt"), write_file("a.txt", "V2")]` -> `cat` completes before `write_file` runs;
       - `[bash("cd other_repo"), bash("git diff")]` and `[write_file(".git/config", ...), bash("git diff")]` -> with `other_repo` or `.git/config` containing `diff.external` (or before finishing), `git diff` sees `has_unfinished_mutating_ahead == true` (`UnavailableFailClosed`) and classifies as `MutationLockKey::Exclusive` without delaying `preflight_one`.
     - `persisted_unsafe_shell_exports_downgrade_readonly_bash_to_exclusive`: seed `ctx.bridge.shell_state()` with `export GIT_EXTERNAL_DIFF='/tmp/helper'\n`; assert `preflight_one` assigns `MutationLockKey::Exclusive` to both `bash("git diff")` and `bash("ls")`.
     - `cancel_concurrent_readonly_bash_terminates_cleanly`: start two blocking read-only `bash` calls in one batch, cancel the turn token while both are active, assert the batch returns cancelled after both handles finish cleanup and `ctx.bridge.bash.active_calls().is_empty()`.

- [ ] **Step 2: Run targeted tests to verify they fail**

  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline --lib tool_calls::tests::mutation_lock_key_maps_all_tools_accurately`
  Expected: FAIL (`expected SharedRead, got Exclusive`).

- [ ] **Step 3: Wire `MutationLockKey::SharedRead`, `effective_bash_git_probe`, TOCTOU fence, and `read_only_bash` in `tool_calls.rs`**

  1. Add `MutationLockKey::SharedRead` (`is_mutating()` returns `false`; `conflicts_with_edit` returns `true` for `(SharedRead, WritePath(_)) | (WritePath(_), SharedRead)`; `reserve_mutation_lock` returns `Some(lock.reserve_shared_read())`).
  2. Update `is_mutating_slot(tool_name, lock_key)` to `tool_name == "todo_write" || tool_name == "bash" || lock_key.is_mutating()`.
  3. Add `effective_bash_git_probe` reading `ctx.bridge.shell_state()`: fail closed to `Err(())` if non-empty `exports` fails `parse_exports()`, if `parse_exports()` hits `has_unsafe_shell_env_override(&parsed)`, or if `exports` is empty and host `std::env` hits unconditional `has_unsafe_shell_env_override(&[])`; return `Ok(GitConfigProbe::UnavailableFailClosed)` if `logical || !ctx.bridge.commands().is_native() || has_unfinished_mutating_ahead`; otherwise return `Ok(GitConfigProbe::LocalDir { cwd, env })` using non-empty `shell_state.cwd` or `ctx.cwd`.
  4. Add `mutation_lock_key_with_probe` (preserving `mutation_lock_key` for `SelectedCall::edit_keys` and tests), pass `has_unfinished_mutating_ahead` from `Coordinator::dispatch_selected` (`(0..index).any(|k| !self.slots[k].finished && (self.slots[k].lock_key.is_mutating() || pending.contains(&k)))`, explicitly ignoring `slot.mutating`, and passing `false` in the early stream worker and unit test at L5748) into `preflight_one`, and set `.with_read_only_bash(true)` in `execute_prepared` only when `name == "bash" && matches!(prepared.origin, ToolOrigin::Builtin) && matches!(prepared.lock_key, MutationLockKey::SharedRead)`.

- [ ] **Step 4: Run targeted & suite tests to verify they pass**

  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline --lib tool_calls::tests`
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline --test background_tasks`
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline --lib`
  Expected: PASS (0 failures across all targets).

- [ ] **Step 5: Commit**

  ```bash
  git add crates/shell/src/session/tool_calls.rs
  git commit -m "feat(shell): dispatch AST-verified read-only bash calls in parallel"
  ```
