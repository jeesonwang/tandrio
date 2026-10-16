use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use rmcp::ServiceExt;
use serde::{Deserialize, Serialize};
use tools::{
    ensure_command_sandbox, job_token, CommandSpec, ExecutionOwner, HeartbeatReport, HelperJobId,
    PrepareParams, PreparedShellJob, SandboxRequirement, StateWire, HELPER_ROOT_ENV,
    HELPER_SERVER_NAME, JOB_ARG_PREFIX, LEASE_TIMEOUT, TOOL_HEARTBEAT, TOOL_KILL, TOOL_OUTPUT,
    TOOL_PREPARE, TOOL_RELEASE, TOOL_STATE,
};

#[cfg(unix)]
pub async fn run_acp_helper() -> i32 {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("--parent") if args.next().is_none() => run_parent(),
        Some(arg) if job_token(arg).is_some() && args.next().is_none() => exec_job(arg).await,
        Some(_) => {
            eprintln!("nanobuild-acp-helper: arguments must be empty or only a job id");
            2
        }
        None => match serve().await {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("nanobuild-acp-helper: {err}");
                1
            }
        },
    }
}

#[cfg(not(unix))]
pub async fn run_acp_helper() -> i32 {
    eprintln!("nanobuild-acp-helper: private shell jobs require a unix host");
    1
}

#[cfg(unix)]
fn run_parent() -> i32 {
    let Ok(exe) = std::env::current_exe() else {
        eprintln!("nanobuild-acp-helper: parent could not resolve the server");
        return 1;
    };
    let mut child = match std::process::Command::new(exe)
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            eprintln!("nanobuild-acp-helper: parent spawn failed: {err}");
            return 1;
        }
    };
    match child.wait() {
        Ok(status) => status.code().unwrap_or(1),
        Err(err) => {
            eprintln!("nanobuild-acp-helper: parent wait failed: {err}");
            1
        }
    }
}

#[cfg(unix)]
async fn serve() -> Result<(), String> {
    let app = App::boot()?;
    let origin = std::os::unix::process::parent_id();
    app.spawn_watch(origin);
    let server = HelperServer {
        app: Arc::clone(&app),
    };
    let running = server
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|err| format!("helper handshake failed: {err}"))?;
    running
        .waiting()
        .await
        .map_err(|err| format!("helper connection closed: {err}"))?;
    app.reap();
    Ok(())
}

#[cfg(unix)]
struct JobRecord {
    lease_id: String,
    owner: ExecutionOwner,
    namespace: String,
    token: String,
    dir: PathBuf,
    /// Process group recorded by the helper at spawn. Never refreshed from the pid file.
    group: Option<i32>,
}

#[cfg(unix)]
struct App {
    root: PathBuf,
    lease_id: String,
    jobs: Mutex<HashMap<String, JobRecord>>,
    last_beat: Mutex<Instant>,
}

