# Merge Crate Integration Tests Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Consolidate all 180 standalone `crates/*/tests/*.rs` integration test files across 10 workspace crates down to 18 binaries (10 unified `tests/integration.rs` targets + 8 process-isolated exemptions) and trim dev-profile dependency debuginfo.

**Architecture:** Each crate moves non-exempted `tests/<name>.rs` files into `tests/integration/<name>.rs` and mounts them from `tests/integration.rs` via `#[path = "integration/<name>.rs"] mod <name>;`. Shared test helpers (`acp/tests/common`, `method_executor`, `method_cases`, `shell/tests/support/aux_fixture.rs`) and `ENV_LOCK`s are hoisted once to `tests/integration.rs`, `current_exe() + --exact` child names are prefixed with `<name>::`, and 4 unkeyed global fault-injection tests in `acp` are self-isolated via `current_exe()`.

**Tech Stack:** Rust 1.88.0, Cargo workspace, Tokio, `cargo test` / `cargo nextest`, `cargo clippy`, `rustfmt`.

**Spec:** [2026-12-14-merge-crate-integration-tests-design.md](../specs/2026-12-14-merge-crate-integration-tests-design.md)

## Global Constraints

- Follow `.agents/skills/rust-dev/SKILL.md` Section 0: run **one cargo process at a time**, never run `cargo clean`, never set a fresh `CARGO_TARGET_DIR`, and never run `--release`.
- Do not change production code (`crates/*/src/`) or test assertion semantics.
- Keep all 8 exempted test files in place untouched at `crates/<crate>/tests/<name>.rs`.
- Do not set `autotests = false` in `Cargo.toml` and do not place `main.rs` inside `tests/integration/`.
- `tokio::sync::Mutex::blocking_lock()` must only be used in synchronous `#[test]` functions; async `#[tokio::test]` functions must use `.lock().await`.

## Review Focus

- `current_exe() + --exact "<fn>"` false greens: Cargo matches 0 tests and exits 0 if the module prefix `<mod>::` is missing; verify every updated subprocess test executes and passes (including asserting `"1 passed"` on the 4 new `acp` guards).
- `ENV_LOCK` deadlocks or Tokio runtime panics when unifying `std::sync::Mutex` and `tokio::sync::Mutex` across sync `#[test]` and async `#[tokio::test]` in `tandrio` and `mcp`.
- Unintended process-global interference during multi-threaded `cargo test --workspace --locked` across merged modules (shared `OnceLock` tracing subscribers or unkeyed fault injectors).
- Missing `#[cfg(unix)]` gating or leftover `#![cfg(unix)]` inner attributes in moved submodules causing compile errors on module inclusion.
- Unused import / `dead_code` warnings under `cargo clippy --workspace --all-targets -- -D warnings` after hoisting `common`, `method_executor`, `method_cases`, and `aux_fixture`.

---

### Task 1: Dev Profile Debuginfo Optimization

**Files:**
- Modify: `Cargo.toml`

- [x] **Step 1: Add `[profile.dev]` settings to `Cargo.toml`**
  Add `[profile.dev]` (`debug = "line-tables-only"`) and `[profile.dev.package."*"]` (`debug = false`).
- [x] **Step 2: Verify manifest parses cleanly**
  Run: `cargo metadata --no-deps --format-version 1 > /dev/null`

### Task 2: Migrate Leaf Crates (`agent`, `skills`, `protocol`, `sampler`)

**Files:**
- Modify/Move: `crates/agent/tests/*`, `crates/skills/tests/*`, `crates/protocol/tests/*`, `crates/sampler/tests/*`
- Create: `crates/{agent,skills,protocol,sampler}/tests/integration.rs`

- [x] **Step 1: Migrate `crates/agent` (2 -> 1)**
  Move `prompt.rs`, `skills_prompt.rs` to `tests/integration/`, update `include_str!("../templates/prompt.md")` -> `include_str!("../../templates/prompt.md")`, create `tests/integration.rs`, and run `cargo test -p agent --tests --locked`.
