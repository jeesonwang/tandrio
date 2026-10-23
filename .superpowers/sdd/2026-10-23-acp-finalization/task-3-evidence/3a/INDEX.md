# 3A 原始日志索引

文件名中的 green/final 仅是当时尝试名，不代表退出成功。以下从实际输出提取；完整原文同目录。

## task3-actual-failure-green.log

```text
    Finished `test` profile [unoptimized] target(s) in 10.27s
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 6 filtered out; finished in 0.14s
```

## task3-actual-failure-red.log

```text
    Finished `test` profile [unoptimized] target(s) in 1.21s
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 6 filtered out; finished in 0.13s
error: test failed, to rerun pass `-p acp --test receipt_lifecycle`
```

## task3-admission-race-green.log

```text
    Finished `test` profile [unoptimized] target(s) in 10.89s
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 23 filtered out; finished in 0.06s
```

## task3-admission-race-red.log

```text
    Finished `test` profile [unoptimized] target(s) in 11.59s
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 23 filtered out; finished in 0.05s
error: test failed, to rerun pass `-p acp --lib`
```

## task3-batch-close-green.log

```text
    Finished `test` profile [unoptimized] target(s) in 12.18s
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 8 filtered out; finished in 0.16s
```

## task3-batch-green.log

```text
    Finished `test` profile [unoptimized] target(s) in 11.02s
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.18s
```

## task3-batch-red.log

```text
    Finished `test` profile [unoptimized] target(s) in 2.72s
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.10s
error: test failed, to rerun pass `-p acp --test receipt_lifecycle`
```

## task3-close-context-green-2.log

```text
    Finished `test` profile [unoptimized] target(s) in 10.48s
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.50s
test result: ok. 9 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.72s
```

## task3-close-context-green.log

```text
    Finished `test` profile [unoptimized] target(s) in 11.02s
test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.55s
error: test failed, to rerun pass `-p acp --test concurrency`
```

## task3-commands-diagnostic.log

```text
    Finished `test` profile [unoptimized] target(s) in 0.29s
test result: FAILED. 10 passed; 3 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.44s
error: test failed, to rerun pass `-p acp --test commands`
```

## task3-commands-green.log

```text
    Finished `test` profile [unoptimized] target(s) in 3.11s
test result: ok. 13 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.46s
```

## task3-commands-idle-diagnostic.log

```text
    Finished `test` profile [unoptimized] target(s) in 1.19s
test result: FAILED. 10 passed; 3 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.46s
error: test failed, to rerun pass `-p acp --test commands`
```

## task3-exact-batch-green.log

```text
    Finished `test` profile [unoptimized] target(s) in 12.22s
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.57s
test result: ok. 10 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.83s
```

## task3-final-owner-green.log

```text
warning: `acp` (lib) generated 3 warnings
    Finished `test` profile [unoptimized] target(s) in 10.91s
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.11s
```

## task3-final-owner-red-2.log

```text
    Finished `test` profile [unoptimized] target(s) in 2.84s
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.12s
error: test failed, to rerun pass `-p acp --test receipt_lifecycle`
```

## task3-final-owner-red.log

```text
    Finished `test` profile [unoptimized] target(s) in 21.06s
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 3 filtered out; finished in 3.06s
error: test failed, to rerun pass `-p acp --test receipt_lifecycle`
```

## task3-fork-gate-green.log

```text
    Finished `test` profile [unoptimized] target(s) in 12.16s
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 6 filtered out; finished in 0.35s
```

## task3-gateway-stop-green.log

```text
    Finished `test` profile [unoptimized] target(s) in 8.80s
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 20 filtered out; finished in 0.01s
```

## task3-gateway-stop-red.log

```text
    Finished `test` profile [unoptimized] target(s) in 11.89s
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 20 filtered out; finished in 0.01s
error: test failed, to rerun pass `-p acp --lib`
```

## task3-operation-owner-green-2.log

```text
    Finished `test` profile [unoptimized] target(s) in 11.36s
test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 21 filtered out; finished in 10.07s
error: test failed, to rerun pass `-p acp --lib`
```