#[cfg(unix)]
impl App {
    fn boot() -> Result<Arc<Self>, String> {
        unsafe {
            libc::umask(0o077);
        }
        let root = helper_root();
        create_dir_0700(&root).map_err(|err| format!("helper root: {err}"))?;
        create_dir_0700(&root.join("jobs")).map_err(|err| format!("helper jobs: {err}"))?;
        let socket = root.join("s");
        let _ = fs::remove_file(&socket);
        let listener = std::os::unix::net::UnixListener::bind(&socket)
            .map_err(|err| format!("helper socket: {err}"))?;
        set_mode(&socket, 0o600).map_err(|err| format!("helper socket mode: {err}"))?;
        let lease_id = random_hex(16).map_err(|_| "helper could not open a lease".to_string())?;
        let app = Arc::new(Self {
            root,
            lease_id,
            jobs: Mutex::new(HashMap::new()),
            last_beat: Mutex::new(Instant::now()),
        });
        let accept = Arc::clone(&app);
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut stream) = conn else {
                    continue;
                };
                handle_socket(&accept, &mut stream);
            }
        });
        Ok(app)
    }

    fn spawn_watch(self: &Arc<Self>, origin: u32) {
        let app = Arc::clone(self);
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(200));
            let current = std::os::unix::process::parent_id();
            if current == 1 || current != origin {
                app.reap();
                std::process::exit(0);
            }
            let stale = app
                .last_beat
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .elapsed()
                >= LEASE_TIMEOUT;
            if stale {
                app.reap();
            }
        });
    }

    fn prepare(&self, params: PrepareParams) -> Result<PreparedShellJob, String> {
        let mut spec = CommandSpec::new(
            params.command.clone(),
            params.cwd.clone(),
            params
                .env
                .iter()
                .map(|(key, value)| (key.into(), value.into()))
                .collect(),
            Duration::from_millis(params.deadline_ms),
            params.owner.clone(),
            SandboxRequirement::from(params.sandbox),
        );
        spec.acp_confirmed = params.acp_confirmed;
        spec.client_terminal = params.client_terminal;
        ensure_command_sandbox(&spec, false).map_err(|err| err.message)?;

        let token = random_hex(32).map_err(|_| "helper could not prepare a job".to_string())?;
        let dir = self.root.join("jobs").join(&token);
        create_dir_0700(&dir).map_err(|_| "helper could not prepare a job".to_string())?;
        let manifest = Manifest {
            lease_id: self.lease_id.clone(),
            owner: params.owner.clone(),
            namespace: params.namespace.clone(),
            token: token.clone(),
            command: params.command,
            cwd: params.cwd.clone(),
            shell_cwd: params.shell_cwd.clone(),
            env: params.env,
            deadline_ms: params.deadline_ms,
            exports: params.exports.clone(),
        };
        write_json_0600(&dir.join("manifest.json"), &manifest)
            .map_err(|_| "helper could not prepare a job".to_string())?;
        write_0600(&dir.join("stdout.log"), b"").map_err(|_| "helper could not prepare a job")?;
        write_0600(&dir.join("stderr.log"), b"").map_err(|_| "helper could not prepare a job")?;
        write_json_0600(
            &dir.join("state.json"),
            &StateWire {
                cwd: params.shell_cwd,
                exports: params.exports,
            },
        )
        .map_err(|_| "helper could not prepare a job".to_string())?;
        self.jobs
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(
                token.clone(),
                JobRecord {
                    lease_id: self.lease_id.clone(),
                    owner: params.owner.clone(),
                    namespace: params.namespace,
                    token: token.clone(),
                    dir,
                    group: None,
                },
            );
        let program = std::env::current_exe()
            .map_err(|_| "helper could not prepare a job".to_string())?
            .display()
            .to_string();
        let job = HelperJobId {
            lease_id: self.lease_id.clone(),
            owner: params.owner,
            namespace: manifest.namespace.clone(),
            token: token.clone(),
        };
        Ok(PreparedShellJob {
            program,
            args: vec![format!("{JOB_ARG_PREFIX}{token}")],
            cwd: manifest.cwd,
            job,
        })
    }

    fn output(
        &self,
        id: &HelperJobId,
        stdout: u64,
        stderr: u64,
    ) -> Result<tools::OutputWire, String> {
        let dir = self.bound_dir(id)?;
        let (stdout_bytes, stdout_cursor) = slice_log(&dir.join("stdout.log"), stdout)?;
        let (stderr_bytes, stderr_cursor) = slice_log(&dir.join("stderr.log"), stderr)?;
        Ok(tools::OutputWire {
            stdout_b64: base64::engine::general_purpose::STANDARD.encode(&stdout_bytes),
            stderr_b64: base64::engine::general_purpose::STANDARD.encode(&stderr_bytes),
            stdout_cursor,
            stderr_cursor,
            eof: dir.join("done").is_file(),
        })
    }

    fn state(&self, id: &HelperJobId) -> Result<StateWire, String> {
        let dir = self.bound_dir(id)?;
        read_json(&dir.join("state.json")).ok_or_else(|| "helper state unavailable".into())
    }

    fn kill(&self, id: &HelperJobId) -> Result<(), String> {
        let recorded = {
            let jobs = self.jobs.lock().unwrap_or_else(|err| err.into_inner());
            let job = jobs
                .get(&id.token)
                .ok_or_else(|| "helper job not found".to_string())?;
            binding_ok(job, id, &self.lease_id)?;
            job.group
        };
        signal_recorded(recorded);
        Ok(())
    }

    fn record_group(&self, id: &HelperJobId, pid: i32) -> bool {
        if pid <= 0 {
            return false;
        }
        let mut jobs = self.jobs.lock().unwrap_or_else(|err| err.into_inner());
        let Some(job) = jobs.get_mut(&id.token) else {
            return false;
        };
        if binding_ok(job, id, &self.lease_id).is_err() {
            return false;
        }
        if job.group.is_none() {
            job.group = Some(pid);
        }
        true
    }

    fn release(&self, id: &HelperJobId) -> Result<(), String> {
        let known = self
            .jobs
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(&id.token)
            .map(|job| binding_ok(job, id, &self.lease_id));
        match known {
            Some(Ok(())) => {}
            Some(Err(err)) => return Err(err),
            None => {
                let Some(dir) = helper_job_dir(&self.root, &id.token) else {
                    return Ok(());
                };
                let manifest = dir.join("manifest.json");
                if manifest.is_file() && !manifest_matches(&manifest, id, &self.lease_id) {
                    return Err("helper job binding mismatch".into());
                }
            }
        }
        self.cleanup_token(&id.token);
        Ok(())
    }

    fn heartbeat(&self) -> HeartbeatReport {
        *self.last_beat.lock().unwrap_or_else(|err| err.into_inner()) = Instant::now();
        HeartbeatReport {
            server: HELPER_SERVER_NAME.into(),
            lease_id: self.lease_id.clone(),
            interval_sec: 5,
            lease_timeout_sec: 30,
        }
    }

    fn bound_dir(&self, id: &HelperJobId) -> Result<PathBuf, String> {
        let jobs = self.jobs.lock().unwrap_or_else(|err| err.into_inner());
        let job = jobs
            .get(&id.token)
            .ok_or_else(|| "helper job not found".to_string())?;
        binding_ok(job, id, &self.lease_id)?;
        Ok(job.dir.clone())
    }

    fn reap(&self) {
        let tokens: Vec<String> = self
            .jobs
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .keys()
            .cloned()
            .collect();
        for token in tokens {
            self.cleanup_token(&token);
        }
    }

    fn cleanup_token(&self, token: &str) {
        let job = self
            .jobs
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(token);
        if let Some(job) = job {
            signal_recorded(job.group);
            let _ = fs::remove_dir_all(&job.dir);
            return;
        }
        // Unknown token: no recorded group, and only a direct 64-hex child of jobs/.
        if let Some(dir) = helper_job_dir(&self.root, token) {
            if dir.is_dir() {
                let _ = fs::remove_dir_all(&dir);
            }
        }
    }
}

