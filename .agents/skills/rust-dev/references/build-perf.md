# Build performance & disk usage

Sources: [Cargo Book – Optimizing Build Performance](https://doc.rust-lang.org/cargo/guide/build-performance.html),
[Rust Performance Book – Compile Times](https://nnethercote.github.io/perf-book/compile-times.html),
[Kobzol – Disable debuginfo to improve compile times](https://kobzol.github.io/rust/rustc/2025/05/20/disable-debuginfo-to-improve-rust-compile-times).

## Diagnose first

From the workspace or any member, run `cargo metadata --no-deps --format-version 1` and read the top-level `target_directory`. Use the same Cargo configuration and environment as the build. If the build script passes `--target-dir` explicitly, use that path. Measure the resolved directory if it exists, especially when worktrees share it.

```bash
du -h -d 1 "/path/from/target_directory"     # substitute the resolved path
du -sh ~/.rustup/toolchains/* ~/.cargo/registry ~/.cargo/git
cargo build -p <crate> --timings             # Cargo prints the timing report path
cargo tree -d                                # dependencies compiled in two versions
```

## A. Disk

| Action | Effect | How |
|---|---|---|
| Line-tables-only debuginfo in dev | target/debug ~30–50% smaller, and faster builds | `[profile.dev] debug = "line-tables-only"`. Backtraces keep file and line, but lldb/gdb lose local variables, so skip this if you step through code in a debugger |
| No debuginfo for dependencies | Dependency debuginfo is usually the biggest disk hog | `[profile.dev.package."*"] debug = false` |
| Sweep stale artifacts | Can free several GB | Install once with `cargo install cargo-sweep`, then `cargo sweep --time 14` (not used in 14 days), `cargo sweep --installed` (from uninstalled toolchains) |
| Remove unused toolchains | 0.5–1.6 GB each | `rustup toolchain list`, then `rustup toolchain uninstall <ver>`. Check that no project's `rust-toolchain.toml` pins it first |
| `~/.cargo` download cache | Auto-GC since Cargo 1.88 | Nothing to do |
| No target dir per worktree | 2–3 GB each | If needed, share one `CARGO_TARGET_DIR` across worktrees (the cost is lock contention) |

## B. CPU / build speed

| Action | Notes |
|---|---|
| Use `cargo check` while iterating | Skips codegen and linking |
| Keep release pipelines out of the dev loop | If a dev server's build hook runs `--release` (e.g. `wrangler dev` → build script), add a dev build script without `--release` and point a dev env at it |
| Cap parallel jobs so the machine stays responsive | Set `[build] jobs = -2` in `~/.cargo/config.toml` (negative means "all cores minus N", Cargo 1.68+), or use `nice -n 10 cargo ...` |
| macOS: keep Spotlight out of the build output | Use the resolved target directory under System Settings → Spotlight → Privacy. Cargo already excludes newly created target dirs from Time Machine; run `tmutil addexclusion` with the resolved path only for old ones |
| macOS linker | ld-prime (Xcode 15+) is already fast, so mold/lld aren't needed |
| Linux linker | x86_64 Linux uses lld by default since Rust 1.90. On other targets or older toolchains, try `mold` (`-C link-arg=-fuse-ld=mold`); it's optional |
| Optimize deps in dev (optional) | `[profile.dev.package."*"] opt-level = 1` makes dev binaries faster but the first build slower. Only use it if dev runtime is too slow |
| sccache | Little gain for a single project and costs extra disk. Only worth it when many projects share dependencies |
| Nightly parallel frontend | `RUSTFLAGS="-Zthreads=8"` is nightly-only. Not worth switching toolchains for |

## C. rust-analyzer (a hidden CPU hog)

- With check-on-save enabled, rust-analyzer runs its configured check command on save. The default is `check`; selecting `clippy` makes each save heavier.
- For wasm-only projects, set `"rust-analyzer.cargo.target": "wasm32-unknown-unknown"` so RA doesn't build a separate host copy.
- `"rust-analyzer.cargo.targetDir": true` moves RA into `target/rust-analyzer`. That removes lock fights with the terminal but **doubles disk**. Enable it only if "Blocking waiting for file lock" happens often.
- `"rust-analyzer.checkOnSave": false` turns save-checks off completely; run checks manually instead.

## D. Recommended profile snippet (confirm before applying)

```toml
[profile.dev]
debug = "line-tables-only"

[profile.dev.package."*"]
debug = false
```

`[profile.*]` is only honored in the workspace root `Cargo.toml`; in a member crate it is ignored (cargo prints a "profiles for the non root package will be ignored" warning). Custom profiles with `inherits = "dev"` (e.g. Dioxus's `wasm-dev` / `server-dev`) pick this up automatically.