## task3-operation-owner-green-3.log

```text
error[E0412]: cannot find type `Value` in this scope
error[E0277]: the size for values of type `str` cannot be known at compilation time
error[E0277]: the size for values of type `str` cannot be known at compilation time
error: could not compile `acp` (lib test) due to 3 previous errors
```

## task3-operation-owner-green-4.log

```text
    Finished `test` profile [unoptimized] target(s) in 9.15s
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 21 filtered out; finished in 0.14s
```

## task3-operation-owner-green.log

```text
error[E0599]: no method named `session_id` found for struct `session::SessionCell` in the current scope
error[E0599]: no method named `session_id` found for struct `session::SessionCell` in the current scope
error[E0308]: mismatched types
error[E0599]: no method named `session_id` found for struct `session::SessionCell` in the current scope
error: could not compile `acp` (lib test) due to 4 previous errors
```

## task3-owner-phase-green-2.log

```text
    Finished `test` profile [unoptimized] target(s) in 11.17s
test result: ok. 13 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.44s
test result: FAILED. 8 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.15s
error: test failed, to rerun pass `-p acp --test receipt_lifecycle`
```

## task3-owner-phase-green.log

```text
error[E0425]: cannot find value `share` in this scope
error: could not compile `acp` (lib) due to 1 previous error
```

## task3-phase1-focused-2.log

```text
    Finished `test` profile [unoptimized] target(s) in 9.82s
test result: ok. 21 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.31s
test result: FAILED. 11 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.43s
error: test failed, to rerun pass `-p acp --test commands`
```

## task3-phase1-focused.log

```text
error: no test target named `extensions` in `acp` package
```

## task3-physical-green.log

```text
    Finished `test` profile [unoptimized] target(s) in 11.17s
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.18s
```

## task3-physical-integration-red.log

```text
    Finished `test` profile [unoptimized] target(s) in 11.69s
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.00s
error: test failed, to rerun pass `-p acp --test receipt_lifecycle`
```

## task3-physical-red.log

```text
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio_util`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0061]: this function takes 3 arguments but 2 arguments were supplied
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `tokio`
error[E0027]: pattern does not mention field `budget`
error[E0027]: pattern does not mention field `budget`
error[E0027]: pattern does not mention field `budget`
error[E0027]: pattern does not mention field `budget`
error[E0027]: pattern does not mention field `budget`
error[E0599]: no method named `unbounded_send` found for struct `OutgoingMessageTx` in the current scope
error[E0027]: pattern does not mention field `budget`
error[E0308]: mismatched types
error[E0308]: mismatched types
error[E0308]: mismatched types
error[E0061]: this function takes 6 arguments but 5 arguments were supplied
error[E0308]: mismatched types
error[E0308]: mismatched types
error[E0061]: this function takes 6 arguments but 5 arguments were supplied
error[E0063]: missing field `budget` in initializer of `jsonrpc::OutgoingMessage`
error[E0063]: missing field `budget` in initializer of `jsonrpc::OutgoingMessage`
error[E0061]: this function takes 6 arguments but 5 arguments were supplied
error[E0061]: this function takes 6 arguments but 5 arguments were supplied
error[E0308]: mismatched types
error[E0308]: mismatched types
error: could not compile `agent-client-protocol` (lib test) due to 55 previous errors
```

## task3-preparation-owner-red.log

```text
    Finished `test` profile [unoptimized] target(s) in 1.47s
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 7 filtered out; finished in 0.09s
error: test failed, to rerun pass `-p acp --test receipt_lifecycle`
```

## task3-receipt-phase-green-2.log

```text
    Finished `test` profile [unoptimized] target(s) in 11.35s
test result: FAILED. 5 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.55s
error: test failed, to rerun pass `-p acp --test receipt_lifecycle`
```

## task3-receipt-phase-green-3.log

```text
    Finished `test` profile [unoptimized] target(s) in 2.68s
test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.63s
```

## task3-receipt-phase-green.log

```text
    Finished `test` profile [unoptimized] target(s) in 11.01s