- [x] **Step 2: Migrate `crates/skills` (4 -> 1)**
  Move 4 files to `tests/integration/`, replace `#![cfg(unix)]` in `remote_discovery.rs` with `#[cfg(unix)]` on the `mod` item in `tests/integration.rs`, and run `cargo test -p skills --tests --locked`.
- [x] **Step 3: Migrate `crates/protocol` (5 -> 1)**
  Move 5 files to `tests/integration/`, update `include_str!("fixtures/...")` -> `include_str!("../fixtures/...")` in `chat_completions.rs`, `messages.rs`, `responses.rs`, create `tests/integration.rs`, and run `cargo test -p protocol --tests --locked`.
- [x] **Step 4: Migrate `crates/sampler` (7 -> 1)**
  Move 7 files to `tests/integration/`, guard `one_shot.rs` env mutations with `crate::ENV_LOCK` (`TestEnvGuard::apply` / `set` to avoid multi-guard deadlock), create `tests/integration.rs`, and run `cargo test -p sampler --tests --locked`.

### Task 3: Migrate `crates/mcp` (15 -> 4)

**Files:**
- Exempted (keep in place): `crates/mcp/tests/{http_auth_privacy,http_startup_privacy,private_diagnostics}.rs`
- Move: remaining 12 `crates/mcp/tests/*.rs` -> `crates/mcp/tests/integration/*.rs`
- Create: `crates/mcp/tests/integration.rs`

- [x] **Step 1: Move 12 non-exempted tests and create `crates/mcp/tests/integration.rs`**
  Declare `pub(crate) static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());` at root and mount all 12 modules.
- [x] **Step 2: Fix relative `include_str!` and unify `ENV_LOCK`**
  Update `ambiguous_http_write_response.rs` (`"../ambiguous_http_support/server.py"`) and switch `http_client.rs` and `sse_client.rs` to `crate::ENV_LOCK`.
- [x] **Step 3: Verify `mcp` tests**
  Run: `cargo test -p mcp --tests --locked`

### Task 4: Migrate `crates/chat` (20 -> 3)

**Files:**
- Exempted (keep in place): `crates/chat/tests/{history_writer_buffer,history_writer_reaper_startup}.rs`
- Move: remaining 18 `crates/chat/tests/*.rs` -> `crates/chat/tests/integration/*.rs`
- Create: `crates/chat/tests/integration.rs`

- [x] **Step 1: Move 18 non-exempted tests and create `crates/chat/tests/integration.rs`**
  Lift `#![cfg(unix)]` from `history_writer_torn_tail.rs`, `history_writer_torn_tail_stage.rs`, and `image_restart_recovery.rs` to `#[cfg(unix)]` on their `mod` declarations.
- [x] **Step 2: Update `current_exe() + --exact` subprocess names**
  Prefix `<module>::` in `client_history.rs`, `image_restart_recovery.rs`, `native_append_recovery.rs`, `session_lease.rs`, and `session_transactions.rs`.
- [x] **Step 3: Verify `chat` tests**
  Run: `cargo test -p chat --tests --locked`

### Task 5: Migrate `crates/tools` (23 -> 1)

**Files:**
- Move: all 23 `crates/tools/tests/*.rs` -> `crates/tools/tests/integration/*.rs`
- Create: `crates/tools/tests/integration.rs`

- [x] **Step 1: Move 23 tests and create `crates/tools/tests/integration.rs`**
  Lift `#![cfg(unix)]` from `remote_policy.rs` and update `readonly_tools.rs` (`include_str!("../../src/implementations/list_dir.rs")`).
- [x] **Step 2: Update `current_exe() + --exact` subprocess names and isolate `bridge` `TMPDIR`**
  Prefix `bash::`, `pattern_ecma::`, and `remote_grep::` on all 8 exact child invocations, and add an async `tokio::process::Command` + `.kill_on_drop(true)` child-process guard with a dedicated `tempfile::tempdir()` as `TMPDIR`/`TEMP`/`TMP` to `bridge::bash_registry_transfer_hands_over_process_output_and_private_state_file_without_cwd_pollute`.
- [x] **Step 3: Verify `tools` tests**
  Run: `cargo test -p tools --tests --locked`

