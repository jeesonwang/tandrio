---
name: rust-dev
description: >
  Rust workflow with a strict disk/CPU budget. Use when writing, modifying, reviewing, or
  debugging Rust code; running cargo check/build/test/clippy; fixing ownership, borrow, lifetime,
  error-handling, or async issues; editing Cargo.toml or profiles; or when builds are slow, target/ is
  huge, disk or CPU is maxed out, rust-analyzer is sluggish, or cargo prints "Blocking waiting for file lock".
  Invoke for: Rust, Cargo, cargo check, clippy, compile time, build performance, disk usage, target dir, wasm.
---

# Rust Dev (resource-frugal)

A merge of the top-ranked Rust skills, plus a strict disk/CPU budget:
- **rust-engineer** from [`Jeffallan/claude-skills`](https://github.com/Jeffallan/claude-skills): core workflow and MUST / MUST NOT
- [`actionbook/rust-skills`](https://github.com/actionbook/rust-skills): ask "why" before fixing, performance priorities
- **rust-best-practices** from [`apollographql/skills`](https://github.com/apollographql/skills/tree/main/skills/rust-best-practices): detailed rules. Read its chapters if that skill is installed, or open the link

**Precedence:** project instructions (CLAUDE.md, AGENTS.md, project scripts and docs) override this skill. If a project requires workspace-wide clippy, its own target-dir or worktree policy, a cleanup script, or background builds, follow the project. Within this skill, Section 0 overrides the other sections.

---

## 0. Resource budget (follow before every cargo invocation)

Rust builds fill disks fast: a single mid-sized workspace's `target/` easily passes 3 GB, and every toolchain in `~/.rustup` costs 0.5–1.6 GB. Find the core count if you need it: `sysctl -n hw.ncpu` (macOS) or `nproc` (Linux).

### First, learn the project (once per session, cheap)
- Read the workspace and relevant member manifests for package relationships, features enabled by consumers, and `[profile.*]` settings. Check project scripts, CI and Cargo config for the target triple and feature flags used by the affected build.
- Check for `rust-toolchain.toml`, `.cargo/config.toml`, `package.json` scripts, `wrangler.toml`, `Dioxus.toml`, `Makefile`/`justfile`
- **Find out which dev commands trigger release builds.** For example, `wrangler dev` runs `[build] command`, and that is often a `--release` script. Never run those casually.

### Rules

| Rule | Why |
|---|---|
| **Use `cargo check`, not `cargo build`**, unless an artifact is actually needed | Skipping codegen and linking cuts CPU and disk use to roughly ⅓–½ |
| Select the smallest set of packages that exercises the change. Include affected direct consumers when a library's API or feature-gated behavior changes. | Checking a library alone can miss a broken caller or code enabled only by that caller. |
| Match the build's target triple and feature selection in both check and Clippy, including `--no-default-features` when used. Verify distinct supported configurations separately if the change affects them. | Code behind platform or feature flags is only checked in configurations that enable it. |
| **No `--release`**, no release bundling (e.g. `dx bundle --release`, `worker-build --release`, `npm run build`), unless the user or project instructions ask for it | Release profiles with `lto = true` + `codegen-units = 1` are the most expensive builds there are |
| **No full `cargo clean`** unless the user or project instructions ask for it | Rebuilding the whole dependency tree from scratch is expensive. For stale artifacts, use `cargo sweep` (see references). If one crate's build state is corrupt (stale `OUT_DIR`, a broken incremental cache, an ICE after a toolchain change), use `cargo clean -p <crate>` |
| **One cargo process at a time.** Don't run cargo in parallel or in the background | Concurrent runs fight over the `target/` lock and waste CPU |
| Reuse a watcher result only when its output identifies the same workspace, covers the requested check, packages, target and features, and reflects the latest edits. | An idle watcher or a check for another workspace can appear in the same process list. |
| **Never set a fresh `CARGO_TARGET_DIR`.** Don't start a cold `target/` in a git worktree | Each extra target dir costs 2–3 GB plus a full rebuild |
| Run focused tests during iteration and check the names and results of the tests that ran. Run the full suite once at the end when required. | A filter that matches zero tests can still exit successfully. |
| Run Clippy once when finishing, using the project's lint targets and flags. | Repeated lint runs add cost between edits. |
| Use Cargo's `--message-format short` for concise diagnostics and keep Cargo's exit status. | A successful output filter can mask a failed build. |
| **Before adding a dependency**, ask: is `default-features = false` enough? Can std do it? | Every dependency adds compile time and disk, and bloats wasm output |

Use this to find candidate watchers on macOS and Linux. If their scope or result cannot be confirmed, run the requested check directly.
```bash
pgrep -fl 'dx serve|cargo watch|bacon|trunk serve|rust-analyzer'
```

For example, if a change affects `corelib` and its consumer `app`, adapt this Bash/zsh example to their actual build. Use the project's Clippy target selection if it differs from `--all-targets`.

```bash
scope=(-p corelib -p app --features corelib/extra)
# For a Wasm build without a configured target, add:
# scope+=(--target wasm32-unknown-unknown)
cargo check "${scope[@]}" --message-format short &&
  cargo clippy "${scope[@]}" --all-targets --message-format short -- -D warnings &&
  cargo fmt --check
```

Run the relevant tests with their package, features and target, using the project's runner for cross-target tests. For example, a host library test can be selected with `cargo test -p corelib --features extra --lib tests::regression -- --exact`. Confirm the named test ran and passed. On zero matches, use `cargo test -p corelib --features extra --lib -- --list` to find the name, or run the relevant test target without the filter. If the target cannot run locally, report which checks ran and which tests still need a runner.

---

## 1. Core workflow (from rust-engineer)

1. **Analyze ownership.** Who owns the data? Borrow or move? Annotate lifetimes only where inference fails.
2. **Design types and traits.** Make illegal states unrepresentable (newtypes, enums, type state).
3. **Implement safely.** Keep `unsafe` to a minimum, and give every `unsafe` block a `// SAFETY:` comment stating its invariants.
4. **Handle errors.** Use `Result` + `?`. Use `thiserror` in libraries and `anyhow` in binaries.
5. **Validate** with the Section 0 loop.

## 2. Ask "why" before fixing (from actionbook/rust-skills)

On a compile error, ask what the design is trying to express. Don't reach for `.clone()` or `Rc<RefCell<_>>` just to make it compile.
- E0382 (use after move): does this need ownership at all? Pass `&T` instead.
- E0499/E0502 (borrow conflict): should the struct be split, or the borrow scope shortened?
- E0597 (doesn't live long enough): who should own this data?
- `Send`/`Sync` errors: does this really cross threads? On wasm32 it usually doesn't.

Performance priority: **algorithm (10–1000×) > data structure (2–10×) > allocations (2–5×) > cache (1.5–3×)**. Measure first.

## 3. MUST / MUST NOT

**MUST**
- Match the parameter to how the callee uses it. Borrow `&str` or `&[T]` for read-only access. Accept `String` or `Vec<T>` when the callee takes ownership, such as a constructor that moves the value into a field.
- Pre-size with `Vec::with_capacity`. Chain iterators and avoid intermediate `.collect()` calls.
- Write doc comments on public APIs and unit tests for pure logic.
- In workspaces, pin shared dependency versions in `[workspace.dependencies]` so the same crate doesn't compile twice.

**MUST NOT**
- Use `unwrap()` in production or `expect` on recoverable failures such as invalid input or I/O errors. Handle the failure or propagate it with `Result` and `?`. Reserve production `expect` for an established invariant and explain in its message why the operation should succeed.
- `.clone()` just to silence the borrow checker
- Blocking calls inside async code
- Ignoring clippy. Every `#[allow]` needs a stated reason.
- Pulling in a heavy dependency for a small feature, especially for wasm targets

## 4. More

- Slow builds, full disk, profile tuning, rust-analyzer settings → [references/build-perf.md](references/build-perf.md)
- Detailed rules (clippy config, error hierarchies, dispatch choices) → [apollographql rust-best-practices](https://github.com/apollographql/skills/tree/main/skills/rust-best-practices)
