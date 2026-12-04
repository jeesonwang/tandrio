use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use rmcp::ServiceExt;
use serde::{Deserialize, Serialize};
use tools::{
    ensure_command_sandbox, job_token, BackendError, BackendErrorKind, CommandSpec, ExecutionOwner,
    HeartbeatReport, HelperExit, HelperJobId, HelperJobStatus, PrepareParams, PreparedShellJob,
    SandboxRequirement, StateWire, HELPER_ROOT_ENV, HELPER_SERVER_NAME, JOB_ARG_PREFIX,
    LEASE_TIMEOUT, TOOL_HEARTBEAT, TOOL_KILL, TOOL_OUTPUT, TOOL_PREPARE, TOOL_RELEASE, TOOL_START,
    TOOL_STATE, TOOL_STATUS,
};

#[cfg(unix)]
pub async fn run_acp_helper() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() == 1 && args[0] == "--parent" {
        return run_parent();
    }
    if args.len() == 1 && job_token(&args[0]).is_some() {
        return exec_job(&args[0]).await;
    }
    let mut roots = Vec::new();
    let mut pairs = args.chunks_exact(2);
    for pair in &mut pairs {
        if pair[0] != "--workspace-root" || !Path::new(&pair[1]).is_absolute() {
            eprintln!("tandrio-acp-helper: invalid workspace root arguments");
            return 2;
        }
        roots.push(PathBuf::from(&pair[1]));
    }
    if !pairs.remainder().is_empty() {
        eprintln!("tandrio-acp-helper: invalid workspace root arguments");
        return 2;
    }
    match serve(roots).await {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("tandrio-acp-helper: {err}");
            1
        }
    }
}

#[cfg(not(unix))]
pub async fn run_acp_helper() -> i32 {
    eprintln!("tandrio-acp-helper: private shell jobs require a unix host");
    1
}

#[cfg(unix)]
fn run_parent() -> i32 {
    let Ok(exe) = std::env::current_exe() else {
        eprintln!("tandrio-acp-helper: parent could not resolve the server");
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
            eprintln!("tandrio-acp-helper: parent spawn failed: {err}");
            return 1;
        }
    };
    match child.wait() {
        Ok(status) => status.code().unwrap_or(1),
        Err(err) => {
            eprintln!("tandrio-acp-helper: parent wait failed: {err}");
            1
        }
    }
}

#[cfg(unix)]
async fn serve(roots: Vec<PathBuf>) -> Result<(), String> {
    let app = App::boot(roots)?;
    let origin = std::os::unix::process::parent_id();
    app.spawn_watch(origin);
    let server = HelperServer {
        app: Arc::clone(&app),
    };
    let running = server
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|err| format!("helper handshake failed: {err}"))?;
    let wait_result = running
        .waiting()
        .await
        .map_err(|err| format!("helper connection closed: {err}"));
    let cleanup = Arc::clone(&app);
    let confirmed =
        tokio::task::spawn_blocking(move || cleanup.reap_until(Duration::from_secs(30)))
            .await
            .map_err(|_| "helper cleanup supervisor unavailable".to_string())?;
    wait_result?;
    if !confirmed {
        return Err("helper cleanup unconfirmed".into());
    }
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
    execution: ExecutionState,
    execution_attempt: Option<String>,
    owned_runner: bool,
    runner_exited: bool,
    kill_requested: bool,
}

#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum ExecutionState {
    Prepared,
    Starting,
    Running,
    Settled,
}

const MAX_HELPER_JOBS: usize = 16;

#[cfg(unix)]
struct App {
    root: PathBuf,
    trusted_roots: Vec<PathBuf>,
    trusted_root_identities: Vec<TrustedRootIdentity>,
    lease_id: String,
    jobs: Mutex<HashMap<String, JobRecord>>,
    last_beat: Mutex<Instant>,
}

// Locally generated failures carry only fixed text and no operation state.
// External failures retain their already-owned allocation and every internal flag.
#[cfg(unix)]
#[derive(Debug)]
enum HelperBackendError {
    Plain {
        kind: BackendErrorKind,
        #[cfg(any(test, feature = "test-support"))]
        message: &'static str,
    },
    Existing(Box<BackendError>),
}

#[cfg(unix)]
impl HelperBackendError {
    fn plain(kind: BackendErrorKind, _message: &'static str) -> Self {
        Self::Plain {
            kind,
            #[cfg(any(test, feature = "test-support"))]
            message: _message,
        }
    }

    fn denied(message: &'static str) -> Self {
        Self::plain(BackendErrorKind::Denied, message)
    }

    fn not_found(message: &'static str) -> Self {
        Self::plain(BackendErrorKind::NotFound, message)
    }

    fn io(message: &'static str) -> Self {
        Self::plain(BackendErrorKind::Io, message)
    }

    fn unsupported(message: &'static str) -> Self {
        Self::plain(BackendErrorKind::Unsupported, message)
    }

    fn kind(&self) -> BackendErrorKind {
        match self {
            Self::Plain { kind, .. } => *kind,
            Self::Existing(error) => error.kind(),
        }
    }

    #[cfg(all(unix, any(test, feature = "test-support")))]
    fn into_message(self) -> String {
        match self {
            Self::Plain { message, .. } => message.into(),
            Self::Existing(error) => error.message,
        }
    }
}

#[cfg(unix)]
impl From<Box<BackendError>> for HelperBackendError {
    fn from(error: Box<BackendError>) -> Self {
        Self::Existing(error)
    }
}

#[cfg(unix)]
#[derive(Debug)]
enum HelperFailure {
    Backend(HelperBackendError),
    CleanupUnconfirmed,
}
#[cfg(unix)]
impl From<HelperBackendError> for HelperFailure {
    fn from(error: HelperBackendError) -> Self {
        Self::Backend(error)
    }
}

#[cfg(unix)]
struct PreparedDir<'a> {
    app: &'a App,
    token: Option<String>,
}
#[cfg(unix)]
impl Drop for PreparedDir<'_> {
    fn drop(&mut self) {
        if let Some(token) = &self.token {
            if self.app.cleanup_token(token).is_err() {
                eprintln!("helper failed preparation cleanup unconfirmed; retaining lease record");
            }
        }
    }
}