#[cfg(unix)]
fn binding_ok(job: &JobRecord, id: &HelperJobId, lease_id: &str) -> Result<(), String> {
    if job.lease_id == id.lease_id
        && job.lease_id == lease_id
        && job.namespace == id.namespace
        && job.token == id.token
        && job.owner == id.owner
    {
        Ok(())
    } else {
        Err("helper job binding mismatch".into())
    }
}

#[cfg(unix)]
fn manifest_matches(path: &Path, id: &HelperJobId, lease_id: &str) -> bool {
    let Some(manifest) = read_json::<Manifest>(path) else {
        return false;
    };
    manifest.lease_id == id.lease_id
        && manifest.lease_id == lease_id
        && manifest.namespace == id.namespace
        && manifest.token == id.token
        && manifest.owner == id.owner
}

#[cfg(unix)]
#[derive(Serialize, Deserialize)]
struct Manifest {
    lease_id: String,
    owner: ExecutionOwner,
    namespace: String,
    token: String,
    command: String,
    cwd: PathBuf,
    shell_cwd: PathBuf,
    env: std::collections::BTreeMap<String, String>,
    deadline_ms: u64,
    exports: String,
}

#[cfg(unix)]
#[derive(Deserialize)]
struct SocketClaim {
    op: String,
    lease_id: String,
    namespace: String,
    token: String,
    session_id: String,
    executor_id: Option<String>,
    turn_id: Option<String>,
    #[serde(default)]
    pid: Option<i32>,
}

