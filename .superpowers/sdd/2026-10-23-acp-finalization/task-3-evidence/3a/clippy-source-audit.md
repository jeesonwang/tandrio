# Clippy 诊断源码对照

这是诊断行与 BASE 源码对照，不是完整 BASE Clippy 运行。严格命令仍失败；不得称 lint 全绿。

- `crates/acp/src/agent.rs:959` → BASE 行 `951`：`async fn open_session(`
- `crates/acp/src/agent.rs:1453` → BASE 行 `1445`：`async fn fork_session(`
- `crates/acp/src/commands.rs:435` → BASE 行 `435`：`if report.message != "rewound"`
- `crates/acp/src/client_fs.rs:126` → BASE 行 `126`：`fn ensure_identity(&self, path: &PathIdentity) -> BackendResult<()> {`
- `crates/acp/src/client_fs.rs:135` → BASE 行 `135`：`fn authorize(&self, path: &Path) -> BackendResult<()> {`
- `crates/acp/src/client_fs.rs:462` → BASE 行 `462`：`fn snapshot_from_read(value: &Value) -> BackendResult<TextSnapshot> {`
- `crates/acp/src/client_terminal.rs:254` → BASE 行 `254`：`pub fn new() -> Self {`
- `crates/acp/src/client_terminal.rs:575` → BASE 行 `575`：`fn session_id(&self, spec: &CommandSpec) -> BackendResult<String> {`
- `crates/acp/src/client_terminal.rs:898` → BASE 行 `898`：`fn id_params(shared: &Shared) -> BackendResult<serde_json::Value> {`
- `crates/acp/src/client_terminal.rs:911` → BASE 行 `911`：`fn output_params(shared: &Shared) -> BackendResult<serde_json::Value> {`
- `crates/acp/src/client_terminal.rs:934` → BASE 行 `934`：`fn exit_from_response(shared: &Shared, value: serde_json::Value) -> BackendResult<CommandExit> {`
- `crates/acp/src/client_terminal.rs:1108` → BASE 行 `1108`：`fn prepare_job(root: &Path, spec: &CommandSpec) -> BackendResult<JobPaths> {`
- `crates/acp/src/client_terminal.rs:1145` → BASE 行 `1145`：`) -> BackendResult<CommandOutput> {`
- `crates/acp/src/client_terminal.rs:1196` → BASE 行 `1196`：`) -> BackendResult<(Projected, usize)> {`
- `crates/acp/src/content.rs:246` → BASE 行 `246`：`async fn image_parts(`
- `crates/acp/src/factory.rs:197` → BASE 行 `197`：`child_sampler_factory: Option<Arc<dyn Fn(&ChildSessionConfig) -> SamplerHandle + Send + Sync>>,`
- `crates/acp/src/gateway.rs:529` → BASE 行 `530`：`session: Option<(Arc<Mutex<HashMap<String, usize>>>, String)>,`
- `crates/acp/src/history.rs:40` → BASE 行 `40`：`fn flush_public_native(`
- `crates/acp/src/history.rs:351` → BASE 行 `23,29,68,296,351,413,449,498,504,537,554,562,606`：`} else {`
- `crates/acp/src/history.rs:630` → BASE 行 `630`：`fn legacy_id(`
- `crates/acp/src/permission.rs:275` → BASE 行 `275`：`.unwrap_or_else(CancellationToken::new);`
- `crates/acp/src/session.rs:115` → BASE 行 `115`：`pub notify: Arc<dyn Fn(&str, serde_json::Value) -> AcpResult<WriteTicket> + Send + Sync>,`
- `crates/acp/src/session.rs:136` → BASE 行 `136`：`failed_consumer: tokio::sync::Mutex<`
- `crates/acp/src/session.rs:219` → BASE 行 `219`：`send: Box<`
- `crates/acp/src/session.rs:1998` → BASE 行 `1985`：`let updates = match {`
- `crates/acp/src/session.rs:3006` → BASE 行 `2984`：`impl Default for V2Foreground {`
- `crates/acp/src/session.rs:3555` → BASE 行 `3493`：`owner: crate::factory::execution_owner(&inner.handle.session_id()),`
- `crates/acp/src/subagents.rs:282` → BASE 行 `282`：`.push(ticket.clone());`
- `crates/acp/src/projection.rs:84` → BASE 行 `84`：`pub(crate) fn remember_public(`
- `crates/acp/src/transport.rs:289` → BASE 行 `289`：`.map_err(|error| {`
- `crates/acp/src/auth.rs:560` → BASE 行 `560`：`) -> (`
- `crates/acp/tests/common/matrix.rs:68` → BASE 行 `68`：`rows.sort_by(|left, right| left.key().cmp(&right.key()));`
- `crates/acp/tests/common/trace.rs:77` → BASE 行 `77`：`if frame["id"].as_str() == Some(id) || frame["id"].to_string() == id {`