#[cfg(unix)]
impl App {
    fn boot(roots: Vec<PathBuf>) -> Result<Arc<Self>, String> {
        let mut trusted_roots = Vec::new();
        let mut trusted_root_identities = Vec::new();
        for root in roots {
            if !root.is_absolute() {
                return Err("helper workspace root must be absolute".into());
            }
            let root = fs::canonicalize(root)
                .map_err(|_| "helper workspace root unavailable".to_string())?;
            if !trusted_roots.contains(&root) {
                trusted_root_identities.push(
                    trusted_root_identity(&root)
                        .map_err(|_| "helper workspace root unavailable".to_string())?,
                );
                trusted_roots.push(root);
            }
        }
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
            trusted_roots,
            trusted_root_identities,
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
                let confirmed = app.reap_until(Duration::from_secs(30));
                std::process::exit(if confirmed { 0 } else { 1 });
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

    fn prepare(&self, params: PrepareParams) -> Result<PreparedShellJob, HelperBackendError> {
        self.prepare_with(params, |_| {})
    }

    // Private fault gate: tests alter a real filesystem boundary, never its result.
    fn prepare_with(
        &self,
        params: PrepareParams,
        after_manifest: impl FnOnce(&Path),
    ) -> Result<PreparedShellJob, HelperBackendError> {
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
        ensure_command_sandbox(&spec, false)?;
        if !cwd_in_roots(&params.cwd, &self.trusted_roots)
            || !cwd_in_roots(&params.shell_cwd, &self.trusted_roots)
        {
            return Err(HelperBackendError::denied(
                "helper execution cwd is outside trusted roots",
            ));
        }

        let token =
            random_hex(32).map_err(|_| HelperBackendError::io("helper could not prepare a job"))?;
        let dir = self.root.join("jobs").join(&token);
        let mut jobs = self.jobs.lock().unwrap_or_else(|err| err.into_inner());
        if jobs.len() >= MAX_HELPER_JOBS {
            return Err(HelperBackendError::io("helper job limit reached"));
        }
        fs::create_dir(&dir)
            .map_err(|_| HelperBackendError::io("helper could not prepare a job"))?;
        // Reserve before writing secrets. The RAII guard removes this record only
        // after actual filesystem cleanup; failures stay owned for lease/EOF retry.
        jobs.insert(
            token.clone(),
            JobRecord {
                lease_id: self.lease_id.clone(),
                owner: params.owner.clone(),
                namespace: params.namespace.clone(),
                token: token.clone(),
                dir: dir.clone(),
                group: None,
                execution: ExecutionState::Prepared,
                execution_attempt: None,
                owned_runner: false,
                runner_exited: false,
                kill_requested: false,
            },
        );
        drop(jobs);
        let mut private_dir = PreparedDir {
            app: self,
            token: Some(token.clone()),
        };
        set_mode(&dir, 0o700)
            .map_err(|_| HelperBackendError::io("helper could not prepare a job"))?;
        let manifest = Manifest {
            lease_id: self.lease_id.clone(),
            owner: params.owner.clone(),
            namespace: params.namespace.clone(),
            token: token.clone(),
            command: params.command,
            cwd: params.cwd.clone(),
            shell_cwd: params.shell_cwd.clone(),
            trusted_roots: self.trusted_roots.clone(),
            trusted_root_identities: self.trusted_root_identities.clone(),
            env: params.env,
            deadline_ms: params.deadline_ms,
            exports: params.exports.clone(),
            execution_attempt: String::new(),
        };
        write_json_0600(&dir.join("manifest.json"), &manifest)
            .map_err(|_| HelperBackendError::io("helper could not prepare a job"))?;
        after_manifest(&dir);
        write_0600(&dir.join("stdout.log"), b"")
            .map_err(|_| HelperBackendError::io("helper could not prepare a job"))?;
        write_0600(&dir.join("stderr.log"), b"")
            .map_err(|_| HelperBackendError::io("helper could not prepare a job"))?;
        write_json_0600(
            &dir.join("state.json"),
            &StateWire {
                cwd: params.shell_cwd,
                exports: params.exports,
            },
        )
        .map_err(|_| HelperBackendError::io("helper could not prepare a job"))?;
        let program = std::env::current_exe()
            .map_err(|_| HelperBackendError::io("helper could not prepare a job"))?
            .display()
            .to_string();
        private_dir.token = None;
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
    ) -> Result<tools::OutputWire, HelperBackendError> {
        let dir = self.bound_dir(id)?;
        // Observe completion before capturing high-water marks, so a concurrent
        // final append cannot turn a stale length into a false drained EOF.
        let completed = dir.join("done").is_file();
        let snapshot = stdout == 0 && stderr == 0;
        let out = read_log(&dir.join("stdout.log"), stdout, snapshot)?;
        let err = read_log(&dir.join("stderr.log"), stderr, snapshot)?;
        Ok(tools::OutputWire {
            stdout_b64: base64::engine::general_purpose::STANDARD.encode(&out.bytes),
            stderr_b64: base64::engine::general_purpose::STANDARD.encode(&err.bytes),
            stdout_cursor: out.next,
            stderr_cursor: err.next,
            eof: completed && out.next >= out.length && err.next >= err.length,
            snapshot_v1: match (out.snapshot, err.snapshot) {
                (Some(stdout), Some(stderr)) => Some(tools::SnapshotWire { stdout, stderr }),
                _ => None,
            },
        })
    }

    fn state(&self, id: &HelperJobId) -> Result<StateWire, HelperBackendError> {
        let dir = self.bound_dir(id)?;
        read_json(&dir.join("state.json"))
            .ok_or_else(|| HelperBackendError::io("helper state unavailable"))
    }

    fn kill(&self, id: &HelperJobId) -> Result<(), HelperBackendError> {
        self.kill_with(id, signal_recorded)
    }

    fn kill_with(
        &self,
        id: &HelperJobId,
        signal: impl FnOnce(Option<i32>),
    ) -> Result<(), HelperBackendError> {
        let mut jobs = self.jobs.lock().unwrap_or_else(|err| err.into_inner());
        let job = jobs
            .get_mut(&id.token)
            .ok_or_else(|| HelperBackendError::not_found("helper job not found"))?;
        binding_ok(job, id, &self.lease_id)?;
        job.kill_requested = true;
        // Group retirement also takes this lock. Do not deliver a copied group
        // after its recorded owner has been retired by a concurrent request.
        signal(job.group);
        Ok(())
    }

    fn start(self: &Arc<Self>, id: &HelperJobId) -> Result<(), HelperBackendError> {
        let mut jobs = self.jobs.lock().unwrap_or_else(|err| err.into_inner());
        let job = jobs
            .get_mut(&id.token)
            .ok_or_else(|| HelperBackendError::not_found("helper job not found"))?;
        binding_ok(job, id, &self.lease_id)?;
        if job.owned_runner {
            return Ok(());
        }
        if job.execution != ExecutionState::Prepared || job.kill_requested {
            return Err(HelperBackendError::denied("helper job cannot be started"));
        }
        job.execution = ExecutionState::Starting;
        job.owned_runner = true;
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(_) => {
                job.execution = ExecutionState::Prepared;
                job.owned_runner = false;
                return Err(HelperBackendError::io("helper executable unavailable"));
            }
        };
        let mut command = tokio::process::Command::new(exe);
        command
            .arg(id.opaque_arg())
            .env(HELPER_ROOT_ENV, &self.root)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(_) => {
                job.execution = ExecutionState::Prepared;
                job.owned_runner = false;
                return Err(HelperBackendError::io("helper could not start a job"));
            }
        };
        let app = Arc::clone(self);
        let id = id.clone();
        tokio::spawn(async move {
            loop {
                if child.wait().await.is_ok() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            let mut jobs = app.jobs.lock().unwrap_or_else(|err| err.into_inner());
            if let Some(job) = jobs.get_mut(&id.token) {
                if binding_ok(job, &id, &app.lease_id).is_ok() && job.owned_runner {
                    job.runner_exited = true;
                    if job.execution == ExecutionState::Starting
                        || (job.execution == ExecutionState::Running && group_absent(job.group))
                    {
                        if job.execution == ExecutionState::Running {
                            job.group = None;
                        }
                        job.execution = ExecutionState::Settled;
                    }
                }
            }
        });
        Ok(())
    }

    fn status(&self, id: &HelperJobId) -> Result<HelperJobStatus, HelperBackendError> {
        let jobs = self.jobs.lock().unwrap_or_else(|err| err.into_inner());
        let job = jobs
            .get(&id.token)
            .ok_or_else(|| HelperBackendError::not_found("helper job not found"))?;
        binding_ok(job, id, &self.lease_id)?;
        if !job.owned_runner {
            return Err(HelperBackendError::denied("helper job has no owned runner"));
        }
        if !job.runner_exited || job.execution != ExecutionState::Settled {
            return Ok(HelperJobStatus::Running);
        }
        let exit = read_json::<HelperExit>(&job.dir.join("exit.json"))
            .ok_or_else(|| HelperBackendError::io("helper exit status unavailable"))?;
        Ok(HelperJobStatus::Exited { exit })
    }

    fn begin_exec(&self, id: &HelperJobId, attempt: &str) -> bool {
        let mut jobs = self.jobs.lock().unwrap_or_else(|err| err.into_inner());
        let Some(job) = jobs.get_mut(&id.token) else {
            return false;
        };
        if attempt.is_empty()
            || attempt.len() > 64
            || binding_ok(job, id, &self.lease_id).is_err()
            || job.kill_requested
            || !matches!(
                job.execution,
                ExecutionState::Prepared | ExecutionState::Starting
            )
        {
            return false;
        }
        job.execution = ExecutionState::Running;
        job.execution_attempt = Some(attempt.into());
        true
    }

    fn settle_exec(&self, id: &HelperJobId, attempt: &str) -> bool {
        let mut jobs = self.jobs.lock().unwrap_or_else(|err| err.into_inner());
        let Some(job) = jobs.get_mut(&id.token) else {
            return false;
        };
        if job.execution_attempt.as_deref() != Some(attempt)
            || binding_ok(job, id, &self.lease_id).is_err()
            || job.execution == ExecutionState::Prepared
        {
            return false;
        }
        // The exec owner settles only after reaping its shell. A numeric group
        // id cannot authorize signals once that owner has exited and may be reused.
        job.group = None;
        job.execution = ExecutionState::Settled;
        true
    }

    fn record_group(&self, id: &HelperJobId, pid: i32, attempt: &str) -> bool {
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
        if job.execution != ExecutionState::Running
            || job.kill_requested
            || job.execution_attempt.as_deref() != Some(attempt)
        {
            return false;
        }
        match job.group {
            None => {
                job.group = Some(pid);
                true
            }
            Some(known) => known == pid,
        }
    }

