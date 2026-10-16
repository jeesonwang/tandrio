use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tools::{
    BackendError, BackendResult, CommandSpec, HeartbeatReport, HelperJobId, HelperOutput,
    JobParams, OutputCursor, OutputParams, OutputWire, PrepareParams, PreparedShellJob,
    SandboxWire, ShellStateSnapshot, StateWire, HEARTBEAT_INTERVAL, TOOL_HEARTBEAT, TOOL_KILL,
    TOOL_OUTPUT, TOOL_PREPARE, TOOL_RELEASE, TOOL_STATE,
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
        decode(&text)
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
        let wire: OutputWire = decode(&text)?;
        let stdout = decode_b64(&wire.stdout_b64)?;
        let stderr = decode_b64(&wire.stderr_b64)?;
        Ok(HelperOutput {
            stdout,
            stderr,
            cursor: OutputCursor {
                stdout: wire.stdout_cursor,
                stderr: wire.stderr_cursor,
            },
            eof: wire.eof,
        })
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
        self.job_call(TOOL_KILL, job).await.map(|_| ())
    }

    pub async fn release(&self, job: &HelperJobId) -> BackendResult<()> {
        self.job_call(TOOL_RELEASE, job).await.map(|_| ())
    }

    pub async fn heartbeat(&self) -> BackendResult<HeartbeatReport> {
        let text = self.call(TOOL_HEARTBEAT, serde_json::json!({})).await?;
        decode(&text)
    }

    async fn job_call(&self, tool: &str, job: &HelperJobId) -> BackendResult<String> {
        let params = JobParams { job: job.clone() };
        let value = serde_json::to_value(&params)
            .map_err(|_| BackendError::io("helper job could not be encoded"))?;
        self.call(tool, value).await
    }

    async fn call(&self, tool: &str, args: serde_json::Value) -> BackendResult<String> {
        let result = self
            .client
            .call(tool, args, CancellationToken::new())
            .await
            .map_err(map_mcp)?;
        let mut text = String::new();
        for block in &result.content {
            if let rmcp::model::ContentBlock::Text(part) = block {
                text.push_str(&part.text);
            }
        }
        if result.is_error.unwrap_or(false) {
            return Err(BackendError::denied(redacted_tool_error(&text)));
        }
        Ok(text)
    }
}

impl Drop for HelperClient {
    fn drop(&mut self) {
        self.suspend_heartbeat();
    }
}

fn utf8_env(env: &BTreeMap<OsString, OsString>) -> BackendResult<BTreeMap<String, String>> {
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

fn decode<T: serde::de::DeserializeOwned>(text: &str) -> BackendResult<T> {
    serde_json::from_str(text).map_err(|_| BackendError::io("invalid helper response"))
}

fn decode_b64(text: &str) -> BackendResult<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(text)
        .map_err(|_| BackendError::io("invalid helper output"))
}

fn map_mcp(err: McpError) -> BackendError {
    match err {
        McpError::Cancelled => BackendError::cancelled(),
        other => BackendError::io(other.to_string()),
    }
}

fn redacted_tool_error(text: &str) -> String {
    if text.is_empty() || text.contains('\n') || text.len() > 200 {
        "helper tool failed".into()
    } else {
        text.to_string()
    }
}
