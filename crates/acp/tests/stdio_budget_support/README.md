# Task4 stdio budget evidence and unfinished lifecycle work

This private auxiliary target calls the actual `Gateway::serve_stdio`, original connection ContentBudget and real process stdin/stdout. It is separate from the actual tandrio CLI target in `crates/tandrio/tests/integration/stdio_cleanup.rs`.

The isolated child allocator observes actual successful 8 MiB/alignment1 piper allocations and deallocations. During each allocation it reads the same existing ledger; no fixture creates a substitute ledger, manually reserves pipe credit, swaps budgets, reduces the 128 MiB frame limit, or allocates dummy 8 MiB blocks. Parent wire payloads remain outside the observed child. For blocked-output cases, a test-only Python helper fills the real stdout OS pipe with whitespace while the parent delays reading; the original descriptor flags are restored before the Gateway writes. The tests require the affected response ticket to remain unflushed until the parent drains the pipe.

On Unix and Windows the production output owner holds a duplicate of the standard output handle and writes through it directly. This avoids treating Rust's line-buffered `Stdout::write` as an OS write; retiring the duplicate leaves the original standard output handle open.

The parent tests cover real stdin EOF and caller-future Drop, actual output blocking and independent input/output retirement, repeated actual output flush/pipe recreation, atomic insufficient-credit admission and real stdout EPIPE with stdin still open. Four original/extended tests passed before the later receipt changes; the EPIPE lifecycle test then independently passed after receipt integration. No complete same-source target PASS is claimed for the final handoff WIP.

The serving implementation currently pre-reserves both 8 MiB capacities plus exact Node/IO Box and fixed receipt allocations. The real Unblock remains in its Node; public poll_flush uses blocking1.7 poll_stop for both Reading and Writing. Explicit completion status tracks actual input/output separately, failures, original cleanup deadline and actual thread join. The serving future's Drop retains the original paid resources in the retirement supervisor. Fixed state uses paid Box ownership; it does not assume Arc allocation layout or an allocator capacity rounding contract.

**OPEN:** actual retirement-thread outer panic recovery. The original thread-stack queue failed a real regression by refunding the blocked IO's credit. The current partial patch stores pending/next/polling actual owners in process-supervisor Mutex slots, but the corresponding retry/restart patch was rejected by automatic approval and was not applied. The bounded outer-panic test is still unresolved. Do not treat current WIP as a complete stdio repair.

Evidence, commands, failures and exact source/log hashes are under `.superpowers/sdd/2026-10-23-acp-finalization/task-4-8-evidence/`; see `task-4-8-stdio-budget-handoff.md`. The skipped libtest entry is only an internal child helper, explicitly invoked by the parents with `--ignored --exact`; it is not an ignored acceptance case.

```sh
cargo test --offline --locked -p acp --test stdio_budget_accounting -- --nocapture
cargo test --offline --locked -p tandrio --test integration -- stdio_cleanup:: --nocapture
```

On Unix the CLI cases keep stdin open while the peer closes stdout after initialization. The v1 and v2 cases require exit within three seconds, a nonzero exit status for EPIPE, no pending pipe, and a joined retirement thread. The v2 cases cover both the default deadlines and the short 50 ms / 200 ms configuration. These empty connections do not exercise in-flight session or helper deadlines.

The gateway probe checks both pipe allocations have been released before the parent closes stdin. The final snapshot after gateway drop still requires zero bytes and items on the original ledger.

Full Task4 remains broader: SDK raw/parsed/typed/batch/outgoing and HTTP/error text, all five consumer Drop/EOF paths, piper Arc/blocking executor/runtime metadata, the Gateway allocation's new receipt-registration field, process-global stdio BufReader/LineWriter, true maximum legal frames and final CLI/SDK/IDE/provider/helper/24-group evidence. No final verified_revision or complete budget PASS is claimed.