    fn release(&self, id: &HelperJobId) -> Result<(), HelperFailure> {
        let known = self
            .jobs
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(&id.token)
            .map(|job| binding_ok(job, id, &self.lease_id));
        match known {
            Some(Ok(())) => {}
            Some(Err(err)) => return Err(err.into()),
            None => {
                let Some(dir) = helper_job_dir(&self.root, &id.token) else {
                    return Ok(());
                };
                let manifest = dir.join("manifest.json");
                if manifest.is_file() && !manifest_matches(&manifest, id, &self.lease_id) {
                    return Err(HelperBackendError::denied("helper job binding mismatch").into());
                }
            }
        }
        self.cleanup_token(&id.token)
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

    fn bound_dir(&self, id: &HelperJobId) -> Result<PathBuf, HelperBackendError> {
        let jobs = self.jobs.lock().unwrap_or_else(|err| err.into_inner());
        let job = jobs
            .get(&id.token)
            .ok_or_else(|| HelperBackendError::not_found("helper job not found"))?;
        binding_ok(job, id, &self.lease_id)?;
        Ok(job.dir.clone())
    }

    fn reap_until(&self, hard: Duration) -> bool {
        let began = Instant::now();
        let mut diagnosed = false;
        loop {
            if self.reap() {
                return true;
            }
            if began.elapsed() >= hard {
                return false;
            }
            if !diagnosed && began.elapsed() >= Duration::from_secs(5) {
                eprintln!("helper cleanup unconfirmed; retaining execution owners");
                diagnosed = true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn reap(&self) -> bool {
        let tokens: Vec<String> = self
            .jobs
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .keys()
            .cloned()
            .collect();
        let mut confirmed = true;
        for token in tokens {
            if self.cleanup_token(&token).is_err() {
                confirmed = false;
            }
        }
        confirmed
    }

    fn cleanup_token(&self, token: &str) -> Result<(), HelperFailure> {
        let mut jobs = self.jobs.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(job) = jobs.get_mut(token) {
            if job.execution == ExecutionState::Running && job.owned_runner && job.runner_exited {
                job.kill_requested = true;
                signal_recorded(job.group);
                if group_absent(job.group) {
                    job.group = None;
                    job.execution = ExecutionState::Settled;
                } else {
                    return Err(HelperFailure::CleanupUnconfirmed);
                }
            } else if matches!(
                job.execution,
                ExecutionState::Starting | ExecutionState::Running
            ) || job.owned_runner && !job.runner_exited
            {
                job.kill_requested = true;
                signal_recorded(job.group);
                return Err(HelperFailure::CleanupUnconfirmed);
            }
        }
        if let Some(job) = jobs.remove(token) {
            signal_recorded(job.group);
            // Keep the record if private cleanup cannot actually be confirmed.
            if remove_job_dir_confirmed(&job.dir).is_err() {
                jobs.insert(token.into(), job);
                return Err(HelperFailure::CleanupUnconfirmed);
            }
            return Ok(());
        }
        if let Some(dir) = helper_job_dir(&self.root, token) {
            remove_job_dir_confirmed(&dir)?;
        }
        Ok(())
    }
}

#[cfg(unix)]
fn remove_job_dir_confirmed(path: &Path) -> Result<(), HelperFailure> {
    if fs::remove_dir_all(path).is_ok() {
        return Ok(());
    }
    // NotFound from remove_dir_all may describe a raced child, not this root.
    // A failed lookup (especially PermissionDenied) cannot prove cleanup.
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(HelperFailure::CleanupUnconfirmed),
    }
}

#[cfg(unix)]
fn binding_ok(job: &JobRecord, id: &HelperJobId, lease_id: &str) -> Result<(), HelperBackendError> {
    if job.lease_id == id.lease_id
        && job.lease_id == lease_id
        && job.namespace == id.namespace
        && job.token == id.token
        && job.owner == id.owner
    {
        Ok(())
    } else {
        Err(HelperBackendError::denied("helper job binding mismatch"))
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
    #[serde(default)]
    trusted_roots: Vec<PathBuf>,
    #[serde(default)]
    trusted_root_identities: Vec<TrustedRootIdentity>,
    env: std::collections::BTreeMap<String, String>,
    deadline_ms: u64,
    exports: String,
    #[serde(skip)]
    execution_attempt: String,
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
    #[serde(default)]
    attempt: String,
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
        let result = if name == TOOL_START {
            match serde_json::from_value::<tools::JobParams>(args) {
                Ok(params) => self
                    .app
                    .start(&params.job)
                    .map(|_| serde_json::json!({"ok":true}))
                    .map_err(HelperFailure::Backend),
                Err(_) => Err(HelperFailure::Backend(HelperBackendError::denied(
                    "invalid helper arguments",
                ))),
            }
        } else {
            dispatch(&self.app, &name, args)
        };
        std::future::ready(Ok(match result {
            Ok(value) => {
                rmcp::model::CallToolResult::success(vec![rmcp::model::ContentBlock::text(
                    value.to_string(),
                )])
                .into()
            }
            Err(err) => rmcp::model::CallToolResult::error(vec![rmcp::model::ContentBlock::text(
                helper_error_wire(&err).to_string(),
            )])
            .into(),
        }))
    }
}

#[cfg(unix)]
fn dispatch(
    app: &App,
    name: &str,
    args: serde_json::Value,
) -> Result<serde_json::Value, HelperFailure> {
    if name == TOOL_RELEASE {
        let params: tools::JobParams = serde_json::from_value(args)
            .map_err(|_| HelperBackendError::denied("invalid helper arguments"))?;
        app.release(&params.job)?;
        return Ok(serde_json::json!({"ok":true}));
    }
    dispatch_backend(app, name, args).map_err(HelperFailure::Backend)
}

#[cfg(unix)]
fn dispatch_backend(
    app: &App,
    name: &str,
    args: serde_json::Value,
) -> Result<serde_json::Value, HelperBackendError> {
    match name {
        TOOL_PREPARE => {
            let params: PrepareParams = serde_json::from_value(args)
                .map_err(|_| HelperBackendError::denied("invalid helper arguments"))?;
            let prepared = app.prepare(params)?;
            serde_json::to_value(prepared)
                .map_err(|_| HelperBackendError::io("helper could not prepare a job"))
        }
        TOOL_STATUS => {
            let params: tools::JobParams = serde_json::from_value(args)
                .map_err(|_| HelperBackendError::denied("invalid helper arguments"))?;
            serde_json::to_value(app.status(&params.job)?)
                .map_err(|_| HelperBackendError::io("helper status unavailable"))
        }
        TOOL_OUTPUT => {
            let params: tools::OutputParams = serde_json::from_value(args)
                .map_err(|_| HelperBackendError::denied("invalid helper arguments"))?;
            let wire = app.output(&params.job, params.stdout, params.stderr)?;
            serde_json::to_value(wire)
                .map_err(|_| HelperBackendError::io("helper output unavailable"))
        }
        TOOL_STATE => {
            let params: tools::JobParams = serde_json::from_value(args)
                .map_err(|_| HelperBackendError::denied("invalid helper arguments"))?;
            let state = app.state(&params.job)?;
            serde_json::to_value(state)
                .map_err(|_| HelperBackendError::io("helper state unavailable"))
        }
        TOOL_KILL => {
            let params: tools::JobParams = serde_json::from_value(args)
                .map_err(|_| HelperBackendError::denied("invalid helper arguments"))?;
            app.kill(&params.job)?;
            Ok(serde_json::json!({"ok": true}))
        }
        TOOL_HEARTBEAT => Ok(serde_json::to_value(app.heartbeat())
            .map_err(|_| HelperBackendError::io("helper heartbeat failed"))?),
        _ => Err(HelperBackendError::unsupported("unknown helper tool")),
    }
}

// Versioned private tool result only; fixed categories never echo input or OS errors.
#[cfg(unix)]
fn helper_error_wire(failure: &HelperFailure) -> serde_json::Value {
    let err = match failure {
        HelperFailure::CleanupUnconfirmed => {
            return serde_json::json!({"helper_error_v1":{"kind":"cleanup_unconfirmed"}})
        }
        HelperFailure::Backend(err) => err,
    };
    let (operation_id, owner) = match err {
        HelperBackendError::Plain { .. } => (None, None),
        HelperBackendError::Existing(error) => (error.operation_id.as_ref(), error.owner.as_ref()),
    };
    let kind = match err.kind() {
        BackendErrorKind::NotFound => "not_found",
        BackendErrorKind::Denied => "denied",
        BackendErrorKind::Unsupported => "unsupported",
        BackendErrorKind::Conflict => "conflict",
        BackendErrorKind::CommitUnknown => "commit_unknown",
        BackendErrorKind::Cancelled => "cancelled",
        BackendErrorKind::Io => "io",
    };
    serde_json::json!({"helper_error_v1": {"kind":kind,
        "operation_id":operation_id,"owner":owner}})
}

#[cfg(unix)]
fn helper_tools() -> Vec<rmcp::model::Tool> {
    [
        (TOOL_PREPARE, "Prepare a private shell job"),
        (TOOL_START, "Start a private helper-owned shell job"),
        (TOOL_STATUS, "Read the private helper-owned job status"),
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
    let Some(mut manifest) = read_json::<Manifest>(&dir.join("manifest.json")) else {
        eprintln!("helper exec rejected");
        return 1;
    };
    if manifest.token != token {
        eprintln!("helper exec rejected");
        return 1;
    }
    let Ok(attempt) = random_hex(16) else {
        eprintln!("helper exec rejected");
        return 1;
    };
    manifest.execution_attempt = attempt;
    if !confirm_binding(&root, &manifest).await {
        // A lost exec ack can leave this exact attempt admitted, but no child was
        // spawned here. A different invocation's nonce cannot settle that owner.
        let _ = socket_ok(&root, &claim_body(&manifest, "settled", None)).await;
        eprintln!("helper exec rejected");
        return 1;
    }
    let outcome = run_manifest(&root, &dir, &manifest).await;
    if !settle_binding(&root, &manifest).await {
        eprintln!("helper cleanup ownership unconfirmed");
        return 1;
    }
    match outcome {
        Ok(code) => code,
        Err(_) => {
            eprintln!("helper exec rejected");
            1
        }
    }
}

#[cfg(unix)]
async fn settle_binding(root: &Path, manifest: &Manifest) -> bool {
    let until = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        match tokio::time::timeout_at(
            until,
            socket_ok(root, &claim_body(manifest, "settled", None)),
        )
        .await
        {
            Ok(true) => return true,
            Err(_) => return false,
            Ok(false) => {}
        }
        if tokio::time::Instant::now() >= until {
            return false;
        }
        tokio::time::sleep_until(
            until.min(tokio::time::Instant::now() + Duration::from_millis(200)),
        )
        .await;
    }
}

#[cfg(unix)]
async fn confirm_binding(root: &Path, manifest: &Manifest) -> bool {
    socket_ok(root, &claim_body(manifest, "exec", None)).await
}

#[cfg(unix)]
async fn register_group(root: &Path, manifest: &Manifest, pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    socket_ok(root, &claim_body(manifest, "group", Some(pid))).await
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
        "attempt": manifest.execution_attempt,
    })
}

#[cfg(unix)]
async fn socket_ok(root: &Path, body: &serde_json::Value) -> bool {
    socket_ok_with_timeout(root, body, Duration::from_secs(5)).await
}

#[cfg(unix)]
async fn socket_ok_with_timeout(root: &Path, body: &serde_json::Value, deadline: Duration) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    tokio::time::timeout(deadline, async {
        let mut stream = tokio::net::UnixStream::connect(root.join("s")).await.ok()?;
        stream
            .write_all(format!("{body}\n").as_bytes())
            .await
            .ok()?;
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            match stream.read(&mut byte).await {
                Ok(0) => break,
                Ok(_) => {
                    if byte[0] == b'\n' {
                        break;
                    }
                    line.push(byte[0]);
                    if line.len() > 1024 {
                        return None;
                    }
                }
                Err(_) => return None,
            }
        }
        serde_json::from_slice::<serde_json::Value>(&line)
            .ok()?
            .get("ok")?
            .as_bool()
    })
    .await
    .ok()
    .flatten()
    .unwrap_or(false)
}

