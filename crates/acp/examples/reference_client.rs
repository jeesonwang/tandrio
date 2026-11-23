//! Project reference client using official ACP SDK 3.3 Client roles and ByteStreams.
//! Not an SDK-supplied CLI and not evidence of real agent/IDE interoperability.
//!
//! Usage: reference_client --protocol 1 --workspace /isolated/workspace
//! --state-root /isolated/state-parent --script /isolated/steps.json -- /abs/agent --acp
//! With --stdio-report /isolated/workspace/report.json (no child command), the
//! caller owns both processes and supplies stdin/stdout pipes. The report file
//! never claims an agent exit; the caller must observe that process itself.
//! Child args may contain the exact placeholder {STATE_DIR}. No shell is involved.
//! Script: [{"method":"authenticate","params":{"methodId":"configured_credentials"}},
//! {"method":"session/new","params":{}}]. The auth step maps to auth/login in v2.
//! Subsequent params may use
//! "sessionId":"$session" for the latest new/resume session. cwd is always pinned
//! to workspace; MCP servers and additional directories outside it are rejected.
//! v2 uses resume instead of load. fs/terminal callbacks are explicitly refused
//! and are not advertised. A successful CLI run is stdio against the child
//! process the caller supplied. It is not IDE evidence and not a real provider.

