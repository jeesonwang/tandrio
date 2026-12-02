use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use protocol::ExecutionOwner;

use super::SandboxRequirement;

pub const TOOL_PREPARE: &str = "tandrio_helper_prepare";
pub const TOOL_START: &str = "tandrio_helper_start";
pub const TOOL_STATUS: &str = "tandrio_helper_status";
pub const TOOL_OUTPUT: &str = "tandrio_helper_output";
pub const TOOL_STATE: &str = "tandrio_helper_state";
pub const TOOL_KILL: &str = "tandrio_helper_kill";
pub const TOOL_RELEASE: &str = "tandrio_helper_release";
pub const TOOL_HEARTBEAT: &str = "tandrio_helper_heartbeat";

pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
pub const LEASE_TIMEOUT: Duration = Duration::from_secs(30);
pub const JOB_ARG_PREFIX: &str = "nbjob1_";
pub const HELPER_SERVER_NAME: &str = "tandrio-acp-helper";
pub const HELPER_ROOT_ENV: &str = "TANDRIO_HELPER_ROOT";

/// Opaque job handle. The token is unguessable. Binding is the connection
/// lease, execution owner, namespace, and that token together.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelperJobId {
    pub lease_id: String,
    pub owner: ExecutionOwner,
    pub namespace: String,
    pub token: String,
}

impl std::fmt::Debug for HelperJobId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HelperJobId")
            .field("lease_id", &self.lease_id)
            .field("owner", &self.owner)
            .field("namespace", &self.namespace)
            .field("token_len", &self.token.len())
            .finish()
    }
}

impl HelperJobId {
    pub fn opaque_arg(&self) -> String {
        format!("{JOB_ARG_PREFIX}{}", self.token)
    }
}

/// Exec arguments are only [`HelperJobId::opaque_arg`]. Exports are absent.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedShellJob {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub job: HelperJobId,
}

impl std::fmt::Debug for PreparedShellJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedShellJob")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("job", &self.job)
            .finish()
    }
}

/// Private helper v1 snapshot budget per stream. Above this size keep equal
/// head/tail halves; total is the captured FD high-water mark, not bytes returned.
pub const HELPER_SNAPSHOT_BUDGET: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelperStreamSnapshot {
    pub head: Vec<u8>,
    pub tail: Vec<u8>,
    pub total: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelperSnapshot {
    pub stdout: HelperStreamSnapshot,
    pub stderr: HelperStreamSnapshot,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelperOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub cursor: super::OutputCursor,
    pub eof: bool,
    /// Present for a zero/zero cursor request. Independent of the returned chunk:
    /// chunk cursor advances only actual bytes, snapshot covers a fixed high water.
    pub snapshot: Option<HelperSnapshot>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxWire {
    NotRequired,
    Required,
}

impl From<SandboxRequirement> for SandboxWire {
    fn from(value: SandboxRequirement) -> Self {
        match value {
            SandboxRequirement::NotRequired => Self::NotRequired,
            SandboxRequirement::Required => Self::Required,
        }
    }
}

impl From<SandboxWire> for SandboxRequirement {
    fn from(value: SandboxWire) -> Self {
        match value {
            SandboxWire::NotRequired => Self::NotRequired,
            SandboxWire::Required => Self::Required,
        }
    }
}

/// Prepare request. Debug keeps export and env values out of logs.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PrepareParams {
    pub command: String,
    pub cwd: PathBuf,
    pub shell_cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub deadline_ms: u64,
    pub owner: ExecutionOwner,
    pub sandbox: SandboxWire,
    pub acp_confirmed: bool,
    pub client_terminal: bool,
    pub namespace: String,
    pub exports: String,
}

impl std::fmt::Debug for PrepareParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrepareParams")
            .field("command", &self.command)
            .field("cwd", &self.cwd)
            .field("shell_cwd", &self.shell_cwd)
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .field("deadline_ms", &self.deadline_ms)
            .field("owner", &self.owner)
            .field("sandbox", &self.sandbox)
            .field("acp_confirmed", &self.acp_confirmed)
            .field("client_terminal", &self.client_terminal)
            .field("namespace", &self.namespace)
            .field("exports_len", &self.exports.len())
            .finish()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HelperExit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    #[serde(default)]
    pub state_captured: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum HelperJobStatus {
    Running,
    Exited { exit: HelperExit },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct JobParams {
    pub job: HelperJobId,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OutputParams {
    pub job: HelperJobId,
    pub stdout: u64,
    pub stderr: u64,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StateWire {
    pub cwd: PathBuf,
    pub exports: String,
}

impl std::fmt::Debug for StateWire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateWire")
            .field("cwd", &self.cwd)
            .field("exports_len", &self.exports.len())
            .finish()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StreamSnapshotWire {
    pub head_b64: String,
    pub tail_b64: String,
    pub total: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SnapshotWire {
    pub stdout: StreamSnapshotWire,
    pub stderr: StreamSnapshotWire,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OutputWire {
    pub stdout_b64: String,
    pub stderr_b64: String,
    pub stdout_cursor: u64,
    pub stderr_cursor: u64,
    pub eof: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_v1: Option<SnapshotWire>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HeartbeatReport {
    pub server: String,
    pub lease_id: String,
    pub interval_sec: u64,
    pub lease_timeout_sec: u64,
}

pub fn job_token(arg: &str) -> Option<&str> {
    let token = arg.strip_prefix(JOB_ARG_PREFIX)?;
    if token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Some(token)
    } else {
        None
    }
}
