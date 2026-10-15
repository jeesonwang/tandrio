# Vendored agent-client-protocol 3.3.0

Source: crates.io `agent-client-protocol` 3.3.0
checksum `02898d848a20eb09b8a392e85bb3a4c79dba01d369758185d102b001362a60da`
VCS `199532c7433f1aec207dd0cada299901a5621ece`
License: Apache-2.0 (`agent-client-protocol/LICENSE`)

Upstream tests and examples are not copied. `crates/acp` is the build and behavior check.
The crate is patched in place; there is no second JSON-RPC state machine.

Public `ConnectTo` / `Channel` cannot see the application queue, the raw transport
queue, or batch aggregation, and cannot stop payload traces or parse-error `data`.

## Patch list

1. `src/budget.rs` adds neutral `TransportBudgetHook` reserve (`admit`) / `rollback`
   plus dispatch and flush callbacks. No 512 MiB quota lives in the SDK.
2. `Builder::with_budget_hook` and `ByteStreams::with_budget_hook` install that hook
   on the agent connection and the physical line writer.
3. `send_raw_message` admits notification, request, response, and automatic-error
   bytes before enqueue and rolls the token back if the unbounded send fails.
   The outgoing actor rolls a token back when it drops a message that will not
   become a frame. The line writer releases the matching admissions only after
   `poll_flush` completes, including every response id in one batch frame.
4. Payload traces no longer record line text, message bodies, or parsed values.
   Malformed input is not copied into parse-error `data`. `json_cast` /
   `json_cast_params` no longer attach the original JSON value.
5. `handlers.rs`, `role.rs`, and `session.rs` log method, id, byte count, or an
   error code. They do not debug request or notification params, typed
   payloads, dispatches, or session updates.