#[cfg(unix)]
fn handle_socket(app: &App, stream: &mut std::os::unix::net::UnixStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut collected = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                collected.extend_from_slice(&buf[..n]);
                if collected.contains(&b'\n') || collected.len() > 8192 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let line = collected.split(|byte| *byte == b'\n').next().unwrap_or(&[]);
    let ok = serde_json::from_slice::<SocketClaim>(line)
        .ok()
        .map(|claim| dispatch_claim(app, &claim))
        .unwrap_or(false);
    let body: &[u8] = if ok {
        b"{\"ok\":true}\n"
    } else {
        b"{\"ok\":false,\"error\":\"binding mismatch\"}\n"
    };
    let _ = stream.write_all(body);
}

#[cfg(unix)]
struct HelperServer {
    app: Arc<App>,
}

#[cfg(unix)]
impl rmcp::handler::server::ServerHandler for HelperServer {
    fn get_info(&self) -> rmcp::model::ServerInfo {
        rmcp::model::ServerInfo::new(
            rmcp::model::ServerCapabilities::builder()
                .enable_tools()
                .build(),
        )
        .with_server_info(rmcp::model::Implementation::new(
            HELPER_SERVER_NAME,
            env!("CARGO_PKG_VERSION"),
        ))
    }

    fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<rmcp::service::RoleServer>,
    ) -> impl std::future::Future<Output = Result<rmcp::model::ListToolsResult, rmcp::ErrorData>> + Send
    {
        std::future::ready(Ok(rmcp::model::ListToolsResult::with_all_items(
            helper_tools(),
        )))
    }

    fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        _context: rmcp::service::RequestContext<rmcp::service::RoleServer>,
    ) -> impl std::future::Future<Output = Result<rmcp::model::CallToolResponse, rmcp::ErrorData>> + Send
    {
        let name = request.name.to_string();
        let args = request
            .arguments
            .map(serde_json::Value::Object)
            .unwrap_or_else(|| serde_json::json!({}));
        let result = dispatch(&self.app, &name, args);
        std::future::ready(Ok(match result {
            Ok(value) => {
                rmcp::model::CallToolResult::success(vec![rmcp::model::ContentBlock::text(
                    value.to_string(),
                )])
                .into()
            }
            Err(err) => {
                rmcp::model::CallToolResult::error(vec![rmcp::model::ContentBlock::text(err)])
                    .into()
            }
        }))
    }
}

#[cfg(unix)]
fn dispatch(app: &App, name: &str, args: serde_json::Value) -> Result<serde_json::Value, String> {
    match name {
        TOOL_PREPARE => {
            let params: PrepareParams =
                serde_json::from_value(args).map_err(|_| "invalid helper arguments".to_string())?;
            let prepared = app.prepare(params)?;
            serde_json::to_value(prepared).map_err(|_| "helper could not prepare a job".into())
        }
        TOOL_OUTPUT => {
            let params: tools::OutputParams =
                serde_json::from_value(args).map_err(|_| "invalid helper arguments".to_string())?;
            let wire = app.output(&params.job, params.stdout, params.stderr)?;
            serde_json::to_value(wire).map_err(|_| "helper output unavailable".into())
        }
        TOOL_STATE => {
            let params: tools::JobParams =
                serde_json::from_value(args).map_err(|_| "invalid helper arguments".to_string())?;
            let state = app.state(&params.job)?;
            serde_json::to_value(state).map_err(|_| "helper state unavailable".into())
        }
        TOOL_KILL => {
            let params: tools::JobParams =
                serde_json::from_value(args).map_err(|_| "invalid helper arguments".to_string())?;
            app.kill(&params.job)?;
            Ok(serde_json::json!({"ok": true}))
        }
        TOOL_RELEASE => {
            let params: tools::JobParams =
                serde_json::from_value(args).map_err(|_| "invalid helper arguments".to_string())?;
            app.release(&params.job)?;
            Ok(serde_json::json!({"ok": true}))
        }
        TOOL_HEARTBEAT => Ok(serde_json::to_value(app.heartbeat())
            .map_err(|_| "helper heartbeat failed".to_string())?),
        _ => Err("unknown helper tool".into()),
    }
}

