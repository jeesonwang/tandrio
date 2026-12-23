use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tools::{
    BackendError, BackendResult, CommandSpec, HeartbeatReport, HelperJobId, HelperJobStatus,
    HelperOutput, JobParams, OutputCursor, OutputParams, OutputWire, PrepareParams,
    PreparedShellJob, SandboxWire, ShellStateSnapshot, StateWire, HEARTBEAT_INTERVAL,
    TOOL_HEARTBEAT, TOOL_KILL, TOOL_OUTPUT, TOOL_PREPARE, TOOL_RELEASE, TOOL_START, TOOL_STATE,
    TOOL_STATUS,
};

use crate::client::McpClient;
use crate::config::McpError;

/// Calls the private helper tools through the existing MCP client.
pub struct HelperClient {
    client: Arc<McpClient>,
    namespace: String,
    heartbeat_on: Arc<AtomicBool>,
    task: Mutex<Option<JoinHandle<()>>>,
}

// TerminalHelper exposes BackendResult at this adapter boundary. The private
// helper calls below keep their errors boxed until they cross that boundary.
#[allow(clippy::result_large_err)]
impl HelperClient {
    pub fn from_connected(client: Arc<McpClient>, namespace: impl Into<String>) -> Self {
        let heartbeat_on = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&heartbeat_on);
        let caller = Arc::clone(&client);
        let task = tokio::spawn(async move {
            loop {
                if !flag.load(Ordering::SeqCst) {
                    break;
                }
                let _ = caller
                    .call(
                        TOOL_HEARTBEAT,
                        serde_json::json!({}),
                        CancellationToken::new(),
                    )
                    .await;
                tokio::time::sleep(HEARTBEAT_INTERVAL).await;
            }
        });
        Self {
            client,
            namespace: namespace.into(),
            heartbeat_on,
            task: Mutex::new(Some(task)),
        }
    }

    pub fn suspend_heartbeat(&self) {
        self.heartbeat_on.store(false, Ordering::SeqCst);
        if let Some(task) = self
            .task
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take()
        {
            task.abort();
        }
    }

    pub fn diagnostics(&self) -> Vec<String> {
        self.client.catalog_diagnostics()
    }

    pub fn stderr_tail(&self) -> String {
        self.client.stderr_tail()
    }

    pub fn child_pid(&self) -> u32 {
        self.client.child_pid()
    }

    pub async fn prepare(
        &self,
        spec: CommandSpec,
        state: ShellStateSnapshot,
    ) -> BackendResult<PreparedShellJob> {
        let params = PrepareParams {
            command: spec.command,
            cwd: spec.cwd,
            shell_cwd: state.cwd,
            env: utf8_env(&spec.env)?,
            deadline_ms: u64::try_from(spec.deadline.as_millis()).unwrap_or(u64::MAX),
            owner: spec.owner,
            sandbox: SandboxWire::from(spec.sandbox),
            acp_confirmed: spec.acp_confirmed,
            client_terminal: spec.client_terminal,
            namespace: self.namespace.clone(),
            exports: state.exports,
        };
        let value = serde_json::to_value(&params)
            .map_err(|_| BackendError::io("helper prepare could not be encoded"))?;
        let text = self.call(TOOL_PREPARE, value).await?;
        decode(&text).map_err(BackendError::from)
    }

    pub async fn start(&self, job: &HelperJobId) -> BackendResult<()> {
        self.job_call(TOOL_START, job)
            .await
            .map(|_| ())
            .map_err(BackendError::from)
    }

    /// Start the job only after the caller confirms admission at queue commit.
    pub async fn start_guarded(
        &self,
        job: &HelperJobId,
        cancel: CancellationToken,
        admit: tools::CommandStartAdmission<'_>,
    ) -> BackendResult<()> {
        let args = job_args(job).map_err(|err| *err)?;
        let mut admission_error = None;
        let mut commit = |enqueue: &mut dyn FnMut()| {
            admission_error = admit(enqueue).err();
        };
        let result = self
            .client
            .call_with_admission(TOOL_START, args, cancel, None, Some(&mut commit))
            .await;
        if let Some(err) = admission_error {
            return Err(*err);
        }
        helper_result_text(result.map_err(map_mcp)?)
            .map(|_| ())
            .map_err(|err| *err)
    }

    pub async fn status(&self, job: &HelperJobId) -> BackendResult<HelperJobStatus> {
        let text = self.job_call(TOOL_STATUS, job).await?;
        decode(&text).map_err(BackendError::from)
    }

    pub async fn output(
        &self,
        job: &HelperJobId,
        cursor: OutputCursor,
    ) -> BackendResult<HelperOutput> {
        let params = OutputParams {
            job: job.clone(),
            stdout: cursor.stdout,
            stderr: cursor.stderr,
        };
        let value = serde_json::to_value(&params)
            .map_err(|_| BackendError::io("helper output could not be encoded"))?;
        let text = self.call(TOOL_OUTPUT, value).await?;
        decode_output(decode(&text)?, cursor).map_err(BackendError::from)
    }

    pub async fn state(&self, job: &HelperJobId) -> BackendResult<ShellStateSnapshot> {
        let text = self.job_call(TOOL_STATE, job).await?;
        let wire: StateWire = decode(&text)?;
        Ok(ShellStateSnapshot {
            cwd: wire.cwd,
            exports: wire.exports,
        })
    }

    pub async fn kill(&self, job: &HelperJobId) -> BackendResult<()> {
        self.job_call(TOOL_KILL, job)
            .await
            .map(|_| ())
            .map_err(BackendError::from)
    }

    pub async fn release(&self, job: &HelperJobId) -> BackendResult<()> {
        self.job_call(TOOL_RELEASE, job)
            .await
            .map(|_| ())
            .map_err(BackendError::from)
    }

    pub async fn heartbeat(&self) -> BackendResult<HeartbeatReport> {
        let text = self.call(TOOL_HEARTBEAT, serde_json::json!({})).await?;
        decode(&text).map_err(BackendError::from)
    }

    async fn job_call(&self, tool: &str, job: &HelperJobId) -> Result<String, Box<BackendError>> {
        self.call(tool, job_args(job).map_err(|err| *err)?).await
    }

    async fn call(&self, tool: &str, args: serde_json::Value) -> Result<String, Box<BackendError>> {
        let result = self
            .client
            .call(tool, args, CancellationToken::new())
            .await
            .map_err(|err| Box::new(map_mcp(err)))?;
        helper_result_text(result)
    }
}