#[cfg(unix)]
async fn run_manifest(root: &Path, dir: &Path, manifest: &Manifest) -> Result<i32, String> {
    run_manifest_with(root, dir, manifest, || {}).await
}

// The hook permits tests to change the real path after validation and before spawn.
#[cfg(unix)]
async fn run_manifest_with(
    root: &Path,
    dir: &Path,
    manifest: &Manifest,
    after_check: impl FnOnce(),
) -> Result<i32, String> {
    if !cwd_in_roots(&manifest.cwd, &manifest.trusted_roots)
        || !cwd_in_roots(&manifest.shell_cwd, &manifest.trusted_roots)
    {
        return Err("helper execution cwd is outside trusted roots".into());
    }
    let shell_dir = if manifest.trusted_roots.is_empty() {
        None
    } else {
        if manifest.trusted_root_identities.len() != manifest.trusted_roots.len() {
            return Err("helper trusted root identity is unavailable".into());
        }
        let _cwd = pin_trusted_directory(&manifest.cwd, &manifest.trusted_root_identities)
            .map_err(|_| "helper execution cwd is outside trusted roots".to_string())?;
        Some(
            pin_trusted_directory(&manifest.shell_cwd, &manifest.trusted_root_identities)
                .map_err(|_| "helper execution cwd is outside trusted roots".to_string())?,
        )
    };
    after_check();
    let dump = dir.join("state.raw");
    write_0600(&dump, b"").map_err(|_| "helper exec rejected".to_string())?;
    let ready = dir.join("ready");
    let shell = tools::ShellState {
        cwd: if shell_dir.is_some() {
            PathBuf::from(".")
        } else {
            manifest.shell_cwd.clone()
        },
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
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    if let Some(shell_dir) = shell_dir {
        use std::os::unix::io::AsRawFd;
        cmd.current_dir("/");
        // The child switches to the opened directory, never resolving the
        // client-supplied path again after the boundary check.
        unsafe {
            cmd.pre_exec(move || {
                if libc::fchdir(shell_dir.as_raw_fd()) == 0 {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error())
                }
            });
        }
    } else {
        cmd.current_dir(&manifest.cwd);
    }
    for (key, value) in &manifest.env {
        if key.starts_with("TANDRIO_") || tools::is_unsafe_startup_env_key(key) {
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
    let registered = if let Some(pid) = recorded {
        write_0600(&dir.join("pid"), pid.to_string().as_bytes()).is_ok()
            && register_group(root, manifest, pid).await
    } else {
        false
    };
    if !registered || write_0600(&ready, b"1").is_err() {
        // The command remains behind the ready barrier. Keep the job/lease and private
        // files available for a later release; sending a signal is not cleanup proof.
        signal_recorded(recorded);
        let _ = child.start_kill();
        confirm_child_exit(
            &mut child,
            recorded,
            Duration::from_secs(30),
            std::future::ready(()),
            || {
                eprintln!("helper startup cleanup unconfirmed; supervisor retains child");
            },
        )
        .await;
        let _ = fs::remove_file(&script_path);
        let _ = fs::remove_file(&dump);
        let _ = fs::remove_file(dir.join("pid"));
        return Err("helper group registration failed before command start".into());
    }
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_log = dir.join("stdout.log");
    let stderr_log = dir.join("stderr.log");
    let stdout_task = tokio::spawn(async move { drain(stdout, stdout_log, false).await });
    let stderr_task = tokio::spawn(async move { drain(stderr, stderr_log, true).await });
    let deadline = Duration::from_millis(manifest.deadline_ms);
    let (status, timed_out) = match tokio::time::timeout(deadline, child.wait()).await {
        Ok(Ok(status)) => (status, false),
        _ => {
            signal_recorded(recorded);
            let _ = child.start_kill();
            (
                confirm_child_exit(
                    &mut child,
                    recorded,
                    Duration::from_secs(30),
                    std::future::ready(()),
                    || {
                        eprintln!("helper cleanup unconfirmed; supervisor retains child");
                    },
                )
                .await,
                true,
            )
        }
    };
    let _ = stdout_task.await;
    let _ = stderr_task.await;
    let mut state_captured = false;
    if let Ok(bytes) = fs::read(&dump) {
        let mut captured = tools::ShellState::new(manifest.shell_cwd.clone());
        if captured.apply_dump(&bytes) {
            let snap = captured.snapshot();
            if write_json_0600(
                &dir.join("state.json"),
                &StateWire {
                    cwd: snap.cwd,
                    exports: snap.exports,
                },
            )
            .is_ok()
            {
                state_captured = true;
            }
        }
    }
    let _ = fs::remove_file(&script_path);
    let _ = fs::remove_file(&dump);
    use std::os::unix::process::ExitStatusExt;
    let exit = HelperExit {
        code: status.code(),
        signal: status.signal(),
        timed_out,
        state_captured,
    };
    write_json_0600(&dir.join("exit.json"), &exit)
        .map_err(|_| "helper exit status unavailable".to_string())?;
    let _ = write_0600(&dir.join("done"), b"1");
    let code = status.code().unwrap_or(1);
    if recorded.is_some() {
        let _ = fs::remove_file(dir.join("pid"));
    }
    let _ = fs::remove_file(&ready);
    Ok(code)
}

// This future is owned by the exec process that owns Child. Timeout reports an
// unconfirmed state but never drops the actual process owner. At most 16 jobs
// can own supervisors in one helper lease. No RPC waits on this loop.
#[cfg(unix)]
async fn confirm_child_exit(
    child: &mut tokio::process::Child,
    recorded: Option<i32>,
    interval: Duration,
    before_wait: impl std::future::Future<Output = ()>,
    mut unconfirmed: impl FnMut(),
) -> std::process::ExitStatus {
    let confirmation = async {
        before_wait.await;
        loop {
            match child.wait().await {
                Ok(status) => return status,
                Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
            }
        }
    };
    tokio::pin!(confirmation);
    loop {
        match tokio::time::timeout(interval, &mut confirmation).await {
            Ok(status) => return status,
            Err(_) => {
                unconfirmed();
                signal_recorded(recorded);
            }
        }
    }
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
fn group_absent(recorded: Option<i32>) -> bool {
    let Some(pid) = spawn_group(recorded) else {
        return true;
    };
    helper_signal_targets(pid).into_iter().all(|target| {
        let rc = unsafe { libc::kill(target, 0) };
        rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    })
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

#[cfg(all(unix, any(test, feature = "test-support")))]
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
        "exec" => app.begin_exec(&id, &claim.attempt),
        "group" => app.record_group(&id, claim.pid.unwrap_or(0), &claim.attempt),
        "settled" => app.settle_exec(&id, &claim.attempt),
        _ => false,
    }
}

#[cfg(unix)]
fn sh_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

/// Reap one in-memory job through release, EOF, parent death, and lost-lease cleanup.
#[cfg(all(unix, any(test, feature = "test-support")))]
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
            execution: ExecutionState::Settled,
            execution_attempt: None,
            owned_runner: false,
            runner_exited: false,
            kill_requested: false,
        },
    );
    let app = App {
        root: root.to_path_buf(),
        trusted_roots: Vec::new(),
        trusted_root_identities: Vec::new(),
        lease_id: "lease".into(),
        jobs: Mutex::new(jobs),
        last_beat: Mutex::new(Instant::now()),
    };
    let _ = app.cleanup_token(token);
}

#[cfg(all(unix, any(test, feature = "test-support")))]
pub fn helper_release_token(root: &Path, token: &str) -> Result<(), String> {
    let app = App {
        root: root.to_path_buf(),
        trusted_roots: Vec::new(),
        trusted_root_identities: Vec::new(),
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
    .map_err(|err| match err {
        HelperFailure::Backend(err) => err.into_message(),
        HelperFailure::CleanupUnconfirmed => "helper cleanup unconfirmed".into(),
    })
}

#[cfg(unix)]
#[derive(Clone, Serialize, Deserialize)]
struct TrustedRootIdentity {
    path: PathBuf,
    device: u64,
    inode: u64,
}

#[cfg(unix)]
fn open_child_directory(parent: &File, name: &std::ffi::OsStr) -> std::io::Result<File> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};
    let name = std::ffi::CString::new(name.as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(unix)]