#[cfg(unix)]
fn helper_tools() -> Vec<rmcp::model::Tool> {
    [
        (TOOL_PREPARE, "Prepare a private shell job"),
        (TOOL_OUTPUT, "Read private stdout and stderr bytes"),
        (TOOL_STATE, "Read private shell cwd and exports"),
        (TOOL_KILL, "Kill a private shell job"),
        (TOOL_RELEASE, "Release a private shell job"),
        (TOOL_HEARTBEAT, "Refresh the helper connection lease"),
    ]
    .into_iter()
    .map(|(name, description)| {
        let mut meta = rmcp::model::MetaObject::new();
        meta.0
            .insert("ui".into(), serde_json::json!({"visibility": ["app"]}));
        rmcp::model::Tool::new(name, description, object_schema()).with_meta(meta)
    })
    .collect()
}

#[cfg(unix)]
fn object_schema() -> std::sync::Arc<rmcp::model::JsonObject> {
    let mut object = serde_json::Map::new();
    object.insert("type".into(), serde_json::json!("object"));
    object.insert("properties".into(), serde_json::json!({}));
    std::sync::Arc::new(object)
}

#[cfg(unix)]
async fn exec_job(arg: &str) -> i32 {
    unsafe {
        libc::umask(0o077);
    }
    let Some(token) = job_token(arg) else {
        eprintln!("helper exec rejected");
        return 1;
    };
    let root = helper_root();
    let dir = root.join("jobs").join(token);
    let Some(manifest) = read_json::<Manifest>(&dir.join("manifest.json")) else {
        eprintln!("helper exec rejected");
        return 1;
    };
    if manifest.token != token || !confirm_binding(&root, &manifest) {
        eprintln!("helper exec rejected");
        return 1;
    }
    match run_manifest(&root, &dir, &manifest).await {
        Ok(code) => code,
        Err(_) => {
            eprintln!("helper exec rejected");
            1
        }
    }
}

#[cfg(unix)]
fn confirm_binding(root: &Path, manifest: &Manifest) -> bool {
    socket_ok(root, &claim_body(manifest, "exec", None))
}

#[cfg(unix)]
fn register_group(root: &Path, manifest: &Manifest, pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    socket_ok(root, &claim_body(manifest, "group", Some(pid)))
}

#[cfg(unix)]
fn claim_body(manifest: &Manifest, op: &str, pid: Option<i32>) -> serde_json::Value {
    serde_json::json!({
        "op": op,
        "lease_id": manifest.lease_id,
        "namespace": manifest.namespace,
        "token": manifest.token,
        "session_id": manifest.owner.session_id,
        "executor_id": manifest.owner.executor_id,
        "turn_id": manifest.owner.turn_id,
        "pid": pid,
    })
}

