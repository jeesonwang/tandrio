# Repository Guidelines

## Project Structure & Module Organization

Tandrio is a Rust 2021 Cargo workspace with ten crates in `crates/`. Layers are `protocol`, `skills`, `sampler`, `tools`, `mcp`, `agent`, `chat`, `shell`, `acp`, and `tandrio`. Crate code lives in `src/`, integration tests in `tests/`, docs in `docs/`, workflows in `.github/workflows/`, and support scripts in `scripts/`.

## Build, Test, and Development Commands

Rust 1.88.0 is pinned in `rust-toolchain.toml`.

- `cargo build --workspace` builds the workspace.
- `cargo run -p tandrio -- [OPTIONS] [PROMPT]` runs the CLI.
- `cargo fmt --all -- --check` checks formatting.
- `cargo clippy --workspace --all-targets --no-deps --locked -- -D warnings` runs the CI lint gate.
- `cargo check --workspace --all-features --locked` checks all features.
- `cargo test --workspace --locked` runs Rust tests. Use `cargo test -p <crate> --locked` for a focused run.
- `python3 -m unittest discover -s scripts/tests -v` runs Python tests.

## Coding Style & Naming Conventions

Use rustfmt. Name functions and modules `snake_case`, types `UpperCamelCase`, and constants `SCREAMING_SNAKE_CASE`. Keep one-way dependencies per `docs/architecture.md`. Library crates must not depend on the `tandrio` binary crate.

## Testing Guidelines

Use `#[test]` or `#[tokio::test]` with behavior-based names. Put cross-module behavior and fixtures in crate `tests/`. Update `unittest` cases for `scripts/` changes. CI has no percentage coverage gate. Add focused regression tests before running the full suite.

## Tool Interface Change Policy

Get explicit maintainer approval before changing any tool input parameter or output behavior. This covers adding, removing, renaming, changing type, or changing required/optional status, plus changing return fields, status enums, or error semantics. The request must state what changes, why, and which open-source harness informed it. Wait for approval before editing. The same rule applies to specifications and design documents. Until then, mark the change pending confirmation and do not present it as settled design.

## Commit & Pull Request Guidelines

Use the existing Conventional Commit pattern, such as `fix(tandrio): ...`, `test(acp): ...`, or `ci: ...`. Keep changes focused. PRs should summarize changes, verification commands and results, and documentation, configuration, or platform impact. For TUI changes, include a reproduction or terminal capture when useful.

## Security and Contributor Practices

Do not commit keys or credentials. Bash has no OS sandbox by default, so review command and workspace-boundary changes. Keep temporary files scoped and remove confirmed-unused artifacts. Limit heavy checks and base fixes on inspected files and observed results.