use std::{
    ffi::OsString,
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use agent_client_protocol::{self as sdk, ByteStreams, Client};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

const MAX_SCRIPT: u64 = 1024 * 1024;
const MAX_STEPS: usize = 64;

fn isolated_path(root: &Path, candidate: &Path) -> bool {
    if !candidate.is_absolute() || candidate.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    let Ok(root) = root.canonicalize() else {
        return false;
    };
    if candidate.exists() {
        return candidate.canonicalize().is_ok_and(|p| p.starts_with(&root));
    }
    // For a future leaf, verify every existing ancestor and reject dangling links.
    let mut ancestor = candidate;
    loop {
        if std::fs::symlink_metadata(ancestor).is_ok() {
            return ancestor.canonicalize().is_ok_and(|p| p.starts_with(&root));
        }
        let Some(parent) = ancestor.parent() else {
            return false;
        };
        ancestor = parent;
    }
}

fn protocol_allowed(protocol: u32) -> bool {
    matches!(protocol, 1 | 2)
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum PermissionChoice {
    #[default]
    Cancel,
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
}

fn select_permission(choice: PermissionChoice, options: &Value) -> Value {
    let kind = match choice {
        PermissionChoice::Cancel => return json!({"outcome":"cancelled"}),
        PermissionChoice::AllowOnce => "allow_once",
        PermissionChoice::AllowAlways => "allow_always",
        PermissionChoice::RejectOnce => "reject_once",
        PermissionChoice::RejectAlways => "reject_always",
    };
    // Select only an ID that the peer actually offered, never invent one.
    let id = options
        .as_array()
        .and_then(|items| items.iter().find(|v| v["kind"] == kind))
        .and_then(|v| v.get("optionId"))
        .and_then(Value::as_str);
    match id {
        Some(id) => json!({"outcome":"selected","optionId":id}),
        None => json!({"outcome":"cancelled"}),
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
enum Method {
    #[serde(rename = "session/new")]
    New,
    #[serde(rename = "session/prompt")]
    Prompt,
    #[serde(rename = "session/cancel")]
    Cancel,
    #[serde(rename = "session/load")]
    Load,
    #[serde(rename = "session/resume")]
    Resume,
    #[serde(rename = "session/list")]
    List,
    #[serde(rename = "session/set_config_option")]
    Config,
    #[serde(rename = "session/close")]
    Close,
    #[serde(rename = "authenticate")]
    Auth,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    method: Method,
    #[serde(default = "empty_object")]
    params: Value,
    #[serde(default, rename = "cancelAfterMs")]
    cancel_after_ms: Option<u64>,
    #[serde(default, rename = "cancelWhenFile")]
    cancel_when_file: Option<PathBuf>,
    #[serde(default, rename = "effectFile")]
    effect_file: Option<PathBuf>,
}
fn empty_object() -> Value {
    json!({})
}

fn params_for(step: &Step, workspace: &Path, session: &Option<Value>) -> Result<Value, sdk::Error> {
    if step
        .cancel_after_ms
        .is_some_and(|ms| ms == 0 || ms > 5000 || !matches!(step.method, Method::Prompt))
    {
        return Err(sdk::Error::invalid_params());
    }
    if step.cancel_when_file.as_ref().is_some_and(|path| {
        !matches!(step.method, Method::Prompt)
            || step.cancel_after_ms.is_some()
            || !isolated_path(workspace, path)
            || path.exists()
    }) || step.effect_file.as_ref().is_some_and(|path| {
        !matches!(step.method, Method::Close | Method::Resume) || !isolated_path(workspace, path)
    }) {
        return Err(sdk::Error::invalid_params());
    }
    let mut params = step
        .params
        .as_object()
        .cloned()
        .ok_or_else(sdk::Error::invalid_params)?;
    if params.get("sessionId") == Some(&json!("$session")) {
        params.insert(
            "sessionId".into(),
            session.clone().ok_or_else(sdk::Error::invalid_params)?,
        );
    }
    if matches!(step.method, Method::New | Method::Load | Method::Resume) {
        // No caller-controlled cwd or MCP child process escapes in the foundation.
        if let Some(cwd) = params.get("cwd") {
            if cwd.as_str().map(Path::new) != Some(workspace) {
                return Err(sdk::Error::invalid_params());
            }
        }
        params.insert("cwd".into(), json!(workspace));
        if params
            .get("mcpServers")
            .is_some_and(|v| v.as_array().is_none_or(|a| !a.is_empty()))
        {
            return Err(sdk::Error::invalid_params());
        }
        params.insert("mcpServers".into(), json!([]));
        if let Some(roots) = params.get("additionalDirectories") {
            let roots = roots.as_array().ok_or_else(sdk::Error::invalid_params)?;
            if roots.iter().any(|v| {
                !v.as_str()
                    .is_some_and(|p| isolated_path(workspace, Path::new(p)))
            }) {
                return Err(sdk::Error::invalid_params());
            }
        }
    }
    Ok(Value::Object(params))
}

fn typed<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, sdk::Error> {
    serde_json::from_value(value).map_err(|_| sdk::Error::invalid_params())
}

#[derive(Serialize)]
struct Report {
    protocol: u32,
    status: Status,
    completed_steps: usize,
    session_updates: usize,
    agent_exit_code: Option<i32>,
    cancelled_terminal_observed: bool,
    resumed_without_reexecution: bool,
}
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    TypedStepsCompletedNotInterop,
    StdioChildCompleted,
    StdioChildFailed,
    StdioExternalCompleted,
    StdioExternalFailed,
}

// v2 idle has no turn ID. We require serial prompts, the preceding terminal fully
// consumed, ordered SDK updates, current running, fixture arrival, cancel enqueue,
// then target idle. A malicious replay of running+idle cannot be disambiguated.
#[derive(Default)]
struct TurnObservation {
    session: Option<Value>,
    running: bool,
    cancel_sent: bool,
    terminal: Option<bool>,
    invalid_terminal: bool,
}
impl TurnObservation {
    fn begin(&mut self, session: Value) {
        *self = Self {
            session: Some(session),
            ..Self::default()
        };
    }
    fn observe(&mut self, value: &Value) {
        if self.session.as_ref() != value.get("sessionId") || self.terminal.is_some() {
            return;
        }
        match value.pointer("/update/state").and_then(Value::as_str) {
            Some("running") => self.running = true,
            Some("idle") => {
                // Ready ends this observation even when the peer reports no reason.
                // A later idle must never supply a reason for an earlier terminal.
                let reason = value.pointer("/update/stopReason").and_then(Value::as_str);
                self.invalid_terminal = !self.running || reason.is_none();
                self.terminal =
                    Some(self.running && self.cancel_sent && reason == Some("cancelled"));
                self.running = false;
            }
            _ => (),
        }
    }
    fn mark_cancel(&mut self) -> Result<(), sdk::Error> {
        if !self.running || self.terminal.is_some() {
            return Err(sdk::Error::invalid_request());
        }
        self.cancel_sent = true;
        Ok(())
    }
}

async fn wait_cancel_barrier(step: &Step) -> Result<(), sdk::Error> {
    if let Some(path) = &step.cancel_when_file {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if std::fs::read(path).is_ok_and(|bytes| bytes == b"arrived") {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(sdk::Error::internal_error());
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
    if let Some(ms) = step.cancel_after_ms {
        // Legacy arbitrary-peer scripts only. The driver uses actual arrival.
        tokio::time::sleep(Duration::from_millis(ms)).await;
        return Ok(());
    }
    Err(sdk::Error::invalid_params())
}

#[derive(Default)]
struct EffectObservation {
    baseline: Option<(PathBuf, usize)>,
    resumed: bool,
    checked_after_resume: bool,
}
impl EffectObservation {
    fn observe(
        &mut self,
        method: Method,
        path: &Path,
        permissions: usize,
    ) -> Result<(), sdk::Error> {
        // Duplicate append changes bytes; require an actual permission callback.
        let exact_effect = std::fs::read(path).is_ok_and(|bytes| bytes == b"fixture\n");
        if !exact_effect || permissions == 0 {
            return Err(sdk::Error::invalid_request());
        }
        if let Some((original, count)) = &self.baseline {
            if original != path || *count != permissions {
                return Err(sdk::Error::invalid_request());
            }
            if matches!(method, Method::Resume) {
                self.resumed = true;
            }
            if matches!(method, Method::Close) && self.resumed {
                self.checked_after_resume = true;
            }
        } else if matches!(method, Method::Close) {
            self.baseline = Some((path.to_path_buf(), permissions));
        } else {
            return Err(sdk::Error::invalid_request());
        }
        Ok(())
    }
    fn proven(&self) -> bool {
        self.resumed && self.checked_after_resume
    }
}

fn observed_exit_code(status: &std::process::ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status
            .code()
            .or_else(|| status.signal().map(|signal| -signal))
    }
    #[cfg(not(unix))]
    {
        status.code()
    }
}

// Only SDK typed request dispatch is used. These macros do not encode JSON-RPC,
// assign IDs, route responses, or duplicate the SDK connection state machine.
macro_rules! request {
    ($cx:expr, $ty:ty, $params:expr) => {{
        let response = $cx
            .send_request(typed::<$ty>($params)?)
            .block_task()
            .await?;
        serde_json::to_value(response).map_err(|_| sdk::Error::internal_error())?
    }};
}

macro_rules! refuse {
    ($builder:expr, $ty:ty) => {
        $builder.on_receive_request(
            async |_request: $ty, responder, _cx| {
                responder.respond_with_error(sdk::Error::method_not_found())
            },
            sdk::on_receive_request!(),
        )
    };
}

macro_rules! run_client {
    ($builder:expr, $wire:ident, $update:ident, $cancel:ident, $load:ty,
     $transport:expr, $workspace:expr, $steps:expr, $choice:expr, $version:expr, $initialize:expr) => {{
        use sdk::schema::$wire as wire;
        let updates = Arc::new(AtomicUsize::new(0));
        let counted = updates.clone();
        let turn = Arc::new(Mutex::new(TurnObservation::default()));
        let turn_seen = turn.clone();
        let permissions = Arc::new(AtomicUsize::new(0));
        let permissions_seen = permissions.clone();
        let choice = $choice;
        $builder
            .on_receive_request(async move |request: wire::RequestPermissionRequest, responder, _cx| {
                permissions_seen.fetch_add(1, Ordering::SeqCst);
                let options = serde_json::to_value(request.options).map_err(|_| sdk::Error::internal_error())?;
                let outcome = typed(select_permission(choice, &options))?;
                responder.respond(wire::RequestPermissionResponse::new(outcome))
            }, sdk::on_receive_request!())
            .on_receive_request(async |_request: wire::CreateElicitationRequest, responder, _cx| {
                responder.respond(wire::CreateElicitationResponse::new(wire::ElicitationAction::Decline))
            }, sdk::on_receive_request!())
            .on_receive_notification(async move |update: wire::$update, _cx| {
                counted.fetch_add(1, Ordering::Relaxed);
                let value = serde_json::to_value(&update).map_err(|_| sdk::Error::internal_error())?;
                turn_seen.lock().unwrap().observe(&value);
                Ok(())
            }, sdk::on_receive_notification!())
            .connect_with($transport, async move |cx| {
                let version = $version;
                let initialized = cx.send_request($initialize).block_task().await?;
                if initialized.protocol_version != (version as u16).into() { return Err(sdk::Error::invalid_request()); }
                let mut session = None;
                let steps = $steps;
                let workspace = $workspace;
                let mut completed = 0;
                let mut cancelled_terminal_observed = false;
                let mut effects = EffectObservation::default();
                for step in steps {
                    let params = params_for(&step, &workspace, &session)?;
                    let request_session = params.get("sessionId").cloned();
                    let response = match step.method {
                        Method::New => request!(cx, wire::NewSessionRequest, params),
                        Method::Prompt => {
                            let cancelling = step.cancel_after_ms.is_some() || step.cancel_when_file.is_some();
                            turn.lock().unwrap().begin(params["sessionId"].clone());
                            let sent = cx.send_request(typed::<wire::PromptRequest>(params.clone())?);
                            let response = if cancelling {
                                let cancel = typed::<wire::$cancel>(json!({"sessionId": params["sessionId"]}))?;
                                let (response, cancelled) = futures::join!(sent.block_task(), async {
                                    wait_cancel_barrier(&step).await?;
                                    if version == 2 {
                                        // Notifications and the request continuation share SDK ordering.
                                        // Wait for target running as well as the fixture arrival barrier.
                                        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                                        while !turn.lock().unwrap().running {
                                            if turn.lock().unwrap().terminal.is_some() { return Err(sdk::Error::invalid_request()); }
                                            if tokio::time::Instant::now() >= deadline { return Err(sdk::Error::internal_error()); }
                                            tokio::time::sleep(Duration::from_millis(2)).await;
                                        }
                                        // Keep observation excluded until cancel is enqueued.
                                        // A failed enqueue fails this operation regardless of state.
                                        let mut observation = turn.lock().unwrap();
                                        observation.mark_cancel()?;
                                        cx.send_notification(cancel)
                                    } else {
                                        cx.send_notification(cancel)
                                    }
                                });
                                cancelled?;
                                response?
                            } else { sent.block_task().await? };
                            let response = serde_json::to_value(response).map_err(|_| sdk::Error::internal_error())?;
                            if version == 2 {
                                let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
                                loop {
                                    {
                                        let observation = turn.lock().unwrap();
                                        if observation.invalid_terminal { return Err(sdk::Error::invalid_request()); }
                                        if let Some(cancelled) = observation.terminal {
                                            if cancelling && !cancelled { return Err(sdk::Error::invalid_request()); }
                                            cancelled_terminal_observed |= cancelling && cancelled;
                                            break;
                                        }
                                    }
                                    if tokio::time::Instant::now() >= deadline { return Err(sdk::Error::internal_error()); }
                                    tokio::time::sleep(Duration::from_millis(2)).await;
                                }
                            } else if cancelling {
                                if response["stopReason"] != "cancelled" { return Err(sdk::Error::invalid_request()); }
                                cancelled_terminal_observed = true;
                            }
                            response
                        },
                        Method::Auth => {
                            if version == 1 {
                                request!(cx, sdk::schema::v1::AuthenticateRequest, params)
                            } else {
                                request!(cx, sdk::schema::v2::LoginAuthRequest, params)
                            }
                        },
                        Method::Resume => request!(cx, wire::ResumeSessionRequest, params),
                        Method::List => request!(cx, wire::ListSessionsRequest, params),
                        Method::Config => request!(cx, wire::SetSessionConfigOptionRequest, params),
                        Method::Close => request!(cx, wire::CloseSessionRequest, params),
                        Method::Load => {
                            if version != 1 { return Err(sdk::Error::method_not_found()); }
                            request!(cx, $load, params)
                        }
                        Method::Cancel => { cx.send_notification(typed::<wire::$cancel>(params)?)?; Value::Null }
                    };
                    if matches!(step.method, Method::New | Method::Resume | Method::Load) {
                        if let Some(id) = response.get("sessionId").cloned().or(request_session) { session = Some(id); }
                    }
                    if let Some(path) = &step.effect_file {
                        effects.observe(step.method, path, permissions.load(Ordering::SeqCst))?;
                    }
                    completed += 1;
                }
                Ok(Report { protocol: version, status: Status::TypedStepsCompletedNotInterop,
                    completed_steps: completed, session_updates: updates.load(Ordering::Relaxed),
                    agent_exit_code: None, cancelled_terminal_observed,
                    resumed_without_reexecution: effects.proven() })
            }).await
    }};
}

struct Options {
    protocol: u32,
    workspace: PathBuf,
    state_root: PathBuf,
    script: PathBuf,
    permission: PermissionChoice,
    command: Vec<OsString>,
    config: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    stdio_report: Option<PathBuf>,
}

fn options() -> Result<Options, ()> {
    parse_options(std::env::args_os().skip(1))
}

fn parse_options(args: impl Iterator<Item = OsString>) -> Result<Options, ()> {
    let mut args = args;
    let (mut protocol, mut workspace, mut state_root, mut script) = (None, None, None, None);
    let mut permission = PermissionChoice::Cancel;
    let mut command = Vec::new();
    let (mut config, mut state_dir, mut stdio_report) = (None, None, None);
    while let Some(arg) = args.next() {
        if arg == "--" {
            command.extend(args);
            break;
        }
        let value = args.next().ok_or(())?;
        match arg.to_str().ok_or(())? {
            "--protocol" => {
                protocol = Some(value.to_str().ok_or(())?.parse::<u32>().map_err(|_| ())?)
            }
            "--workspace" => workspace = Some(PathBuf::from(value)),
            "--state-root" => state_root = Some(PathBuf::from(value)),
            "--script" => script = Some(PathBuf::from(value)),
            "--permission" => {
                permission =
                    serde_json::from_value(json!(value.to_str().ok_or(())?)).map_err(|_| ())?
            }
            "--config" => config = Some(PathBuf::from(value)),
            "--state-dir" => state_dir = Some(PathBuf::from(value)),
            "--stdio-report" => stdio_report = Some(PathBuf::from(value)),
            _ => return Err(()),
        }
    }
    let result = Options {
        protocol: protocol.ok_or(())?,
        workspace: workspace.ok_or(())?,
        state_root: state_root.ok_or(())?,
        script: script.ok_or(())?,
        permission,
        command,
        config,
        state_dir,
        stdio_report,
    };
    if !protocol_allowed(result.protocol)
        || (result.stdio_report.is_none() && result.command.is_empty())
        || !result.workspace.is_absolute()
        || !result.workspace.is_dir()
        || !result.state_root.is_absolute()
        || !result.state_root.is_dir()
        || result
            .command
            .first()
            .is_some_and(|p| !Path::new(p).is_absolute())
        || result.stdio_report.as_ref().is_some_and(|p| {
            !result.command.is_empty()
                || result.config.is_some()
                || !isolated_path(&result.workspace, p)
                || p.exists()
        })
    {
        return Err(());
    }
    Ok(result)
}

async fn run(options: Options) -> Result<Report, ()> {
    let workspace = options.workspace.canonicalize().map_err(|_| ())?;
    if std::fs::metadata(&options.script).map_err(|_| ())?.len() > MAX_SCRIPT {
        return Err(());
    }
    let data = std::fs::read(&options.script).map_err(|_| ())?;
    if data.len() as u64 > MAX_SCRIPT {
        return Err(());
    }
    let steps: Vec<Step> = serde_json::from_slice(&data).map_err(|_| ())?;
    if steps.len() > MAX_STEPS {
        return Err(());
    }
    if options.protocol == 2 && steps.iter().any(|s| matches!(s.method, Method::Load)) {
        return Err(());
    }
    let owned_state;
    let state_path;
    if let Some(dir) = &options.state_dir {
        if !dir.is_dir() || !isolated_path(&options.state_root, dir) {
            return Err(());
        }
        state_path = dir.canonicalize().map_err(|_| ())?;
        owned_state = None;
    } else {
        let state = tempfile::Builder::new()
            .prefix("acp-reference-")
            .tempdir_in(&options.state_root)
            .map_err(|_| ())?;
        state_path = state.path().to_path_buf();
        owned_state = Some(state);
    }
    if let Some(config) = &options.config {
        let bytes = std::fs::read(config).map_err(|_| ())?;
        if bytes.len() > 64 * 1024 {
            return Err(());
        }
        let dest = state_path.join(".nanobuild");
        std::fs::create_dir_all(&dest).map_err(|_| ())?;
        std::fs::write(dest.join("config.toml"), bytes).map_err(|_| ())?;
    }
    let external_stdio = options.stdio_report.is_some();
    let mut child = None;
    let outgoing: Box<dyn futures::AsyncWrite + Send + Unpin>;
    let incoming: Box<dyn futures::AsyncRead + Send + Unpin>;
    if external_stdio {
        // Same adapter as the SDK's Stdio transport. Do not put blocking stdin
        // on Tokio's runtime pool, whose shutdown would wait indefinitely.
        outgoing = Box::new(blocking::Unblock::new(std::io::stdout()));
        incoming = Box::new(blocking::Unblock::new(std::io::stdin()));
    } else {
        let mut command = tokio::process::Command::new(&options.command[0]);
        for arg in &options.command[1..] {
            if arg == "{STATE_DIR}" {
                command.arg(&state_path);
            } else {
                command.arg(arg);
            }
        }
        command
            .current_dir(&workspace)
            .env_clear()
            .env("HOME", &state_path)
            .env("TMPDIR", &state_path)
            .env("XDG_CONFIG_HOME", &state_path)
            .env("XDG_STATE_HOME", &state_path)
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut spawned = command.spawn().map_err(|_| ())?;
        outgoing = Box::new(spawned.stdin.take().ok_or(())?.compat_write());
        incoming = Box::new(spawned.stdout.take().ok_or(())?.compat());
        child = Some(spawned);
    }
    let transport = ByteStreams::new(outgoing, incoming);
    let choice = options.permission;
    let result = tokio::time::timeout(Duration::from_secs(30), async move {
        if options.protocol == 1 {
            use sdk::schema::v1;
            let builder = Client.builder();
            let builder = refuse!(builder, v1::ReadTextFileRequest);
            let builder = refuse!(builder, v1::WriteTextFileRequest);
            let builder = refuse!(builder, v1::CreateTerminalRequest);
            let builder = refuse!(builder, v1::TerminalOutputRequest);
            let builder = refuse!(builder, v1::WaitForTerminalExitRequest);
            let builder = refuse!(builder, v1::KillTerminalRequest);
            let builder = refuse!(builder, v1::ReleaseTerminalRequest);
            let mut report = run_client!(
                builder,
                v1,
                SessionNotification,
                CancelNotification,
                v1::LoadSessionRequest,
                transport,
                workspace,
                steps,
                choice,
                1_u32,
                v1::InitializeRequest::new(sdk::schema::ProtocolVersion::V1)
            )?;
            report.status = Status::StdioChildCompleted;
            Ok::<Report, sdk::Error>(report)
        } else {
            // No fs/terminal/load in v2; the branch rejects load before spawn.
            let mut report = run_client!(
                Client.v2(),
                v2,
                UpdateSessionNotification,
                CancelSessionNotification,
                sdk::schema::v1::LoadSessionRequest,
                transport,
                workspace,
                steps,
                choice,
                2_u32,
                sdk::schema::v2::InitializeRequest::new(
                    sdk::schema::ProtocolVersion::V2,
                    typed(json!({"name":"nanobuild-reference-client","version":"foundation"}))?
                )
            )?;
            report.status = Status::StdioChildCompleted;
            Ok::<Report, sdk::Error>(report)
        }
    })
    .await;
    // Dropping the SDK transport closes the child's stdin. A successful
    // interop report requires the child to observe EOF and exit successfully.
    // A timeout or failed session still kills and reaps the direct child.
    let mut status = None;
    if let Some(child) = child.as_mut() {
        if matches!(&result, Ok(Ok(_))) {
            if let Ok(Ok(observed)) =
                tokio::time::timeout(Duration::from_secs(5), child.wait()).await
            {
                status = Some(observed);
            }
        }
        if status.is_none() {
            let _ = child.start_kill();
            if let Ok(Ok(observed)) =
                tokio::time::timeout(Duration::from_secs(5), child.wait()).await
            {
                status = Some(observed);
            }
        }
    }
    let exit_code = status.as_ref().and_then(observed_exit_code);
    drop(owned_state);
    let mut report = match result {
        Ok(Ok(report)) => report,
        _ => Report {
            protocol: options.protocol,
            status: Status::StdioChildFailed,
            completed_steps: 0,
            session_updates: 0,
            agent_exit_code: exit_code,
            cancelled_terminal_observed: false,
            resumed_without_reexecution: false,
        },
    };
    report.agent_exit_code = exit_code;
    if external_stdio {
        report.status = if matches!(report.status, Status::StdioChildCompleted) {
            Status::StdioExternalCompleted
        } else {
            Status::StdioExternalFailed
        };
    } else if !status.is_some_and(|status| status.success()) {
        report.status = Status::StdioChildFailed;
    }
    Ok(report)
}

#[tokio::main]
async fn main() {
    let mut report_path = None;
    let result = match options() {
        Ok(options) => {
            report_path = options.stdio_report.clone();
            run(options).await
        }
        Err(()) => Err(()),
    };
    match result {
        Ok(report) => match serde_json::to_string(&report) {
            Ok(serialized) => {
                if let Some(path) = report_path {
                    use std::io::Write;
                    let written = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(path)
                        .and_then(|mut file| writeln!(file, "{serialized}"));
                    if written.is_err() {
                        eprintln!("reference_client: report failed");
                        std::process::exit(1);
                    }
                } else {
                    println!("{serialized}");
                }
                if matches!(
                    report.status,
                    Status::StdioChildFailed | Status::StdioExternalFailed
                ) {
                    std::process::exit(1);
                }
            }
            Err(_) => {
                eprintln!("reference_client: report failed");
                std::process::exit(1);
            }
        },
        Err(()) => {
            eprintln!(
                "reference_client: request/configuration/transport failed (details redacted)"
            );
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn external_stdio_rejects_child_commands_and_unsafe_report_paths() {
        let workspace = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let report = workspace.path().join("report.json");
        let base = vec![
            "--protocol".into(),
            "2".into(),
            "--workspace".into(),
            workspace.path().as_os_str().to_owned(),
            "--state-root".into(),
            state.path().as_os_str().to_owned(),
            "--script".into(),
            workspace.path().join("steps.json").into_os_string(),
            "--stdio-report".into(),
            report.clone().into_os_string(),
        ];
        let options = parse_options(base.clone().into_iter()).unwrap();
        assert!(options.command.is_empty());
        assert_eq!(options.stdio_report.as_ref(), Some(&report));
        let mut child = base.clone();
        child.extend([OsString::from("--"), OsString::from("/not-run")]);
        assert!(parse_options(child.into_iter()).is_err());
        let mut outside = base.clone();
        *outside.last_mut().unwrap() = state.path().join("report.json").into_os_string();
        assert!(parse_options(outside.into_iter()).is_err());
        let mut config = base.clone();
        config.extend([OsString::from("--config"), OsString::from("/not-read")]);
        assert!(parse_options(config.into_iter()).is_err());
        std::fs::write(&report, "existing").unwrap();
        assert!(parse_options(base.into_iter()).is_err());
        assert_eq!(std::fs::read_to_string(report).unwrap(), "existing");
    }

    #[tokio::test]
    async fn arrival_barrier_requires_new_exact_fixture_signal() {
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join("arrived");
        let step: Step = serde_json::from_value(json!({"method":"session/prompt",
            "params":{"sessionId":"target"},"cancelWhenFile":marker}))
        .unwrap();
        assert!(params_for(&step, root.path(), &None).is_ok());
        assert!(
            tokio::time::timeout(Duration::from_millis(15), wait_cancel_barrier(&step))
                .await
                .is_err()
        );
        std::fs::write(&marker, b"arrived").unwrap();
        assert!(wait_cancel_barrier(&step).await.is_ok());
        assert!(
            params_for(&step, root.path(), &None).is_err(),
            "stale barrier must be rejected before prompt"
        );
    }

    #[test]
    fn resume_requires_real_prior_effect_and_unchanged_permission_and_append() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("effect");
        let mut effect = EffectObservation::default();
        assert!(effect.observe(Method::Close, &file, 1).is_err());
        std::fs::write(&file, b"fixture\n").unwrap();
        assert!(effect.observe(Method::Close, &file, 0).is_err());
        effect.observe(Method::Close, &file, 1).unwrap();
        assert!(!effect.proven());
        effect.observe(Method::Resume, &file, 1).unwrap();
        assert!(!effect.proven());
        assert!(effect.observe(Method::Close, &file, 2).is_err());
        std::fs::write(&file, b"fixture\nfixture\n").unwrap();
        assert!(effect.observe(Method::Close, &file, 1).is_err());
        std::fs::write(&file, b"fixture\n").unwrap();
        effect.observe(Method::Close, &file, 1).unwrap();
        assert!(effect.proven());
    }

    #[test]
    fn target_terminal_requires_running_and_post_cancel_order() {
        let mut turn = TurnObservation::default();
        let idle = |id: &str, reason: &str| json!({"sessionId":id,"update":{"state":"idle","stopReason":reason}});
        turn.begin(json!("target"));
        turn.observe(&idle("target", "cancelled"));
        assert_eq!(turn.terminal, Some(false));
        assert!(turn.mark_cancel().is_err());
        turn.begin(json!("target"));
        turn.observe(&json!({"sessionId":"target","update":{"state":"running"}}));
        turn.mark_cancel().unwrap();
        turn.observe(&idle("other", "cancelled"));
        assert!(turn.terminal.is_none());
        turn.observe(&idle("target", "cancelled"));
        assert_eq!(turn.terminal, Some(true));
        turn.begin(json!("target"));
        assert!(turn.terminal.is_none());
        turn.observe(&json!({"sessionId":"target","update":{"state":"running"}}));
        turn.observe(&idle("target", "cancelled"));
        assert_eq!(turn.terminal, Some(false));
        assert!(turn.mark_cancel().is_err());
        for explicit_null in [false, true] {
            turn.begin(json!("target"));
            turn.observe(&json!({"sessionId":"target","update":{"state":"running"}}));
            turn.mark_cancel().unwrap();
            let mut ready = json!({"sessionId":"target","update":{"state":"idle"}});
            if explicit_null {
                ready["update"]["stopReason"] = Value::Null;
            }
            turn.observe(&ready);
            assert!(!turn.running);
            assert_eq!(turn.terminal, Some(false));
            turn.observe(&idle("target", "cancelled"));
            assert_eq!(turn.terminal, Some(false));
        }
    }

    #[test]
    fn workspace_boundary_rejects_parent_and_symlink_escape() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        assert!(isolated_path(root.path(), &root.path().join("new.txt")));
        assert!(!isolated_path(root.path(), &root.path().join("../escape")));
        assert!(!isolated_path(root.path(), outside.path()));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), root.path().join("link")).unwrap();
            assert!(!isolated_path(
                root.path(),
                &root.path().join("link/new.txt")
            ));
        }
    }
    #[test]
    fn invalid_protocol_is_not_silently_negotiated() {
        assert!(protocol_allowed(1));
        assert!(protocol_allowed(2));
        assert!(!protocol_allowed(0));
        assert!(!protocol_allowed(3));
    }
    #[test]
    fn script_policy_rejects_outside_cwd_and_mcp_processes() {
        let root = tempfile::tempdir().unwrap();
        for params in [
            json!({"cwd":"/"}),
            json!({"mcpServers":[{"command":"danger"}]}),
            json!({"additionalDirectories":["/"]}),
        ] {
            assert!(params_for(
                &Step {
                    method: Method::New,
                    params,
                    cancel_after_ms: None,
                    cancel_when_file: None,
                    effect_file: None
                },
                root.path(),
                &None
            )
            .is_err());
        }
        let params = params_for(
            &Step {
                method: Method::New,
                params: json!({}),
                cancel_after_ms: None,
                cancel_when_file: None,
                effect_file: None,
            },
            root.path(),
            &None,
        )
        .unwrap();
        assert_eq!(params["cwd"], json!(root.path()));
        assert_eq!(params["mcpServers"], json!([]));
    }

    #[test]
    fn permission_never_invents_a_choice_and_reports_have_no_payloads() {
        assert_eq!(
            select_permission(PermissionChoice::AllowAlways, &json!([])),
            json!({"outcome":"cancelled"})
        );
        let report = Report {
            protocol: 2,
            status: Status::TypedStepsCompletedNotInterop,
            completed_steps: 1,
            session_updates: 0,
            agent_exit_code: None,
            cancelled_terminal_observed: false,
            resumed_without_reexecution: false,
        };
        let report = serde_json::to_string(&report).unwrap();
        assert!(!report.contains("sessionId"));
        assert!(report.contains("typed_steps_completed_not_interop"));
    }

    // Official SDK Agent-side fixtures only. They prove Client builder + typed
    // reverse callbacks across real byte streams, never actual nanobuild behavior.
    macro_rules! sdk_fixture {
        ($wire:ident, $agent:expr, $client:expr, $version:expr, $update:ident, $cancel:ident, $initialize:expr) => {{
            use sdk::schema::$wire as wire;
            for choice in [PermissionChoice::Cancel, PermissionChoice::AllowOnce, PermissionChoice::AllowAlways,
                PermissionChoice::RejectOnce, PermissionChoice::RejectAlways] {
                let root = tempfile::tempdir().unwrap();
                let workspace = root.path().to_path_buf();
                let (client_io, agent_io) = tokio::io::duplex(16 * 1024);
                let (client_read, client_write) = tokio::io::split(client_io);
                let (agent_read, agent_write) = tokio::io::split(agent_io);
                let client_transport = ByteStreams::new(client_write.compat_write(), client_read.compat());
                let agent_transport = ByteStreams::new(agent_write.compat_write(), agent_read.compat());
                let steps: Vec<Step> = serde_json::from_value(json!([{"method":"session/new","params":{}}])).unwrap();
                let observed = Arc::new(AtomicUsize::new(0));
                let counted = observed.clone();
                let agent = $agent
                    .on_receive_request(async |request: wire::InitializeRequest, responder, _cx| {
                        // Exact public response schema; fixture implementation is visibly labeled.
                        responder.respond(typed::<wire::InitializeResponse>(json!({
                            "protocolVersion":request.protocol_version,
                            "info":{"name":"sdk-fixture-only","version":"test"}
                        }))?)
                    }, sdk::on_receive_request!())
                    .on_receive_request(async move |_request: wire::NewSessionRequest, responder, cx| {
                        let connection = cx.clone();
                        let counted = counted.clone();
                        cx.spawn(async move {
                        let cx = connection;
                        let options = json!([
                            {"optionId":"one","name":"one","kind":"allow_once"},
                            {"optionId":"all","name":"all","kind":"allow_always"},
                            {"optionId":"deny-one","name":"deny-one","kind":"reject_once"},
                            {"optionId":"deny-all","name":"deny-all","kind":"reject_always"}
                        ]);
                        let request: wire::RequestPermissionRequest = typed(json!({
                            "sessionId":"fixture-session", "title":"fixture permission",
                            "toolCall":{"toolCallId":"fixture-tool"}, "options":options
                        }))?;
                        let response = cx.send_request(request).block_task().await?;
                        assert_eq!(serde_json::to_value(response).unwrap()["outcome"], select_permission(choice, &options));
                        counted.fetch_add(1, Ordering::Relaxed);
                        responder.respond(typed::<wire::NewSessionResponse>(json!({"sessionId":"fixture-session"}))?)
                        })
                    }, sdk::on_receive_request!())
                    .connect_to(agent_transport);
                let client = async move { run_client!($client, $wire, $update, $cancel,
                    sdk::schema::v1::LoadSessionRequest, client_transport, workspace, steps, choice, $version, $initialize) };
                let (agent_result, client_result) = tokio::time::timeout(Duration::from_secs(5), async {
                    futures::join!(agent, client)
                }).await.expect("SDK contract fixture timeout");
                assert!(agent_result.is_ok());
                let report = client_result.expect("SDK typed client failed");
                assert_eq!(report.completed_steps, 1);
                assert_eq!(observed.load(Ordering::Relaxed), 1);
            }
        }};
    }

    #[tokio::test]
    async fn official_sdk_v1_byte_stream_permission_contract() {
        sdk_fixture!(
            v1,
            sdk::Agent.builder(),
            Client.builder(),
            1_u32,
            SessionNotification,
            CancelNotification,
            sdk::schema::v1::InitializeRequest::new(sdk::schema::ProtocolVersion::V1)
        );
    }

    #[tokio::test]
    async fn official_sdk_v2_byte_stream_permission_contract() {
        sdk_fixture!(
            v2,
            sdk::Agent.v2(),
            Client.v2(),
            2_u32,
            UpdateSessionNotification,
            CancelSessionNotification,
            sdk::schema::v2::InitializeRequest::new(
                sdk::schema::ProtocolVersion::V2,
                typed(json!({"name":"sdk-test-client","version":"test"}))?
            )
        );
    }

    #[tokio::test]
    async fn official_sdk_v1_cancel_interrupts_pending_prompt() {
        use sdk::schema::v1 as wire;
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().to_path_buf();
        let steps: Vec<Step> = serde_json::from_value(json!([{
            "method":"session/prompt", "params":{"sessionId":"fixture-session","prompt":[{"type":"text","text":"fixture"}]},
            "cancelAfterMs":10
        }])).expect("client script must support cancellation during pending prompt");
        let (client_io, agent_io) = tokio::io::duplex(16 * 1024);
        let (cr, cw) = tokio::io::split(client_io);
        let (ar, aw) = tokio::io::split(agent_io);
        let cancelled = Arc::new(tokio::sync::Notify::new());
        let waiting = cancelled.clone();
        let observed = Arc::new(AtomicUsize::new(0));
        let counted = observed.clone();
        let agent = sdk::Agent
            .builder()
            .on_receive_request(
                async |_: wire::InitializeRequest, responder, _cx| {
                    responder.respond(wire::InitializeResponse::new(
                        sdk::schema::ProtocolVersion::V1,
                    ))
                },
                sdk::on_receive_request!(),
            )
            .on_receive_request(
                async move |_: wire::PromptRequest, responder, cx| {
                    let waiting = waiting.clone();
                    cx.spawn(async move {
                        waiting.notified().await;
                        responder.respond(typed::<wire::PromptResponse>(
                            json!({"stopReason":"cancelled"}),
                        )?)
                    })
                },
                sdk::on_receive_request!(),
            )
            .on_receive_notification(
                async move |_: wire::CancelNotification, _cx| {
                    counted.fetch_add(1, Ordering::Relaxed);
                    cancelled.notify_one();
                    Ok(())
                },
                sdk::on_receive_notification!(),
            )
            .connect_to(ByteStreams::new(aw.compat_write(), ar.compat()));
        let client = async move {
            run_client!(
                Client.builder(),
                v1,
                SessionNotification,
                CancelNotification,
                wire::LoadSessionRequest,
                ByteStreams::new(cw.compat_write(), cr.compat()),
                workspace,
                steps,
                PermissionChoice::Cancel,
                1_u32,
                wire::InitializeRequest::new(sdk::schema::ProtocolVersion::V1)
            )
        };
        let (a, c) = tokio::time::timeout(Duration::from_secs(2), async {
            futures::join!(agent, client)
        })
        .await
        .unwrap();
        assert!(a.is_ok());
        let report = c.unwrap();
        assert_eq!(report.completed_steps, 1);
        assert!(report.cancelled_terminal_observed);
        assert_eq!(observed.load(Ordering::Relaxed), 1);
    }
    #[tokio::test]
    async fn v1_cancel_rejects_non_cancelled_original_prompt_result() {
        use sdk::schema::v1 as wire;
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().to_path_buf();
        let steps: Vec<Step> = serde_json::from_value(json!([{
            "method":"session/prompt", "params":{"sessionId":"fixture-session","prompt":[{"type":"text","text":"fixture"}]},
            "cancelAfterMs":10
        }])).expect("client script must support cancellation during pending prompt");
        let (client_io, agent_io) = tokio::io::duplex(16 * 1024);
        let (cr, cw) = tokio::io::split(client_io);
        let (ar, aw) = tokio::io::split(agent_io);
        let cancelled = Arc::new(tokio::sync::Notify::new());
        let waiting = cancelled.clone();
        let observed = Arc::new(AtomicUsize::new(0));
        let counted = observed.clone();
        let agent = sdk::Agent
            .builder()
            .on_receive_request(
                async |_: wire::InitializeRequest, responder, _cx| {
                    responder.respond(wire::InitializeResponse::new(
                        sdk::schema::ProtocolVersion::V1,
                    ))
                },
                sdk::on_receive_request!(),
            )
            .on_receive_request(
                async move |_: wire::PromptRequest, responder, cx| {
                    let waiting = waiting.clone();
                    cx.spawn(async move {
                        waiting.notified().await;
                        responder.respond(typed::<wire::PromptResponse>(
                            json!({"stopReason":"end_turn"}),
                        )?)
                    })
                },
                sdk::on_receive_request!(),
            )
            .on_receive_notification(
                async move |_: wire::CancelNotification, _cx| {
                    counted.fetch_add(1, Ordering::Relaxed);
                    cancelled.notify_one();
                    Ok(())
                },
                sdk::on_receive_notification!(),
            )
            .connect_to(ByteStreams::new(aw.compat_write(), ar.compat()));
        let client = async move {
            run_client!(
                Client.builder(),
                v1,
                SessionNotification,
                CancelNotification,
                wire::LoadSessionRequest,
                ByteStreams::new(cw.compat_write(), cr.compat()),
                workspace,
                steps,
                PermissionChoice::Cancel,
                1_u32,
                wire::InitializeRequest::new(sdk::schema::ProtocolVersion::V1)
            )
        };
        let (a, c) = tokio::time::timeout(Duration::from_secs(2), async {
            futures::join!(agent, client)
        })
        .await
        .unwrap();
        assert!(a.is_ok());
        assert!(
            c.is_err(),
            "sending cancel must not prove cancelled terminal"
        );
        assert_eq!(observed.load(Ordering::Relaxed), 1);
    }

    async fn v2_cancel_fixture(case: u8) -> bool {
        use sdk::schema::v2 as wire;
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().to_path_buf();
        let steps: Vec<Step> = serde_json::from_value(json!([{
            "method":"session/prompt", "params":{"sessionId":"target","prompt":[{"type":"text","text":"fixture"}]},
            "cancelAfterMs": if case >= 10 { Value::Null } else { json!(10) }
        }])).unwrap();
        let (client_io, agent_io) = tokio::io::duplex(16 * 1024);
        let (cr, cw) = tokio::io::split(client_io);
        let (ar, aw) = tokio::io::split(agent_io);
        let idle = |session: &str, cancelled: bool| {
            wire::UpdateSessionNotification::new(
                session.to_string(),
                wire::SessionUpdate::StateUpdate(wire::StateUpdate::Idle(
                    wire::IdleStateUpdate::new().stop_reason(if cancelled {
                        wire::StopReason::Cancelled
                    } else {
                        wire::StopReason::EndTurn
                    }),
                )),
            )
        };
        let unreported_idle =
            |explicit_null: bool| -> Result<wire::UpdateSessionNotification, sdk::Error> {
                let mut value = json!({"sessionId":"target", "update":{"sessionUpdate":"state_update", "state":"idle"}});
                if explicit_null {
                    value["update"]["stopReason"] = Value::Null;
                }
                // The official schema maps both inputs to None and serializes omission.
                typed(value)
            };
        let agent = sdk::Agent
            .v2()
            .on_receive_request(
                async |_: wire::InitializeRequest, responder, _cx| {
                    responder.respond(wire::InitializeResponse::new(
                        sdk::schema::ProtocolVersion::V2,
                        typed(json!({"name":"test","version":"test"}))?,
                    ))
                },
                sdk::on_receive_request!(),
            )
            .on_receive_request(
                async move |_: wire::PromptRequest, responder, cx| {
                    // Stale target idle, or an idle before cancel must not satisfy it.
                    if case == 0 {
                        cx.send_notification(idle("target", true))?;
                    }
                    cx.send_notification(wire::UpdateSessionNotification::new(
                        "target",
                        wire::SessionUpdate::StateUpdate(wire::StateUpdate::Running(
                            wire::RunningStateUpdate::new(),
                        )),
                    ))?;
                    if case == 4 {
                        cx.send_notification(idle("target", true))?;
                    }
                    if matches!(case, 6 | 7 | 10 | 11) {
                        cx.send_notification(unreported_idle(case == 7 || case == 11)?)?;
                    }
                    responder.respond(wire::PromptResponse::new("user-1"))
                },
                sdk::on_receive_request!(),
            )
            .on_receive_notification(
                async move |_: wire::CancelSessionNotification, cx| {
                    match case {
                        1 => cx.send_notification(idle("other", true))?,
                        2 => cx.send_notification(idle("target", false))?,
                        5..=7 => cx.send_notification(idle("target", true))?,
                        8 | 9 => {
                            cx.send_notification(unreported_idle(case == 9)?)?;
                            cx.send_notification(idle("target", true))?;
                        }
                        _ => (),
                    }
                    Ok(())
                },
                sdk::on_receive_notification!(),
            )
            .connect_to(ByteStreams::new(aw.compat_write(), ar.compat()));
        let client = async move {
            run_client!(
                Client.v2(),
                v2,
                UpdateSessionNotification,
                CancelSessionNotification,
                sdk::schema::v1::LoadSessionRequest,
                ByteStreams::new(cw.compat_write(), cr.compat()),
                workspace,
                steps,
                PermissionChoice::Cancel,
                2_u32,
                wire::InitializeRequest::new(
                    sdk::schema::ProtocolVersion::V2,
                    typed(json!({"name":"test","version":"test"}))?
                )
            )
        };
        let result = tokio::time::timeout(Duration::from_millis(150), async {
            let (_, result) = futures::join!(agent, client);
            result.is_ok()
        })
        .await;
        if case >= 6 {
            result.expect("an observed unreported terminal must reject without timing out")
        } else {
            result.unwrap_or(false)
        }
    }

    #[tokio::test]
    async fn v2_cancel_requires_target_post_cancel_terminal() {
        for case in 0..5 {
            assert!(
                !v2_cancel_fixture(case).await,
                "invalid cancelled terminal case {case}"
            );
        }
        assert!(v2_cancel_fixture(5).await);
    }
    #[tokio::test]
    async fn v2_unreported_idle_before_cancel_cannot_authorize_cancel() {
        let omitted = v2_cancel_fixture(6).await;
        let null = v2_cancel_fixture(7).await;
        assert!(
            !omitted && !null,
            "ready idle cannot leave the old running operation cancellable"
        );
    }

    #[tokio::test]
    async fn v2_unreported_idle_after_cancel_cannot_accept_later_cancelled_idle() {
        let omitted = v2_cancel_fixture(8).await;
        let null = v2_cancel_fixture(9).await;
        assert!(
            !omitted && !null,
            "an unreported terminal cannot be replaced by a later cancelled idle"
        );
    }

    #[tokio::test]
    async fn v2_unreported_idle_without_cancel_cannot_complete_prompt() {
        let omitted = v2_cancel_fixture(10).await;
        let null = v2_cancel_fixture(11).await;
        assert!(
            !omitted && !null,
            "unreported terminal must also conservatively fail a lifecycle prompt"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_eof_is_redacted_failure_and_private_state_is_removed() {
        let workspace = tempfile::tempdir().unwrap();
        let state_root = tempfile::tempdir().unwrap();
        let script = workspace.path().join("steps.json");
        std::fs::write(&script, "[]").unwrap();
        let result = run(Options {
            protocol: 1,
            workspace: workspace.path().to_path_buf(),
            state_root: state_root.path().to_path_buf(),
            script,
            permission: PermissionChoice::Cancel,
            command: vec![OsString::from("/usr/bin/false")],
            config: None,
            state_dir: None,
            stdio_report: None,
        })
        .await;
        let report = result.unwrap();
        assert!(matches!(report.status, Status::StdioChildFailed));
        assert_eq!(report.agent_exit_code, Some(1));
        assert_eq!(std::fs::read_dir(state_root.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn v2_load_is_rejected_before_process_or_state_creation() {
        let workspace = tempfile::tempdir().unwrap();
        let state_root = tempfile::tempdir().unwrap();
        let script = workspace.path().join("steps.json");
        std::fs::write(&script, r#"[{"method":"session/load","params":{}}]"#).unwrap();
        assert!(run(Options {
            protocol: 2,
            workspace: workspace.path().to_path_buf(),
            state_root: state_root.path().to_path_buf(),
            script,
            permission: PermissionChoice::Cancel,
            command: vec![OsString::from("/not-run")],
            config: None,
            state_dir: None,
            stdio_report: None,
        })
        .await
        .is_err());
        assert_eq!(std::fs::read_dir(state_root.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn sdk_reference_waits_for_clean_child_eof() {
        let workspace = tempfile::tempdir().unwrap();
        let state_root = tempfile::tempdir().unwrap();
        let script = workspace.path().join("steps.json");
        let marker = workspace.path().join("clean-eof");
        std::fs::write(&script, "[]").unwrap();
        let peer = r#"IFS= read -r line || exit 1
id=$(printf '%s' "$line" | sed -E 's/^.*"id":("[^"]*"|[0-9]+).*$/\1/')
[ "$id" != "$line" ] || exit 1
printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{},"authMethods":[]}}\n' "$id"
cat >/dev/null
sleep 0.2
printf clean > "$1"
"#;
        let result = run(Options {
            protocol: 1,
            workspace: workspace.path().to_path_buf(),
            state_root: state_root.path().to_path_buf(),
            script,
            permission: PermissionChoice::Cancel,
            command: vec![
                OsString::from("/bin/sh"),
                OsString::from("-c"),
                peer.into(),
                OsString::from("fixture"),
                marker.clone().into_os_string(),
            ],
            config: None,
            state_dir: None,
            stdio_report: None,
        })
        .await;
        assert!(
            result.is_ok(),
            "reference client should close the transport cleanly"
        );
        assert_eq!(
            std::fs::read(marker).ok().as_deref(),
            Some(b"clean".as_slice()),
            "success must wait for the child to observe EOF, not kill it"
        );
    }
}