test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.59s
```

## task3-rewind-diagnostic.log

```text
    Finished `test` profile [unoptimized] target(s) in 10.61s
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 12 filtered out; finished in 1.32s
```

## task3-setup-owner-green-2.log

```text
    Finished `test` profile [unoptimized] target(s) in 1.39s
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 5 filtered out; finished in 0.21s
error: test failed, to rerun pass `-p acp --test receipt_lifecycle`
```

## task3-setup-owner-green.log

```text
    Finished `test` profile [unoptimized] target(s) in 10.27s
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 4 filtered out; finished in 0.19s
error: test failed, to rerun pass `-p acp --test receipt_lifecycle`
```

## task3-setup-owner-red-2.log

```text
warning: `acp` (lib) generated 3 warnings
    Finished `test` profile [unoptimized] target(s) in 1.30s
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 4 filtered out; finished in 0.14s
error: test failed, to rerun pass `-p acp --test receipt_lifecycle`
```

## task3-setup-owner-red.log

```text
warning: `acp` (lib) generated 3 warnings
    Finished `test` profile [unoptimized] target(s) in 2.64s
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 4 filtered out; finished in 3.16s
error: test failed, to rerun pass `-p acp --test receipt_lifecycle`
```

## task3-termination-green.log

```text
    Finished `test` profile [unoptimized] target(s) in 12.39s
test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.14s
```

## task3-termination-red.log

```text
    Finished `test` profile [unoptimized] target(s) in 1.37s
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 2 filtered out; finished in 0.11s
error: test failed, to rerun pass `-p acp --test receipt_lifecycle`
```

## task3-v2-owner-red-2.log

```text
    Finished `test` profile [unoptimized] target(s) in 1.22s
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 5 filtered out; finished in 3.11s
error: test failed, to rerun pass `-p acp --test receipt_lifecycle`
```

## task3-v2-owner-red.log

```text
    Finished `test` profile [unoptimized] target(s) in 3.12s
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 5 filtered out; finished in 0.01s
error: test failed, to rerun pass `-p acp --test receipt_lifecycle`
```

## task3a-cli-build-final.log

```text
    Finished `dev` profile [unoptimized] target(s) in 14.72s
```

## task3a-cli-build.log

```text
    Finished `dev` profile [unoptimized] target(s) in 14.30s
```

## task3a-clippy-final-inventory.log

```text
warning: `acp` (lib) generated 31 warnings (run `cargo clippy --fix --lib -p acp` to apply 9 suggestions)
warning: `acp` (test "receipt_lifecycle") generated 2 warnings (run `cargo clippy --fix --test "receipt_lifecycle"` to apply 2 suggestions)
warning: `acp` (test "commands") generated 2 warnings (2 duplicates)
warning: `acp` (test "session_transactions") generated 2 warnings (2 duplicates)
    Finished `dev` profile [unoptimized] target(s) in 9.96s
```

## task3a-clippy-nodeps.log

```text
error: this function has too many arguments (9/7)
error: this function has too many arguments (8/7)
error: this `if` statement can be collapsed
error: the `Err`-variant returned from this function is very large
error: the `Err`-variant returned from this function is very large
error: the `Err`-variant returned from this function is very large
error: you should consider adding a `Default` implementation for `TerminalLeaseRegistry`
error: the `Err`-variant returned from this function is very large
error: the `Err`-variant returned from this function is very large
error: the `Err`-variant returned from this function is very large
error: the `Err`-variant returned from this function is very large
error: the `Err`-variant returned from this function is very large
error: the `Err`-variant returned from this function is very large
error: the `Err`-variant returned from this function is very large
error: this function has too many arguments (8/7)
error: very complex type used. Consider factoring parts into `type` definitions
error: very complex type used. Consider factoring parts into `type` definitions
error: this function has too many arguments (9/7)
error: this `else { if .. }` block can be collapsed
error: this function has too many arguments (8/7)
error: use of `unwrap_or_else` to construct default value
error: very complex type used. Consider factoring parts into `type` definitions
error: very complex type used. Consider factoring parts into `type` definitions
error: very complex type used. Consider factoring parts into `type` definitions
error: this let-binding has unit value
error: this let-binding has unit value
error: omit braces around single expression condition
error: this `impl` can be derived
error: the borrowed expression implements the required traits
error: using `clone` on type `WriteTicket` which implements the `Copy` trait
error: this function has too many arguments (8/7)
error: using `map_err` over `inspect_err`
error: very complex type used. Consider factoring parts into `type` definitions
error: could not compile `acp` (lib) due to 33 previous errors
```

## task3a-clippy-warning-inventory.log

```text
warning: `acp` (lib) generated 31 warnings (run `cargo clippy --fix --lib -p acp` to apply 9 suggestions)
warning: `acp` (test "receipt_lifecycle") generated 2 warnings (run `cargo clippy --fix --test "receipt_lifecycle"` to apply 2 suggestions)
warning: `acp` (test "commands") generated 2 warnings (2 duplicates)
    Finished `dev` profile [unoptimized] target(s) in 8.79s