fn open_absolute_directory(path: &Path) -> std::io::Result<File> {
    use std::path::Component;
    let mut components = path.components();
    if !matches!(components.next(), Some(Component::RootDir)) {
        return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
    }
    let mut current = File::open("/")?;
    for component in components {
        let Component::Normal(name) = component else {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        };
        current = open_child_directory(&current, name)?;
    }
    Ok(current)
}

#[cfg(unix)]
fn trusted_root_identity(path: &Path) -> std::io::Result<TrustedRootIdentity> {
    use std::os::unix::fs::MetadataExt;
    let root = open_absolute_directory(path)?;
    let metadata = root.metadata()?;
    Ok(TrustedRootIdentity {
        path: path.to_path_buf(),
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

#[cfg(unix)]
fn pin_trusted_directory(path: &Path, roots: &[TrustedRootIdentity]) -> std::io::Result<File> {
    use std::os::unix::fs::MetadataExt;
    use std::path::Component;
    let resolved = fs::canonicalize(path)?;
    for identity in roots {
        let Ok(relative) = resolved.strip_prefix(&identity.path) else {
            continue;
        };
        let mut current = open_absolute_directory(&identity.path)?;
        let metadata = current.metadata()?;
        if metadata.dev() != identity.device || metadata.ino() != identity.inode {
            continue;
        }
        for component in relative.components() {
            let Component::Normal(name) = component else {
                return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
            };
            current = open_child_directory(&current, name)?;
        }
        return Ok(current);
    }
    Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
}

#[cfg(unix)]
fn cwd_in_roots(path: &Path, roots: &[PathBuf]) -> bool {
    if roots.is_empty() {
        return true;
    }
    if !path.is_absolute() {
        return false;
    }
    fs::canonicalize(path).ok().is_some_and(|resolved| {
        resolved.is_dir() && roots.iter().any(|root| resolved.starts_with(root))
    })
}

#[cfg(unix)]
fn helper_root() -> PathBuf {
    if let Ok(path) = std::env::var(HELPER_ROOT_ENV) {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    std::env::temp_dir().join("tandrio-acp-helper")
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

#[cfg(all(test, unix))]
fn slice_log(path: &Path, cursor: u64) -> Result<(Vec<u8>, u64), HelperBackendError> {
    let log = read_log(path, cursor, false)?;
    Ok((log.bytes, log.next))
}

#[cfg(unix)]
struct LogRead {
    bytes: Vec<u8>,
    next: u64,
    length: u64,
    snapshot: Option<tools::StreamSnapshotWire>,
}

#[cfg(unix)]
fn read_log(path: &Path, cursor: u64, snapshot: bool) -> Result<LogRead, HelperBackendError> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|_| HelperBackendError::io("helper log unavailable"))?;
    let metadata = file
        .metadata()
        .map_err(|_| HelperBackendError::io("helper log unavailable"))?;
    if !metadata.is_file() {
        return Err(HelperBackendError::io("helper log is not a regular file"));
    }
    let length = metadata.len();
    read_log_at(&mut file, length, cursor, snapshot)
}

#[cfg(unix)]
fn read_log_at(
    file: &mut File,
    length: u64,
    cursor: u64,
    snapshot: bool,
) -> Result<LogRead, HelperBackendError> {
    const CHUNK: u64 = 64 * 1024;
    let io = |_| HelperBackendError::io("helper log unavailable");
    let start = cursor.min(length);
    let count = (length - start).min(CHUNK) as usize;
    file.seek(SeekFrom::Start(start)).map_err(io)?;
    let mut bytes = vec![0; count];
    file.read_exact(&mut bytes).map_err(io)?;
    let next = start
        .checked_add(bytes.len() as u64)
        .ok_or_else(|| HelperBackendError::io("helper log cursor overflow"))?;
    let snapshot = if snapshot {
        let budget = tools::HELPER_SNAPSHOT_BUDGET as u64;
        let head_len = if length <= budget { length } else { budget / 2 };
        let tail_len = if length <= budget { 0 } else { budget / 2 };
        file.seek(SeekFrom::Start(0)).map_err(io)?;
        let mut head = vec![0; head_len as usize];
        file.read_exact(&mut head).map_err(io)?;
        file.seek(SeekFrom::Start(length - tail_len)).map_err(io)?;
        let mut tail = vec![0; tail_len as usize];
        file.read_exact(&mut tail).map_err(io)?;
        Some(tools::StreamSnapshotWire {
            head_b64: base64::engine::general_purpose::STANDARD.encode(head),
            tail_b64: base64::engine::general_purpose::STANDARD.encode(tail),
            total: length,
        })
    } else {
        None
    };
    Ok(LogRead {
        bytes,
        next,
        length,
        snapshot,
    })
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

#[cfg(all(test, unix))]
mod helper_fix_tests {
    use super::*;

    fn params(root: &Path) -> PrepareParams {
        PrepareParams {
            command: "true".into(),
            cwd: root.into(),
            shell_cwd: root.into(),
            env: Default::default(),
            deadline_ms: 2000,
            owner: ExecutionOwner {
                session_id: "s".into(),
                executor_id: None,
                turn_id: None,
            },
            sandbox: tools::SandboxWire::NotRequired,
            acp_confirmed: true,
            client_terminal: false,
            namespace: "ns".into(),
            exports: "SECRET_CANARY=value".into(),
        }
    }
    fn app(root: &Path) -> App {
        fs::create_dir(root.join("jobs")).unwrap();
        App {
            root: root.into(),
            trusted_roots: Vec::new(),
            trusted_root_identities: Vec::new(),
            lease_id: "lease".into(),
            jobs: Mutex::new(HashMap::new()),
            last_beat: Mutex::new(Instant::now()),
        }
    }

    const TEST_SOCKET_TIMEOUT: Duration = Duration::from_secs(5);

    async fn accept_test_socket(
        listener: &tokio::net::UnixListener,
        label: &str,
    ) -> tokio::net::UnixStream {
        tokio::time::timeout(TEST_SOCKET_TIMEOUT, listener.accept())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {label} socket connection"))
            .unwrap_or_else(|err| panic!("{label} socket accept failed: {err}"))
            .0
    }

    async fn read_test_socket_line(stream: &mut tokio::net::UnixStream, label: &str) -> String {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut line = String::new();
        tokio::time::timeout(
            TEST_SOCKET_TIMEOUT,
            BufReader::new(stream).read_line(&mut line),
        )
        .await
        .unwrap_or_else(|_| panic!("timed out reading {label} socket claim"))
        .unwrap_or_else(|err| panic!("failed reading {label} socket claim: {err}"));
        line
    }
    #[test]
    fn prepare_write_failure_removes_private_manifest() {
        for name in ["stdout.log", "stderr.log", "state.json"] {
            let root = tempfile::tempdir().unwrap();
            let app = app(root.path());
            let result = app.prepare_with(params(root.path()), |dir| {
                assert!(dir.join("manifest.json").is_file());
                fs::create_dir(dir.join(name)).unwrap();
            });
            assert_eq!(result.unwrap_err().kind(), BackendErrorKind::Io);
            assert_eq!(
                fs::read_dir(root.path().join("jobs")).unwrap().count(),
                0,
                "failed prepare left secret directory"
            );
            assert!(app.jobs.lock().unwrap().is_empty());
        }
    }
    #[test]
    fn fixed_fd_snapshot_does_not_chase_growth_and_rejects_truncate() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("log");
        fs::write(&path, vec![b'a'; 200_001]).unwrap();
        let mut fd = File::open(&path).unwrap();
        let high = fd.metadata().unwrap().len();
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&vec![b'b'; 170_000])
            .unwrap();
        let got = read_log_at(&mut fd, high, 0, true).unwrap();
        assert_eq!(got.bytes.len(), 65536);
        assert_eq!(got.next, 65536);
        let snapshot = got.snapshot.unwrap();
        assert_eq!(snapshot.total, high);
        let tail = base64::engine::general_purpose::STANDARD
            .decode(snapshot.tail_b64)
            .unwrap();
        assert_eq!(tail, vec![b'a'; 8192]);
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(7)
            .unwrap();
        assert_eq!(
            read_log_at(&mut fd, high, 0, true).err().unwrap().kind(),
            BackendErrorKind::Io
        );
    }

    #[test]
    fn snapshot_has_fixed_total_and_bounded_head_tail() {
        let root = tempfile::tempdir().unwrap();
        let app = app(root.path());
        let job = app.prepare(params(root.path())).unwrap().job;
        let dir = app.bound_dir(&job).unwrap();
        fs::write(dir.join("stdout.log"), vec![b'a'; 200_001]).unwrap();
        let wire = serde_json::to_value(app.output(&job, 0, 0).unwrap()).unwrap();
        assert_eq!(wire["snapshot_v1"]["stdout"]["total"], 200_001);
        assert_eq!(
            wire["snapshot_v1"]["stdout"]["head_b64"]
                .as_str()
                .unwrap()
                .len(),
            10924
        );
        assert_eq!(
            wire["snapshot_v1"]["stdout"]["tail_b64"]
                .as_str()
                .unwrap()
                .len(),
            10924
        );
    }

    #[test]
    fn output_chunks_both_streams_until_drained() {
        let root = tempfile::tempdir().unwrap();
        let app = app(root.path());
        let job = app.prepare(params(root.path())).unwrap().job;
        let dir = app.bound_dir(&job).unwrap();
        let stdout = (0..170_123).map(|i| (i % 251) as u8).collect::<Vec<_>>();
        let stderr = (0..210_321).map(|i| (i % 239) as u8).collect::<Vec<_>>();
        fs::write(dir.join("stdout.log"), &stdout).unwrap();
        fs::write(dir.join("stderr.log"), &stderr).unwrap();
        fs::write(dir.join("done"), b"1").unwrap();
        let (mut a, mut b) = (Vec::new(), Vec::new());
        let (mut x, mut y) = (0, 0);
        loop {
            let out = app.output(&job, x, y).unwrap();
            if x == 0 && y == 0 {
                let snap = out.snapshot_v1.as_ref().unwrap();
                let base64 = base64::engine::general_purpose::STANDARD;
                assert_eq!(
                    base64.decode(&snap.stdout.head_b64).unwrap(),
                    stdout[..8192]
                );
                assert_eq!(
                    base64.decode(&snap.stdout.tail_b64).unwrap(),
                    stdout[stdout.len() - 8192..]
                );
                assert_eq!(
                    base64.decode(&snap.stderr.head_b64).unwrap(),
                    stderr[..8192]
                );
                assert_eq!(
                    base64.decode(&snap.stderr.tail_b64).unwrap(),
                    stderr[stderr.len() - 8192..]
                );
            }
            let aa = base64::engine::general_purpose::STANDARD
                .decode(out.stdout_b64)
                .unwrap();
            let bb = base64::engine::general_purpose::STANDARD
                .decode(out.stderr_b64)
                .unwrap();
            assert!(
                aa.len() <= 65536 && bb.len() <= 65536,
                "unbounded log snapshot"
            );
            assert_eq!(out.stdout_cursor, x + aa.len() as u64);
            assert_eq!(out.stderr_cursor, y + bb.len() as u64);
            a.extend(aa);
            b.extend(bb);
            x = out.stdout_cursor;
            y = out.stderr_cursor;
            if out.eof {
                break;
            }
        }
        assert_eq!(a, stdout);
        assert_eq!(b, stderr);
        fs::write(dir.join("stdout.log"), b"short").unwrap();
        let (bytes, next) = slice_log(&dir.join("stdout.log"), u64::MAX).unwrap();
        assert!(bytes.is_empty());
        assert_eq!(next, 5);
    }
    #[tokio::test]
    async fn rejected_group_never_starts_command() {
        use tokio::io::AsyncWriteExt;
        let root = tempfile::Builder::new()
            .prefix("hg")
            .tempdir_in("/tmp")
            .unwrap();
        let dir = root.path().join("job");
        fs::create_dir(&dir).unwrap();
        let listener = tokio::net::UnixListener::bind(root.path().join("s")).unwrap();
        let gate = tokio::spawn(async move {
            let mut stream = accept_test_socket(&listener, "rejected_group").await;
            let line = read_test_socket_line(&mut stream, "rejected_group").await;
            let claim: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(claim["op"], "group");
            stream.write_all(b"{\"ok\":false}\n").await.unwrap();
            claim["pid"].as_i64().unwrap() as i32
        });
        let marker = root.path().join("executed");
        let manifest = Manifest {
            lease_id: "lease".into(),
            owner: params(root.path()).owner,
            namespace: "ns".into(),
            token: "a".repeat(64),
            command: format!("touch {}", sh_quote(&marker)),
            cwd: root.path().into(),
            shell_cwd: root.path().into(),
            trusted_roots: Vec::new(),
            trusted_root_identities: Vec::new(),
            env: Default::default(),
            deadline_ms: 2000,
            exports: String::new(),
            execution_attempt: "test".into(),
        };
        let result = run_manifest(root.path(), &dir, &manifest).await;
        let pid = gate.await.unwrap();
        assert_eq!(
            unsafe { libc::kill(pid, 0) },
            -1,
            "spawned child not reaped"
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        assert!(result.is_err(), "rejected group reported success");
        assert!(!marker.exists(), "user command ran before registration");
        assert!(!dir.join("ready").exists());
    }
    #[test]
    fn exec_claim_retains_job_until_actual_settlement() {
        let root = tempfile::tempdir().unwrap();
        let app = app(root.path());
        let job = app.prepare(params(root.path())).unwrap().job;
        let dir = app.bound_dir(&job).unwrap();
        let mut manifest: Manifest = read_json(&dir.join("manifest.json")).unwrap();
        manifest.execution_attempt = "test".into();
        let claim: SocketClaim =
            serde_json::from_value(claim_body(&manifest, "exec", None)).unwrap();
        assert!(dispatch_claim(&app, &claim));
        assert!(
            app.release(&job).is_err(),
            "in-flight unregistered owner was retired"
        );
        assert!(dir.exists());
        let failure = dispatch(&app, TOOL_RELEASE, serde_json::json!({"job":job})).unwrap_err();
        assert_eq!(
            helper_error_wire(&failure)["helper_error_v1"]["kind"],
            "cleanup_unconfirmed"
        );
        assert_eq!(app.jobs.lock().unwrap().len(), 1);
        app.reap();
        assert!(
            dir.exists(),
            "reap falsely confirmed unregistered child cleanup"
        );
    }

    #[tokio::test]
    async fn timeout_retains_real_child_owner_and_later_confirms() {
        let root = tempfile::tempdir().unwrap();
        let app = Arc::new(app(root.path()));
        let job = app.prepare(params(root.path())).unwrap().job;
        let dir = app.bound_dir(&job).unwrap();
        assert!(app.begin_exec(&job, "test"));
        let mut child = tokio::process::Command::new("/bin/sleep")
            .arg("60")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap() as i32;
        assert!(app.record_group(&job, pid, "test"));
        signal_recorded(Some(pid));
        let release = Arc::new(tokio::sync::Notify::new());
        let observed = Arc::new(tokio::sync::Notify::new());
        let gate = Arc::clone(&release);
        let notice = Arc::clone(&observed);
        let owner = tokio::spawn(async move {
            confirm_child_exit(
                &mut child,
                Some(pid),
                Duration::from_millis(20),
                async move {
                    gate.notified().await;
                },
                move || {
                    notice.notify_one();
                },
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(3), observed.notified())
            .await
            .unwrap();
        assert!(!owner.is_finished());
        assert!(app.release(&job).is_err());
        assert!(!app.reap());
        assert!(dir.exists());
        assert_eq!(app.jobs.lock().unwrap().len(), 1);
        release.notify_one();
        let status = owner.await.unwrap();
        assert!(!status.success());
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert!(app.settle_exec(&job, "test"));
        app.release(&job).unwrap();
        assert!(!dir.exists());
        app.release(&job).unwrap();
        assert!(app.jobs.lock().unwrap().is_empty());
    }
    #[tokio::test]
    async fn lost_group_and_settled_acks_keep_owner_and_retry_without_execution() {
        use tokio::io::AsyncWriteExt;
        let root = tempfile::Builder::new()
            .prefix("hack")
            .tempdir_in("/tmp")
            .unwrap();
        let app = Arc::new(app(root.path()));
        let job = app.prepare(params(root.path())).unwrap().job;
        let dir = app.bound_dir(&job).unwrap();
        let mut manifest: Manifest = read_json(&dir.join("manifest.json")).unwrap();
        manifest.execution_attempt = "test".into();
        let marker = root.path().join("must-not-run");
        manifest.command = format!("touch {}", sh_quote(&marker));
        let listener = tokio::net::UnixListener::bind(root.path().join("s")).unwrap();
        let server = Arc::clone(&app);
        let gate = tokio::spawn(async move {
            let mut group_pid = 0;
            for expected in ["exec", "group", "settled"] {
                let mut conn = accept_test_socket(&listener, expected).await;
                let line = read_test_socket_line(&mut conn, expected).await;
                let claim: SocketClaim = serde_json::from_str(&line).unwrap();
                assert_eq!(claim.op, expected);
                assert!(dispatch_claim(&server, &claim));
                if expected == "group" {
                    group_pid = claim.pid.unwrap();
                }
                if expected == "exec" {
                    conn.write_all(b"{\"ok\":true}\n").await.unwrap();
                }
            }
            group_pid
        });
        assert!(confirm_binding(root.path(), &manifest).await);
        assert!(run_manifest(root.path(), &dir, &manifest).await.is_err());
        assert!(!marker.exists());
        assert!(app.release(&job).is_err());
        assert!(dir.exists());
        // First settlement reaches the server but its acknowledgement is lost.
        assert!(!socket_ok(root.path(), &claim_body(&manifest, "settled", None)).await);
        let pid = gate.await.unwrap();
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        // A fresh authenticated listener accepts the retry; no pid file is consulted.
        let _ = fs::remove_file(root.path().join("s"));
        let listener = tokio::net::UnixListener::bind(root.path().join("s")).unwrap();
        let server = Arc::clone(&app);
        let retry = tokio::spawn(async move {
            let stream = accept_test_socket(&listener, "settled_retry").await;
            let mut std_stream = stream.into_std().unwrap();
            std_stream.set_nonblocking(false).unwrap();
            tokio::task::spawn_blocking(move || handle_socket(&server, &mut std_stream))
                .await
                .unwrap();
        });
        assert!(settle_binding(root.path(), &manifest).await);
        retry.await.unwrap();
        app.release(&job).unwrap();
        assert!(!dir.exists());
        assert!(app.jobs.lock().unwrap().is_empty());
    }
    #[test]
    fn admission_is_bounded_and_settled_claim_is_idempotent() {
        let root = tempfile::tempdir().unwrap();
        let app = app(root.path());
        let mut jobs = Vec::new();
        for _ in 0..MAX_HELPER_JOBS {
            jobs.push(app.prepare(params(root.path())).unwrap().job);
        }
        assert!(app.prepare(params(root.path())).is_err());
        assert_eq!(
            fs::read_dir(root.path().join("jobs")).unwrap().count(),
            MAX_HELPER_JOBS
        );
        let job = &jobs[0];
        assert!(app.begin_exec(job, "test"));
        assert!(!app.begin_exec(job, "test"));
        assert!(!app.settle_exec(job, "different-attempt"));
        assert!(!app.record_group(job, 42, "different-attempt"));
        assert!(app.settle_exec(job, "test"));
        assert!(app.settle_exec(job, "test"));
        assert!(!app.begin_exec(job, "test"));
        assert!(app.reap());
    }

    #[test]
    fn eof_hard_boundary_retains_unconfirmed_record_and_private_data() {
        let root = tempfile::tempdir().unwrap();
        let app = app(root.path());
        let job = app.prepare(params(root.path())).unwrap().job;
        assert!(app.begin_exec(&job, "attempt"));
        assert!(!app.reap_until(Duration::ZERO));
        assert!(app.bound_dir(&job).unwrap().join("manifest.json").exists());
        assert!(!app.settle_exec(&job, "other-attempt"));
        assert!(app.settle_exec(&job, "attempt"));
        assert!(app.reap_until(Duration::ZERO));
    }

    #[test]
    fn bounded_log_rejects_fifo_and_symlink_without_opening_payload() {
        use std::os::unix::ffi::OsStrExt;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("log");
        let raw = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
        assert!(read_log(&path, 0, true).is_err());
        fs::remove_file(&path).unwrap();
        let decoy = root.path().join("decoy");
        fs::write(&decoy, b"PRIVATE_CANARY").unwrap();
        std::os::unix::fs::symlink(&decoy, &path).unwrap();
        assert!(read_log(&path, 0, true).is_err());
        assert_eq!(fs::read(decoy).unwrap(), b"PRIVATE_CANARY");
    }

    #[test]
    fn failed_prepare_cleanup_remains_owned_until_real_retry() {
        let root = tempfile::tempdir().unwrap();
        let app = app(root.path());
        let result = app.prepare_with(params(root.path()), |dir| {
            fs::create_dir(dir.join("stdout.log")).unwrap();
            set_mode(dir, 0o500).unwrap();
        });
        assert!(result.is_err());
        let retained = app
            .jobs
            .lock()
            .unwrap()
            .values()
            .map(|j| j.dir.clone())
            .collect::<Vec<_>>();
        // Root may remove read-only content; when deletion actually fails, the
        // live lease must retain its authority and retry after permissions recover.
        if retained.is_empty() {
            assert_eq!(fs::read_dir(root.path().join("jobs")).unwrap().count(), 0);
        } else {
            assert_eq!(retained.len(), 1);
            set_mode(&retained[0], 0o700).unwrap();
            assert!(app.reap());
        }
        assert!(app.jobs.lock().unwrap().is_empty());
        assert_eq!(fs::read_dir(root.path().join("jobs")).unwrap().count(), 0);
        eprintln!(
            "HELPER_FIX_EVIDENCE preparation_cleanup_retained={}",
            !retained.is_empty()
        );
    }

    #[tokio::test]
    async fn private_socket_deadline_drops_partial_response_without_losing_owner() {
        use tokio::io::AsyncWriteExt;
        let root = tempfile::Builder::new()
            .prefix("htime")
            .tempdir_in("/tmp")
            .unwrap();
        let app = app(root.path());
        let job = app.prepare(params(root.path())).unwrap().job;
        assert!(app.begin_exec(&job, "test"));
        let listener = tokio::net::UnixListener::bind(root.path().join("s")).unwrap();
        let (accepted, entered) = tokio::sync::oneshot::channel();
        let (release, gate) = tokio::sync::oneshot::channel();
        let peer = tokio::spawn(async move {
            let mut stream = accept_test_socket(&listener, "private_socket_deadline").await;
            stream.write_all(b"{\"ok\":").await.unwrap();
            let _ = accepted.send(());
            let _ = gate.await;
        });
        let path = root.path().to_path_buf();
        let request = tokio::spawn(async move {
            socket_ok_with_timeout(
                &path,
                &serde_json::json!({"op":"settled"}),
                Duration::from_millis(20),
            )
            .await
        });
        match tokio::time::timeout(TEST_SOCKET_TIMEOUT, entered).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => match peer.await {
                Err(err) => std::panic::resume_unwind(err.into_panic()),
                Ok(()) => panic!("peer exited before accepting socket connection"),
            },
            Err(_) => {
                peer.abort();
                panic!("timed out waiting for peer to accept socket connection");
            }
        }
        assert!(!request.await.unwrap());
        assert!(app.release(&job).is_err());
        assert!(!app.reap_until(Duration::ZERO));
        let _ = release.send(());
        peer.await.unwrap();
        assert!(app.settle_exec(&job, "test"));
        app.release(&job).unwrap();
    }

    struct H1RestoreSearch(PathBuf);
    impl H1RestoreSearch {
        fn revoke(path: &Path) -> Self {
            let restore = Self(path.into());
            set_mode(path, 0).unwrap();
            restore
        }
    }
    impl Drop for H1RestoreSearch {
        fn drop(&mut self) {
            set_mode(&self.0, 0o700).unwrap();
        }
    }
    fn h1_require_search_denial(path: &Path) {
        assert_eq!(fs::symlink_metadata(path).unwrap_err().kind(),std::io::ErrorKind::PermissionDenied,
            "permission gate must actually reject lookup; this regression requires an unprivileged user");
    }
    #[test]
    fn h1_known_release_preserves_unqueryable_record_and_slot() {
        let root = tempfile::tempdir().unwrap();
        let app = app(root.path());
        let handles = (0..MAX_HELPER_JOBS)
            .map(|_| app.prepare(params(root.path())).unwrap().job)
            .collect::<Vec<_>>();
        let job = &handles[0];
        let path = app.bound_dir(job).unwrap();
        let permission = H1RestoreSearch::revoke(&root.path().join("jobs"));
        h1_require_search_denial(&path);
        let result = app.release(job);
        let count = app.jobs.lock().unwrap().len();
        drop(permission);
        assert!(
            matches!(result, Err(HelperFailure::CleanupUnconfirmed)),
            "unqueryable job release falsely confirmed"
        );
        assert_eq!(count, MAX_HELPER_JOBS);
        assert!(path.join("manifest.json").is_file());
        assert_eq!(
            app.prepare(params(root.path())).unwrap_err().into_message(),
            "helper job limit reached"
        );
        app.release(job).unwrap();
        assert!(!path.exists());
        assert_eq!(app.jobs.lock().unwrap().len(), MAX_HELPER_JOBS - 1);
        let next = app.prepare(params(root.path())).unwrap();
        // A genuinely absent known root is also confirmed and returns its slot.
        fs::remove_dir_all(app.bound_dir(&next.job).unwrap()).unwrap();
        app.release(&next.job).unwrap();
        assert!(app.reap());
    }
    #[test]
    fn h1_unknown_release_does_not_swallow_unqueryable_path() {
        let root = tempfile::tempdir().unwrap();
        let app = app(root.path());
        let job = app.prepare(params(root.path())).unwrap().job;
        let path = app.bound_dir(&job).unwrap();
        app.jobs.lock().unwrap().remove(&job.token).unwrap();
        let permission = H1RestoreSearch::revoke(&root.path().join("jobs"));
        h1_require_search_denial(&path);
        let result = app.release(&job);
        drop(permission);
        assert!(
            matches!(result, Err(HelperFailure::CleanupUnconfirmed)),
            "unknown inaccessible directory was treated as absent"
        );
        assert!(path.join("manifest.json").is_file());
        let mut wrong = job.clone();
        wrong.namespace = "other-namespace".into();
        assert!(
            matches!(app.release(&wrong), Err(HelperFailure::Backend(error)) if error.kind() == BackendErrorKind::Denied)
        );
        assert!(path.join("manifest.json").is_file());
        let decoy = root.path().join("decoy");
        fs::write(&decoy, b"keep").unwrap();
        wrong.token = "../decoy".into();
        app.release(&wrong).unwrap();
        assert_eq!(fs::read(&decoy).unwrap(), b"keep");
        app.release(&job).unwrap();
        assert!(!path.exists());
        app.release(&job).unwrap();
    }
    #[test]
    fn h1_prepare_raii_keeps_unqueryable_secret_directory_owned() {
        let root = tempfile::tempdir().unwrap();
        let app = app(root.path());
        for _ in 0..MAX_HELPER_JOBS - 1 {
            app.prepare(params(root.path())).unwrap();
        }
        let mut permission = None;
        let mut failed_path = None;
        let result = app.prepare_with(params(root.path()), |dir| {
            assert!(dir.join("manifest.json").is_file());
            failed_path = Some(dir.to_path_buf());
            permission = Some(H1RestoreSearch::revoke(&root.path().join("jobs")));
            h1_require_search_denial(dir);
        });
        let count = app.jobs.lock().unwrap().len();
        drop(permission);
        assert!(result.is_err());
        assert_eq!(
            count, MAX_HELPER_JOBS,
            "RAII forgot the unconfirmed secret and freed its slot"
        );
        let path = failed_path.unwrap();
        assert!(path.join("manifest.json").is_file());
        assert_eq!(
            app.prepare(params(root.path())).unwrap_err().into_message(),
            "helper job limit reached"
        );
        assert!(app.reap());
        assert!(!path.exists());
        assert!(app.jobs.lock().unwrap().is_empty());
        let next = app.prepare(params(root.path())).unwrap();
        app.release(&next.job).unwrap();
    }

    #[test]
    fn signal_is_serialized_with_group_retirement() {
        let root = tempfile::tempdir().unwrap();
        let app = app(root.path());
        let job = app.prepare(params(root.path())).unwrap().job;
        assert!(app.begin_exec(&job, "signal-lock-attempt"));
        assert!(app.record_group(&job, 4242, "signal-lock-attempt"));

        app.kill_with(&job, |recorded| {
            assert_eq!(recorded, Some(4242));
            assert!(
                matches!(
                    app.jobs.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                ),
                "the group may be retired between observation and signal delivery"
            );
        })
        .unwrap();

        assert!(app.settle_exec(&job, "signal-lock-attempt"));
        app.kill_with(&job, |recorded| assert_eq!(recorded, None))
            .unwrap();
        app.release(&job).unwrap();
    }

    #[test]
    fn signal_and_settlement_are_serialized_between_threads() {
        use std::sync::mpsc;
        let root = tempfile::tempdir().unwrap();
        let app = app(root.path());
        let job = app.prepare(params(root.path())).unwrap().job;
        assert!(app.begin_exec(&job, "signal-race-attempt"));
        assert!(app.record_group(&job, 4242, "signal-race-attempt"));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (started_tx, started_rx) = mpsc::channel();
        let (settled_tx, settled_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            let app_ref = &app;
            let job_ref = &job;
            scope.spawn(move || {
                app_ref
                    .kill_with(job_ref, |recorded| {
                        assert_eq!(recorded, Some(4242));
                        entered_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                    })
                    .unwrap();
            });
            entered_rx.recv().unwrap();
            let app_ref = &app;
            let job_ref = &job;
            scope.spawn(move || {
                started_tx.send(()).unwrap();
                settled_tx
                    .send(app_ref.settle_exec(job_ref, "signal-race-attempt"))
                    .unwrap();
            });
            started_rx.recv().unwrap();
            let early = settled_rx.recv_timeout(Duration::from_millis(100));
            release_tx.send(()).unwrap();
            let premature = early.is_ok();
            let settled = match early {
                Ok(value) => value,
                Err(_) => settled_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            };
            assert!(
                !premature,
                "settlement retired the group before signal delivery returned"
            );
            assert!(settled);
        });
        app.kill_with(&job, |recorded| assert_eq!(recorded, None))
            .unwrap();
        app.release(&job).unwrap();
    }

    #[test]
    fn signal_rejects_invalid_binding_without_changing_the_job() {
        let root = tempfile::tempdir().unwrap();
        let app = app(root.path());
        let job = app.prepare(params(root.path())).unwrap().job;
        let mut foreign = job.clone();
        foreign.lease_id.push('x');
        let mut signalled = false;
        assert!(app.kill_with(&foreign, |_| signalled = true).is_err());
        assert!(!signalled);
        assert!(
            !app.jobs
                .lock()
                .unwrap()
                .get(&job.token)
                .unwrap()
                .kill_requested
        );
        app.release(&job).unwrap();
    }

    #[test]
    fn settled_job_never_signals_a_reused_process_group() {
        use std::os::unix::process::CommandExt;
        let root = tempfile::tempdir().unwrap();
        let app = app(root.path());
        let job = app.prepare(params(root.path())).unwrap().job;
        let mut unrelated = std::process::Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = i32::try_from(unrelated.id()).unwrap();
        assert!(app.begin_exec(&job, "old-attempt"));
        assert!(app.record_group(&job, pid, "old-attempt"));
        assert!(app.settle_exec(&job, "old-attempt"));
        app.kill(&job).unwrap();
        app.release(&job).unwrap();
        let still_alive = unrelated.try_wait().unwrap().is_none();
        if still_alive {
            unrelated.kill().unwrap();
        }
        let _ = unrelated.wait();
        assert!(
            still_alive,
            "settled group identity cannot authorize a later signal"
        );
    }

    #[test]
    fn tool_failure_wire_is_typed_and_redacted() {
        let root = tempfile::tempdir().unwrap();
        let app = app(root.path());
        let result = dispatch(
            &app,
            TOOL_PREPARE,
            serde_json::json!({"exports":"SECRET_CANARY"}),
        )
        .unwrap_err();
        let wire = helper_error_wire(&result);
        assert_eq!(wire["helper_error_v1"]["kind"], "denied");
        assert!(!wire.to_string().contains("SECRET_CANARY"));
    }

    #[test]
    fn existing_backend_error_keeps_all_state_and_allocation() {
        let owner = ExecutionOwner {
            session_id: "session".into(),
            executor_id: Some("executor".into()),
            turn_id: Some("turn".into()),
        };
        for (backend, expected_wire, proved_unstarted, expected_message) in [
            (
                BackendError::commit_unknown("operation", owner.clone(), "private detail")
                    .with_untrusted_detail()
                    .with_quarantine_recorded(),
                serde_json::json!({"helper_error_v1": {
                    "kind": "commit_unknown", "operation_id": "operation", "owner": owner
                }}),
                false,
                "private detail",
            ),
            (
                BackendError::cancelled_before_start()
                    .with_untrusted_detail()
                    .with_quarantine_recorded(),
                serde_json::json!({"helper_error_v1": {
                    "kind": "cancelled", "operation_id": null, "owner": null
                }}),
                true,
                "cancelled",
            ),
        ] {
            let backend = Box::new(backend);
            let original = std::ptr::from_ref(backend.as_ref());
            let failure = HelperFailure::from(HelperBackendError::from(backend));
            assert_eq!(helper_error_wire(&failure), expected_wire);
            let HelperFailure::Backend(HelperBackendError::Existing(preserved)) = failure else {
                panic!("external operation state was flattened");
            };
            assert!(std::ptr::eq(original, preserved.as_ref()));
            assert_eq!(preserved.message, expected_message);
            assert_eq!(preserved.proved_unstarted(), proved_unstarted);
            assert!(preserved.quarantine_recorded());
            assert_eq!(
                preserved.user_message(),
                if proved_unstarted {
                    "cancelled"
                } else {
                    "commit unknown for operation operation owned by session: write outcome is unconfirmed"
                }
            );
        }
    }

    #[test]
    fn prepare_sandbox_denial_preserves_wire_and_reserves_no_job() {
        let root = tempfile::tempdir().unwrap();
        let app = app(root.path());
        let mut request = params(root.path());
        request.sandbox = tools::SandboxWire::Required;
        let error = app.prepare(request).unwrap_err();
        assert_eq!(error.kind(), BackendErrorKind::Denied);
        assert_eq!(
            helper_error_wire(&error.into()),
            serde_json::json!({"helper_error_v1": {
                "kind": "denied", "operation_id": null, "owner": null
            }})
        );
        assert!(app.jobs.lock().unwrap().is_empty());
        assert_eq!(fs::read_dir(root.path().join("jobs")).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn helper_spawn_uses_the_checked_directory_when_path_is_swapped() {
        use std::os::unix::fs::symlink;
        use tokio::io::AsyncWriteExt;
        let private = tempfile::tempdir().unwrap();
        let trusted = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let trusted_root = fs::canonicalize(trusted.path()).unwrap();
        let outside_root = fs::canonicalize(outside.path()).unwrap();
        let work = trusted_root.join("work");
        let original = trusted_root.join("original");
        fs::create_dir(&work).unwrap();
        let job = private.path().join("job");
        fs::create_dir(&job).unwrap();
        let listener = tokio::net::UnixListener::bind(private.path().join("s")).unwrap();
        let gate = tokio::spawn(async move {
            let mut stream = accept_test_socket(&listener, "swapped_path_group").await;
            let line = read_test_socket_line(&mut stream, "swapped_path_group").await;
            let claim: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(claim["op"], "group");
            stream.write_all(b"{\"ok\":true}\n").await.unwrap();
        });
        let manifest = Manifest {
            lease_id: "lease".into(),
            owner: params(&work).owner,
            namespace: "remote".into(),
            token: "b".repeat(64),
            command: "printf SAFE > marker".into(),
            cwd: work.clone(),
            shell_cwd: work.clone(),
            trusted_roots: vec![trusted_root.clone()],
            trusted_root_identities: vec![trusted_root_identity(&trusted_root).unwrap()],
            env: Default::default(),
            deadline_ms: 2000,
            exports: String::new(),
            execution_attempt: "test".into(),
        };
        let result = run_manifest_with(private.path(), &job, &manifest, || {
            fs::rename(&work, &original).unwrap();
            symlink(&outside_root, &work).unwrap();
        })
        .await;
        gate.await.unwrap();
        assert!(
            !outside_root.join("marker").exists(),
            "a swapped path must not redirect the command outside trusted roots"
        );
        assert_eq!(result.unwrap(), 0);
        assert_eq!(fs::read(original.join("marker")).unwrap(), b"SAFE");
    }
}