### Task 6: Migrate `crates/tandrio` (18 -> 1)

**Files:**
- Move: all 18 `crates/tandrio/tests/*.rs` -> `crates/tandrio/tests/integration/*.rs`
- Create: `crates/tandrio/tests/integration.rs`

- [x] **Step 1: Move 18 tests and create `crates/tandrio/tests/integration.rs`**
  Declare shared `pub(crate) static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());` and lift `#![cfg(unix)]` from `acp_helper_fixes.rs`, `model_switch_pty.rs`, `stdio_cleanup.rs`.
- [x] **Step 2: Unify `ENV_LOCK`, fix `include_str!`, and update `current_exe() + --exact`**
  Update `cli_config.rs` (sync `blocking_lock()` vs async `.lock().await`), `subagent_config_recovery.rs` (`crate::ENV_LOCK`, `"../fixtures/prompt_v1/..."`, `"subagent_config_recovery::..."`), and `acp_credential_source.rs` (`crate::ENV_LOCK`).
- [x] **Step 3: Verify `tandrio` tests**
  Run: `cargo test -p tandrio --tests --locked`

### Task 7: Migrate `crates/shell` (33 -> 1)

**Files:**
- Move: all 33 `crates/shell/tests/*.rs` -> `crates/shell/tests/integration/*.rs`
- Create: `crates/shell/tests/integration.rs`

- [x] **Step 1: Move 33 tests and hoist `aux_fixture` in `crates/shell/tests/integration.rs`**
  Mount `#[path = "support/aux_fixture.rs"] mod aux_fixture;` once at root, switch `auto_approval_e2e.rs`, `aux_model.rs`, `multiagent_acceptance.rs` to `use crate::aux_fixture;`, and update `subagents.rs` `#[path = "../subagent_modules/..."]`.
- [x] **Step 2: Verify `shell` tests** (767/771 pass with `RUST_MIN_STACK=8388608`; 3 pre-existing HEAD failures/hangs documented)
  Run: `cargo test -p shell --tests --locked`

### Task 8: Migrate `crates/acp` (53 -> 4)

**Files:**
- Exempted (keep in place): `crates/acp/tests/{stdio_budget_accounting,remote_error_privacy_evidence,sdk_diagnostics_privacy}.rs`
- Move: remaining 50 `crates/acp/tests/*.rs` -> `crates/acp/tests/integration/*.rs`
- Create: `crates/acp/tests/integration.rs`

- [x] **Step 1: Create `crates/acp/tests/integration.rs` with hoisted shared modules and isolation helper**
  Hoist `common`, `method_executor`, `sdk_wire`, `method_cases_*`, `method_prompt_cancel_support`, and define async `run_isolated_child_if_parent` (with `tokio::process::Command` + `.kill_on_drop(true)` and `NEXTEST` short-circuit).
- [x] **Step 2: Move 50 files and adapt module imports, `#[cfg(unix)]`, `include_str!`, `#[path]`, and `current_exe()`**
  Replace per-file `mod common;` / `pub mod method_executor;` with `use crate::...;`, fix relative paths, prefix `current_exe() + --exact` child names (`session_transaction_fix1`, `sessions`, `v2_updates`), and guard the 4 unkeyed global fault-injection tests (`auth`, `providers`, `faults`, `observability`).
- [x] **Step 3: Verify `acp` tests** (234 unit + 3 exempted binaries pass; 677 integration pass incl. `observability::compaction_notices_and_usage` alone; 6 pre-existing HEAD failures documented)
  Run: `cargo test -p acp --tests --locked`

### Task 9: Format & Full Workspace Verification

- [x] **Step 1: Run `cargo fmt --all` and `cargo fmt --all -- --check`**
- [x] **Step 2: Verify target count == 18, zero orphan `.rs` files in `tests/integration/`, and test inventory parity**
- [x] **Step 3: Run `cargo clippy --workspace --all-targets --no-deps --locked -- -D warnings`**
- [x] **Step 4: Run `cargo check --workspace --all-features --locked`**
- [x] **Step 5: Run doc tests and per-crate test suites**