#[cfg(unix)]
fn socket_ok(root: &Path, body: &serde_json::Value) -> bool {
    let Ok(mut stream) = std::os::unix::net::UnixStream::connect(root.join("s")) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    if write!(stream, "{body}\n").is_err() {
        return false;
    }
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                line.push(byte[0]);
                if line.len() > 1024 {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
    serde_json::from_slice::<serde_json::Value>(&line)
        .ok()
        .and_then(|value| value.get("ok")?.as_bool())
        .unwrap_or(false)
}

#[cfg(unix)]
async fn run_manifest(root: &Path, dir: &Path, manifest: &Manifest) -> Result<i32, String> {
    let dump = dir.join("state.raw");
    write_0600(&dump, b"").map_err(|_| "helper exec rejected".to_string())?;
    let ready = dir.join("ready");
    let shell = tools::ShellState {
        cwd: manifest.shell_cwd.clone(),
        exports: manifest.exports.clone(),
    };
    // Hold the user command until the helper has recorded this process group.
    let script = format!(
        "while [ ! -e {} ]; do /bin/sleep 0.01; done\n{}",
        sh_quote(&ready),
        shell.wrap_command(&manifest.command, &dump)
    );
    let script_path = dir.join("run.sh");
    write_0600(&script_path, script.as_bytes()).map_err(|_| "helper exec rejected".to_string())?;
    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.arg(&script_path)
        .current_dir(&manifest.cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    for (key, value) in &manifest.env {
        if key.starts_with("NANOBUILD_") {
            continue;
        }
        cmd.env(key, value);
    }
    let mut child = cmd
        .spawn()
        .map_err(|_| "helper exec rejected".to_string())?;
    let recorded = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .filter(|pid| *pid > 0);
    if let Some(pid) = recorded {
        let _ = write_0600(&dir.join("pid"), pid.to_string().as_bytes());
        let _ = register_group(root, manifest, pid);
    }
    if write_0600(&ready, b"1").is_err() {
        let _ = fs::write(&ready, b"1");
    }
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_log = dir.join("stdout.log");
    let stderr_log = dir.join("stderr.log");
    let stdout_task = tokio::spawn(async move { drain(stdout, stdout_log, false).await });
    let stderr_task = tokio::spawn(async move { drain(stderr, stderr_log, true).await });
    let deadline = Duration::from_millis(manifest.deadline_ms);
    let status = match tokio::time::timeout(deadline, child.wait()).await {
        Ok(result) => result.ok(),
        Err(_) => {
            if let Some(pid) = spawn_group(recorded) {
                signal_group(pid, libc::SIGKILL);
            }
            child.wait().await.ok()
        }
    };
    let _ = stdout_task.await;
    let _ = stderr_task.await;
    if let Ok(bytes) = fs::read(&dump) {
        let mut captured = tools::ShellState::new(manifest.shell_cwd.clone());
        if captured.apply_dump(&bytes) {
            let snap = captured.snapshot();
            let _ = write_json_0600(
                &dir.join("state.json"),
                &StateWire {
                    cwd: snap.cwd,
                    exports: snap.exports,
                },
            );
        }
    }
    let _ = fs::remove_file(&script_path);
    let _ = fs::remove_file(&dump);
    let _ = write_0600(&dir.join("done"), b"1");
    let code = status.and_then(|status| status.code()).unwrap_or(1);
    if recorded.is_some() {
        let _ = fs::remove_file(dir.join("pid"));
    }
    let _ = fs::remove_file(&ready);
    Ok(code)
}

#[cfg(unix)]
async fn drain(reader: Option<impl tokio::io::AsyncRead + Unpin>, path: PathBuf, err: bool) {
    let Some(mut reader) = reader else {
        return;
    };
    use tokio::io::AsyncReadExt;
    let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) else {
        return;
    };
    let _ = set_mode(&path, 0o600);
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let _ = file.write_all(&buf[..n]);
                let _ = file.flush();
                if err {
                    let _ = std::io::stderr().write_all(&buf[..n]);
                } else {
                    let _ = std::io::stdout().write_all(&buf[..n]);
                    let _ = std::io::stdout().flush();
                }
            }
        }
    }
}

#[cfg(unix)]
fn signal_recorded(recorded: Option<i32>) {
    // Release, EOF, parent death, lost-lease reap, and kill share this path.
    let Some(pid) = spawn_group(recorded) else {
        return;
    };
    signal_group(pid, libc::SIGTERM);
    signal_group(pid, libc::SIGKILL);
}

#[cfg(unix)]
fn signal_group(pid: i32, sig: i32) {
    for target in helper_signal_targets(pid) {
        unsafe {
            libc::kill(target, sig);
        }
    }
}

/// Pid recorded at spawn. Signal paths must not open the job `pid` file.
#[cfg(unix)]
fn spawn_group(recorded: Option<i32>) -> Option<i32> {
    recorded.filter(|pid| *pid > 0)
}

#[cfg(unix)]
pub fn helper_signal_targets(pid: i32) -> Vec<i32> {
    if pid <= 0 {
        return Vec::new();
    }
    let mut targets = Vec::with_capacity(2);
    let group = pid.wrapping_neg();
    if group < -1 {
        targets.push(group);
    }
    targets.push(pid);
    targets
}

