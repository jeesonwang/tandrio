# Local diagnostics projection

Upstream package: rmcp 3.2.0, registry.crates.io.
Upstream repository: https://github.com/modelcontextprotocol/rust-sdk
Exact crate VCS revision: 51ccb42993d6eb5075399672ce7a0c21a0e55eea.
Upstream source path: crates/rmcp.
Registry archive SHA256: 42b6914fac0be956fe704a38239c3f44a9f841d1b06a5713d2f638065593f5b5.

The complete upstream LICENSE was fetched as raw bytes from:
https://raw.githubusercontent.com/modelcontextprotocol/rust-sdk/51ccb42993d6eb5075399672ce7a0c21a0e55eea/LICENSE
SHA256: 0382b0057770ca05e9c350a50aa3b1c1fea84da0bc81d723bf00b9aa841be58a.
It contains the licensing transition notice, Apache-2.0 and MIT texts and the
CC-BY-4.0 documentation statement. It is preserved without editing. The crate's
original normalized license metadata is preserved, not rewritten as a legal
summary. All original upstream copyright/attribution notices remain intact.

Local projection prepared 2026-10-27 for the nanobuild ACP remediation. The upstream package Cargo.lock and registry cache marker are omitted; the workspace Cargo.lock remains authoritative. The original source and license provenance below are retained. Final validation belongs to the exact committed workspace revision.
Changes project diagnostics at their source in common service, client/server
handshake, async-RW codec, child process, HTTP worker/SSE/reqwest, and the client
progress/server tool-notification/name-validation helpers. Logs no longer carry
raw protocol values, peer info, IDs, reasons, method names, tool names, URLs,
headers, arbitrary error Display/Debug values or full worker quit objects.
Levels and fixed lifecycle messages remain, along with fixed event categories,
numeric counts/status, serde Category, std io ErrorKind, Duration, booleans,
and closed-set lifecycle reasons.

No protocol payload, handler argument/result, error return value, normal tool
body, manifest, feature, dependency, test expectation, build script, or public
API is intentionally changed. Diagnostic-only bindings are renamed to avoid
unused-variable warnings; the generic worker fatal arm no longer binds the
private fields used only by its old log. The async_rw unit-test read adapter's
single log is projected too; its behavior and assertions are unchanged.

Modified Rust files:
- src/service.rs
- src/service/client.rs
- src/service/server.rs
- src/transport/async_rw.rs
- src/transport/child_process.rs
- src/transport/worker.rs
- src/transport/streamable_http_client.rs
- src/transport/common/client_side_sse.rs
- src/transport/common/reqwest/streamable_http_client.rs
- src/handler/client/progress.rs
- src/handler/server/router/tool.rs
- src/handler/server/tool_name_validation.rs

This is not a general-purpose privacy-patched rmcp distribution. Auth/OAuth,
HTTP server/session/tower and Unix-socket features are not enabled by the
current workspace manifests and remain unmodified. Arbitrary application span
fields, user handler/third-party transport logs, dependency logs and panic hooks
are outside this source patch. Returned MCP errors intentionally retain their
original semantics and must be projected separately at public application error
boundaries, including HTTP auth challenge and private helper BackendError.