```

## task3a-clippy.log

```text
error: the `Err`-variant returned from this function is very large
error: the `Err`-variant returned from this function is very large
error: could not compile `sampler` (lib) due to 2 previous errors
error: the `Err`-variant returned from this function is very large
error: you should consider adding a `Default` implementation for `HelperCommandBackend`
error: you should consider adding a `Default` implementation for `ClientCommandBackend`
error: you should consider adding a `Default` implementation for `NativeCommandBackend`
error: the `Err`-variant returned from this function is very large
error: the `Err`-variant returned from this function is very large
error: the `Err`-variant returned from this function is very large
error: the `Err`-variant returned from this function is very large
error: the `Err`-variant returned from this function is very large
error: the `Err`-variant returned from this function is very large
error: the `Err`-variant returned from this function is very large
error: the `Err`-variant returned from this function is very large
error: the `Err`-variant returned from this function is very large
error: the `Err`-variant returned from this function is very large
error: the `Err`-variant returned from this function is very large
error: the `Err`-variant returned from this function is very large
error: manual implementation of `ok`
error: very complex type used. Consider factoring parts into `type` definitions
error: very complex type used. Consider factoring parts into `type` definitions
error: use of `or_insert_with` to construct default value
error: this `let...else` may be rewritten with the `?` operator
error: match can be simplified with `.unwrap_or_default()`
error: the `Err`-variant returned from this function is very large
error: the `Err`-variant returned from this function is very large
error: could not compile `tools` (lib) due to 24 previous errors
```

## task3a-focused-final-2.log

```text
    Finished `test` profile [unoptimized] target(s) in 13.83s
test result: ok. 23 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.35s
test result: ok. 13 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.33s
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.50s
test result: ok. 10 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.40s
test result: ok. 11 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.85s
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.78s
test result: ok. 10 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.47s
test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 2.38s
test result: FAILED. 6 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.45s
error: test failed, to rerun pass `-p acp --test session_transactions`
```

## task3a-focused-final-3.log

```text
    Finished `test` profile [unoptimized] target(s) in 12.77s
test result: ok. 24 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.36s
test result: ok. 13 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.35s
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.51s
test result: ok. 10 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.37s
test result: ok. 11 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.81s
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.77s
test result: ok. 10 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.44s
test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 2.36s
test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 2.66s
test result: FAILED. 6 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 4.14s
error: test failed, to rerun pass `-p acp --test v1_turn`
```

## task3a-focused-final.log

```text
    Finished `test` profile [unoptimized] target(s) in 14.47s
test result: ok. 23 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.38s
test result: ok. 13 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.41s
test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.53s
error: test failed, to rerun pass `-p acp --test concurrency`
```

## task3a-v1-turn-final.log

```text
    Finished `test` profile [unoptimized] target(s) in 3.24s
test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.94s
```

## task3a-v2-turn-final.log

```text
    Finished `test` profile [unoptimized] target(s) in 0.30s
test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.97s
```