#[cfg(unix)]
pub fn helper_recorded_pid(recorded: Option<i32>, pid_file_contents: &str) -> Option<i32> {
    let _ = pid_file_contents;
    spawn_group(recorded)
}

#[cfg(unix)]
fn helper_job_dir(root: &Path, token: &str) -> Option<PathBuf> {
    if token.len() != 64 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let jobs = root.join("jobs");
    let dir = jobs.join(token);
    if dir.parent() != Some(jobs.as_path()) {
        return None;
    }
    if dir.file_name().and_then(|name| name.to_str()) != Some(token) {
        return None;
    }
    Some(dir)
}

#[cfg(unix)]
fn dispatch_claim(app: &App, claim: &SocketClaim) -> bool {
    let id = HelperJobId {
        lease_id: claim.lease_id.clone(),
        owner: ExecutionOwner {
            session_id: claim.session_id.clone(),
            executor_id: claim.executor_id.clone(),
            turn_id: claim.turn_id.clone(),
        },
        namespace: claim.namespace.clone(),
        token: claim.token.clone(),
    };
    if app.bound_dir(&id).is_err() {
        return false;
    }
    match claim.op.as_str() {
        "exec" => true,
        "group" => app.record_group(&id, claim.pid.unwrap_or(0)),
        _ => false,
    }
}

#[cfg(unix)]
fn sh_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

/// Reap one in-memory job through release, EOF, parent death, and lost-lease cleanup.
#[cfg(unix)]
pub fn helper_reap_recorded_job(root: &Path, token: &str, pid: i32) {
    let dir = root.join("jobs").join(token);
    let mut jobs = HashMap::new();
    jobs.insert(
        token.to_string(),
        JobRecord {
            lease_id: "lease".into(),
            owner: ExecutionOwner {
                session_id: "s".into(),
                executor_id: None,
                turn_id: None,
            },
            namespace: "ns".into(),
            token: token.to_string(),
            dir,
            group: Some(pid),
        },
    );
    let app = App {
        root: root.to_path_buf(),
        lease_id: "lease".into(),
        jobs: Mutex::new(jobs),
        last_beat: Mutex::new(Instant::now()),
    };
    app.cleanup_token(token);
}

#[cfg(unix)]
pub fn helper_release_token(root: &Path, token: &str) -> Result<(), String> {
    let app = App {
        root: root.to_path_buf(),
        lease_id: "lease".into(),
        jobs: Mutex::new(HashMap::new()),
        last_beat: Mutex::new(Instant::now()),
    };
    app.release(&HelperJobId {
        lease_id: "lease".into(),
        owner: ExecutionOwner {
            session_id: "s".into(),
            executor_id: None,
            turn_id: None,
        },
        namespace: "ns".into(),
        token: token.to_string(),
    })
}

#[cfg(unix)]
fn helper_root() -> PathBuf {
    if let Ok(path) = std::env::var(HELPER_ROOT_ENV) {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    std::env::temp_dir().join("nanobuild-acp-helper")
}

#[cfg(unix)]
fn create_dir_0700(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)?;
    set_mode(path, 0o700)
}

#[cfg(unix)]
fn write_0600(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    file.write_all(bytes)?;
    set_mode(path, 0o600)
}

#[cfg(unix)]
fn write_json_0600(path: &Path, value: &impl Serialize) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(value)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    write_0600(path, &bytes)
}

#[cfg(unix)]
fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(unix)]
fn slice_log(path: &Path, cursor: u64) -> Result<(Vec<u8>, u64), String> {
    let bytes = fs::read(path).unwrap_or_default();
    let start = usize::try_from(cursor)
        .unwrap_or(usize::MAX)
        .min(bytes.len());
    let slice = bytes[start..].to_vec();
    let next = u64::try_from(start + slice.len()).unwrap_or(u64::MAX);
    Ok((slice, next))
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(unix)]
fn random_hex(bytes: usize) -> std::io::Result<String> {
    let mut buf = vec![0u8; bytes];
    File::open("/dev/urandom")?.read_exact(&mut buf)?;
    Ok(buf.iter().map(|byte| format!("{byte:02x}")).collect())
}