fn job_args(job: &HelperJobId) -> Result<serde_json::Value, Box<BackendError>> {
    serde_json::to_value(JobParams { job: job.clone() })
        .map_err(|_| Box::new(BackendError::io("helper job could not be encoded")))
}

fn helper_result_text(result: rmcp::model::CallToolResult) -> Result<String, Box<BackendError>> {
    let mut text = String::new();
    for block in &result.content {
        if let rmcp::model::ContentBlock::Text(part) = block {
            text.push_str(&part.text);
        }
    }
    if result.is_error.unwrap_or(false) {
        return Err(Box::new(helper_tool_error(&text)));
    }
    Ok(text)
}

impl Drop for HelperClient {
    fn drop(&mut self) {
        self.suspend_heartbeat();
    }
}

fn utf8_env(
    env: &BTreeMap<OsString, OsString>,
) -> Result<BTreeMap<String, String>, Box<BackendError>> {
    let mut out = BTreeMap::new();
    for (key, value) in env {
        let key = key
            .to_str()
            .ok_or_else(|| BackendError::unsupported("command env key is not utf-8"))?;
        let value = value
            .to_str()
            .ok_or_else(|| BackendError::unsupported("command env value is not utf-8"))?;
        out.insert(key.to_string(), value.to_string());
    }
    Ok(out)
}

fn decode<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, Box<BackendError>> {
    serde_json::from_str(text).map_err(|_| BackendError::io("invalid helper response").into())
}

fn decode_output(
    wire: OutputWire,
    cursor: OutputCursor,
) -> Result<HelperOutput, Box<BackendError>> {
    let stdout = decode_b64_limited(&wire.stdout_b64, 64 * 1024)?;
    let stderr = decode_b64_limited(&wire.stderr_b64, 64 * 1024)?;
    let snapshot = match wire.snapshot_v1 {
        Some(wire) if cursor.stdout == 0 && cursor.stderr == 0 => Some(tools::HelperSnapshot {
            stdout: decode_snapshot(wire.stdout)?,
            stderr: decode_snapshot(wire.stderr)?,
        }),
        None if cursor.stdout != 0 || cursor.stderr != 0 => None,
        _ => return Err(BackendError::io("invalid helper snapshot response").into()),
    };
    if (stdout.is_empty() && wire.stdout_cursor > cursor.stdout)
        || (stderr.is_empty() && wire.stderr_cursor > cursor.stderr)
        || wire.stdout_cursor != cursor.stdout.saturating_add(stdout.len() as u64)
            && !stdout.is_empty()
        || wire.stderr_cursor != cursor.stderr.saturating_add(stderr.len() as u64)
            && !stderr.is_empty()
    {
        return Err(BackendError::io("invalid helper output cursor").into());
    }
    Ok(HelperOutput {
        stdout,
        stderr,
        cursor: OutputCursor {
            stdout: wire.stdout_cursor,
            stderr: wire.stderr_cursor,
        },
        eof: wire.eof,
        snapshot,
    })
}

fn decode_b64_limited(text: &str, limit: usize) -> Result<Vec<u8>, Box<BackendError>> {
    if text.len() > limit.div_ceil(3) * 4 {
        return Err(BackendError::io("helper output exceeds limit").into());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(text)
        .map_err(|_| BackendError::io("invalid helper output"))?;
    if bytes.len() > limit {
        return Err(BackendError::io("helper output exceeds limit").into());
    }
    Ok(bytes)
}

fn decode_snapshot(
    wire: tools::StreamSnapshotWire,
) -> Result<tools::HelperStreamSnapshot, Box<BackendError>> {
    let budget = tools::HELPER_SNAPSHOT_BUDGET;
    let total =
        usize::try_from(wire.total).map_err(|_| BackendError::io("helper snapshot too large"))?;
    let head = decode_b64_limited(&wire.head_b64, budget)?;
    let tail = decode_b64_limited(&wire.tail_b64, budget / 2)?;
    let expected = if total <= budget {
        (total, 0)
    } else {
        (budget / 2, budget / 2)
    };
    if (head.len(), tail.len()) != expected {
        return Err(BackendError::io("invalid helper snapshot ranges").into());
    }
    Ok(tools::HelperStreamSnapshot {
        head,
        tail,
        total: wire.total,
    })
}

fn map_mcp(err: McpError) -> BackendError {
    // Private helper RPC errors can contain command env and shell exports.
    match err {
        McpError::Cancelled => BackendError::cancelled(),
        McpError::Timeout => BackendError::io("helper RPC timed out"),
        McpError::AuthRequired(_) => BackendError::io("helper authentication required"),
        McpError::Config(_) => BackendError::io("helper RPC configuration failed"),
        McpError::CatalogLimit(_) => BackendError::io("helper RPC message limit exceeded"),
        McpError::InvalidCatalog(_) => BackendError::io("helper RPC protocol failed"),
        McpError::Transport(_) => BackendError::io("helper RPC transport failed"),
    }
}

// This envelope belongs only to the private helper tool protocol, not ACP.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HelperErrorEnvelope {
    helper_error_v1: HelperErrorBody,
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HelperErrorBody {
    kind: String,
    operation_id: Option<String>,
    owner: Option<tools::ExecutionOwner>,
}

fn helper_tool_error(text: &str) -> BackendError {
    let Ok(HelperErrorEnvelope {
        helper_error_v1: body,
    }) = serde_json::from_str(text)
    else {
        return BackendError::io("invalid helper error response");
    };
    match body.kind.as_str() {
        "denied" => BackendError::denied("helper denied operation"),
        "not_found" => BackendError::not_found("helper job not found"),
        "unsupported" => BackendError::unsupported("helper operation unsupported"),
        "conflict" => BackendError::conflict("helper operation conflict"),
        "cancelled" => BackendError::cancelled(),
        "io" => BackendError::io("helper operation failed"),
        "cleanup_unconfirmed" => BackendError::io("helper cleanup unconfirmed"),
        "commit_unknown" => match (body.operation_id, body.owner) {
            (Some(id), Some(owner)) if !id.is_empty() => {
                BackendError::commit_unknown(id, owner, "helper commit unconfirmed")
            }
            _ => BackendError::io("invalid helper error response"),
        },
        _ => BackendError::io("invalid helper error response"),
    }
}

#[cfg(test)]
mod helper_error_tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    fn invalid_env_is_unsupported_without_private_values() {
        use std::os::unix::ffi::OsStringExt;

        let invalid = OsString::from_vec(b"private-env-\xff".to_vec());
        for env in [
            BTreeMap::from([(invalid.clone(), OsString::from("private-value"))]),
            BTreeMap::from([(OsString::from("PRIVATE_KEY"), invalid)]),
        ] {
            let error = utf8_env(&env).unwrap_err();
            assert_eq!(error.kind(), tools::BackendErrorKind::Unsupported);
            assert!(!error.message.contains("private"));
            assert!(!error.message.contains("PRIVATE_KEY"));
        }
        let env = BTreeMap::from([(OsString::from("KEY"), OsString::from("value"))]);
        assert_eq!(
            utf8_env(&env).unwrap(),
            BTreeMap::from([("KEY".into(), "value".into())])
        );
    }

    #[test]
    fn decode_errors_keep_private_response_out_of_diagnostics() {
        let error = decode::<StateWire>("private-response-not-json").unwrap_err();
        assert_eq!(error.kind(), tools::BackendErrorKind::Io);
        assert_eq!(error.message, "invalid helper response");
        let error = decode_b64_limited("private-output-not-base64!", 1024).unwrap_err();
        assert_eq!(error.kind(), tools::BackendErrorKind::Io);
        assert_eq!(error.message, "invalid helper output");
    }

    #[test]
    fn malformed_snapshot_and_cursor_are_safe_io_errors() {
        let mut wire = OutputWire {
            stdout_b64: String::new(),
            stderr_b64: String::new(),
            stdout_cursor: 0,
            stderr_cursor: 0,
            eof: true,
            snapshot_v1: None,
        };
        assert_eq!(
            decode_output(
                wire.clone(),
                OutputCursor {
                    stdout: 0,
                    stderr: 0
                }
            )
            .unwrap_err()
            .kind(),
            tools::BackendErrorKind::Io
        );
        wire.stdout_cursor = 5;
        assert!(decode_output(
            wire.clone(),
            OutputCursor {
                stdout: 1,
                stderr: 1
            }
        )
        .is_err());
        let malformed = tools::StreamSnapshotWire {
            head_b64: String::new(),
            tail_b64: String::new(),
            total: 170123,
        };
        assert!(decode_snapshot(malformed).is_err());
        assert!(decode_b64_limited(&"A".repeat(90000), 65536).is_err());
        wire.stdout_cursor = 1;
        wire.stderr_cursor = 1;
        assert!(decode_output(
            wire,
            OutputCursor {
                stdout: 1,
                stderr: 1
            }
        )
        .is_ok());
    }

    #[test]
    fn private_wire_preserves_kind_and_rejects_legacy() {
        use tools::BackendErrorKind as K;
        for (kind, expected) in [
            ("denied", K::Denied),
            ("io", K::Io),
            ("cleanup_unconfirmed", K::Io),
            ("cancelled", K::Cancelled),
            ("not_found", K::NotFound),
            ("unsupported", K::Unsupported),
            ("conflict", K::Conflict),
        ] {
            let wire = serde_json::json!({"helper_error_v1":{"kind":kind}}).to_string();
            assert_eq!(helper_tool_error(&wire).kind(), expected, "{kind}");
        }
        let owner = tools::ExecutionOwner {
            session_id: "s".into(),
            executor_id: Some("executor".into()),
            turn_id: Some("turn".into()),
        };
        let wire=serde_json::json!({"helper_error_v1":{"kind":"commit_unknown","operation_id":"operation-1","owner":owner}}).to_string();
        let err = helper_tool_error(&wire);
        assert_eq!(err.kind(), K::CommitUnknown);
        assert_eq!(err.operation_id.as_deref(), Some("operation-1"));
        assert_eq!(err.owner.as_ref(), Some(&owner));
        assert!(!err.proved_unstarted());
        for wire in [
            "denied",
            "secret raw failure",
            "{}",
            r#"{"helper_error_v1":{"kind":"future"}}"#,
        ] {
            let err = helper_tool_error(wire);
            assert_eq!(err.kind(), K::Io);
            assert!(!err.message.contains("secret"));
        }
    }
}
