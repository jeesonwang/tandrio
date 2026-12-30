//! Helper-owned commands for remote workspaces without client terminals.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tools::{
    ensure_command_sandbox, BackendError, BackendErrorKind, BackendResult, BackendShell,
    CommandBackend, CommandExit, CommandHandle, CommandOutput, CommandSpec, HelperJobId,
    HelperJobStatus, OutputCursor, ReadonlyEnvPolicy,
};

use crate::client_terminal::{output_from_helper, TerminalHelper};
use crate::resources::{OwnedResource, ResourceCleanupError, ResourceLease, ResourceRegistry};
use crate::session::SessionPermit;
use crate::transport::ResourceOwner;

const POLL: Duration = Duration::from_millis(50);
const CLEANUP: Duration = Duration::from_secs(30);
const LIVE_LIMIT: usize = 32 * 1024;

type BoxedBackendResult<T> = Result<T, Box<BackendError>>;
type Signal<T> = watch::Sender<Option<BoxedBackendResult<T>>>;

struct Shared {
    helper: Arc<dyn TerminalHelper>,
    job: Mutex<Option<HelperJobId>>,
    started: Signal<()>,
    exit: Signal<CommandExit>,
    stop: CancellationToken,
    kill: CancellationToken,
    cleanup_lock: tokio::sync::Mutex<()>,
    cleaned: std::sync::atomic::AtomicBool,
}

pub(crate) struct RemoteHelperBackend {
    helper: Arc<dyn TerminalHelper>,
    registry: Arc<ResourceRegistry>,
    permit: Option<Arc<SessionPermit>>,
    start_timeout: Duration,
}

impl RemoteHelperBackend {
    pub(crate) fn new(
        helper: Arc<dyn TerminalHelper>,
        registry: Arc<ResourceRegistry>,
        permit: Option<Arc<SessionPermit>>,
        start_timeout: Duration,
    ) -> Self {
        Self {
            helper,
            registry,
            permit,
            start_timeout,
        }
    }
}

struct RemoteResource(Arc<Shared>);

#[async_trait]
impl OwnedResource for RemoteResource {
    async fn cleanup(&mut self) -> Result<(), ResourceCleanupError> {
        self.0.cleanup().await.map_err(|_| {
            ResourceCleanupError::unconfirmed("remote helper cleanup was not confirmed")
        })
    }
}

struct RemoteHandle {
    shared: Arc<Shared>,
    lease: Mutex<Option<ResourceLease>>,
}

#[async_trait]
impl CommandBackend for RemoteHelperBackend {
    fn accepts_shell_wrapper(&self) -> bool {
        false
    }

    fn shell_capability(&self) -> BackendShell {
        BackendShell::PosixSh {
            program: "/bin/sh".into(),
        }
    }

    fn readonly_env_policy(&self) -> ReadonlyEnvPolicy {
        ReadonlyEnvPolicy::CleanIsolated
    }

    fn checks_shell_dispatch_at_start(&self) -> bool {
        true
    }

    async fn spawn(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
    ) -> BackendResult<Arc<dyn CommandHandle>> {
        ensure_command_sandbox(&spec, false)?;
        if cancel.is_cancelled() {
            return Err(BackendError::cancelled());
        }
        let session = self
            .permit
            .as_ref()
            .map(|permit| permit.id())
            .filter(|id| !id.is_empty() && id != "pending")
            .unwrap_or_else(|| spec.owner.session_id.clone());
        let owner = ResourceOwner::new(self.registry.connection(), session);
        let shared = Arc::new(Shared {
            helper: self.helper.clone(),
            job: Mutex::new(None),
            started: watch::channel(None).0,
            exit: watch::channel(None).0,
            stop: cancel.child_token(),
            kill: CancellationToken::new(),
            cleanup_lock: tokio::sync::Mutex::new(()),
            cleaned: std::sync::atomic::AtomicBool::new(false),
        });
        let register = || {
            self.registry
                .register(owner, Box::new(RemoteResource(shared.clone())))
        };
        let lease = match &self.permit {
            Some(permit) => permit
                .while_live(register)
                .ok_or_else(BackendError::cancelled)?,
            None => register(),
        }
        .map_err(|_| BackendError::io("remote command registration failed"))?;
        let worker = shared.clone();
        let worker_cancel = cancel.clone();
        let permit = self.permit.clone();
        tokio::spawn(async move {
            supervise(worker, spec, worker_cancel, permit).await;
        });
        let mut started = shared.started.subscribe();
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Box::new(BackendError::cancelled())),
            result = tokio::time::timeout(self.start_timeout, wait_signal(&mut started)) => {
                result.unwrap_or_else(|_| {
                    Err(Box::new(BackendError::io("remote command start timed out")))
                })
            }
        };
        if let Err(err) = result {
            shared.stop.cancel();
            return Err(err.into());
        }
        Ok(Arc::new(RemoteHandle {
            shared,
            lease: Mutex::new(Some(lease)),
        }))
    }
}

#[async_trait]
impl CommandHandle for RemoteHandle {
    fn output_monitoring(&self) -> tools::OutputMonitoring {
        tools::OutputMonitoring::Stream
    }

    async fn output(&self, cursor: Option<OutputCursor>) -> BackendResult<CommandOutput> {
        let job = self
            .shared
            .job
            .lock()
            .expect("helper job")
            .clone()
            .ok_or_else(|| BackendError::io("remote helper job is unavailable"))?;
        let requested = cursor.unwrap_or(OutputCursor {
            stdout: 0,
            stderr: 0,
        });
        output_from_helper(self.shared.helper.output(&job, requested).await?, cursor)
            .map_err(BackendError::io)
    }

    async fn wait(&self) -> BackendResult<CommandExit> {
        wait_signal(&mut self.shared.exit.subscribe())
            .await
            .map_err(BackendError::from)
    }

    fn request_kill(&self) {
        self.shared.kill.cancel();
    }

    async fn kill(&self) -> BackendResult<()> {
        self.request_kill();
        self.wait().await.map(|_| ())
    }

    async fn release(&self) -> BackendResult<()> {
        self.shared.cleanup().await?;
        self.lease.lock().expect("helper lease").take();
        Ok(())
    }
}

async fn wait_signal<T: Clone>(
    rx: &mut watch::Receiver<Option<BoxedBackendResult<T>>>,
) -> BoxedBackendResult<T> {
    loop {
        if let Some(result) = rx.borrow_and_update().clone() {
            return result;
        }
        if rx.changed().await.is_err() {
            return Err(Box::new(BackendError::io(
                "remote command supervisor stopped",
            )));
        }
    }
}

impl Shared {
    async fn cleanup(&self) -> BoxedBackendResult<()> {
        use std::sync::atomic::Ordering;
        let _guard = self.cleanup_lock.lock().await;
        if self.cleaned.load(Ordering::Acquire) {
            return Ok(());
        }
        self.stop.cancel();
        let work = async {
            let started = wait_signal(&mut self.started.subscribe()).await;
            let job = self.job.lock().expect("helper job").clone();
            let Some(job) = job else {
                return match started {
                    Err(error)
                        if matches!(
                            error.kind(),
                            BackendErrorKind::Denied | BackendErrorKind::Unsupported
                        ) =>
                    {
                        Ok(())
                    }
                    _ => Err(Box::new(BackendError::io(
                        "remote helper preparation is unconfirmed",
                    ))),
                };
            };
            if !matches!(&*self.exit.borrow(), Some(Ok(_))) {
                let _ = self.helper.kill(&job).await;
                if started.is_ok() {
                    let _ = wait_signal(&mut self.exit.subscribe()).await;
                }
            }
            loop {
                match self.helper.release(&job).await {
                    Ok(()) => return Ok(()),
                    Err(_) => tokio::time::sleep(POLL).await,
                }
            }
        };
        let result = tokio::time::timeout(CLEANUP, work)
            .await
            .map_err(|_| BackendError::io("remote helper cleanup timed out"))?;
        if result.is_ok() {
            self.cleaned.store(true, Ordering::Release);
        }
        result
    }
}

async fn supervise(
    shared: Arc<Shared>,
    mut spec: CommandSpec,
    cancel: CancellationToken,
    permit: Option<Arc<SessionPermit>>,
) {
    let mut helper_spec = spec.clone();
    helper_spec.shell_dispatch_check = None;
    let prepared = match shared.helper.prepare(helper_spec).await {
        Ok(prepared) => prepared,
        Err(error) => {
            let error = Box::new(error);
            shared.started.send_replace(Some(Err(error.clone())));
            shared.exit.send_replace(Some(Err(error)));
            return;
        }
    };
    let job = prepared.job;
    *shared.job.lock().expect("helper job") = Some(job.clone());
    let mut admit = |enqueue: &mut dyn FnMut()| {
        let mut dispatch = || {
            if shared.stop.is_cancelled() {
                return Err(Box::new(BackendError::cancelled()));
            }
            spec.check_shell_dispatch()?;
            enqueue();
            Ok(())
        };
        match &permit {
            Some(permit) => permit
                .while_live(dispatch)
                .unwrap_or_else(|| Err(Box::new(BackendError::cancelled()))),
            None => dispatch(),
        }
    };
    if let Err(error) = shared
        .helper
        .start(&job, shared.stop.clone(), &mut admit)
        .await
    {
        let error = Box::new(error);
        shared.started.send_replace(Some(Err(error.clone())));
        shared.exit.send_replace(Some(Err(error)));
        return;
    }
    shared.started.send_replace(Some(Ok(())));
    let result = monitor(&shared, &spec, &job, &cancel).await;
    shared.exit.send_replace(Some(result));
}

async fn monitor(
    shared: &Shared,
    spec: &CommandSpec,
    job: &HelperJobId,
    cancel: &CancellationToken,
) -> BoxedBackendResult<CommandExit> {
    let mut cursor = OutputCursor {
        stdout: 0,
        stderr: 0,
    };
    let mut stdout_pending = Vec::new();
    let mut stderr_pending = Vec::new();
    let mut killed = false;
    let mut cancelled = false;
    loop {
        if !killed
            && (cancel.is_cancelled() || shared.kill.is_cancelled() || shared.stop.is_cancelled())
        {
            cancelled = cancel.is_cancelled() || shared.stop.is_cancelled();
            shared.helper.kill(job).await?;
            killed = true;
        }
        let state = shared.helper.status(job).await?;
        let output = shared.helper.output(job, cursor).await?;
        cursor = output.cursor;
        for (bytes, pending) in [
            (&output.stdout, &mut stdout_pending),
            (&output.stderr, &mut stderr_pending),
        ] {
            let text = decode_stream(bytes, pending, output.eof);
            if !bytes.is_empty() || !text.is_empty() {
                if !bytes.is_empty() {
                    if let Some(raw_log) = &spec.raw_log_sink {
                        raw_log(bytes);
                    }
                }
                if let Some(observer) = &spec.output_observer {
                    let delta = tools::ToolOutputDelta {
                        text: text.clone(),
                        bytes: Some(bytes.clone()),
                    };
                    let delivered = tokio::select! {
                        result = observer.send(delta) => result,
                        _ = cancel.cancelled() => false,
                        _ = shared.kill.cancelled() => false,
                        _ = shared.stop.cancelled() => false,
                    };
                    if !delivered {
                        if !killed {
                            shared.helper.kill(job).await?;
                        }
                        let error = if cancel.is_cancelled() || shared.stop.is_cancelled() {
                            BackendError::cancelled()
                        } else {
                            BackendError::io("remote command output could not be delivered")
                        };
                        return Err(Box::new(error));
                    }
                } else if let Some(stream) = &spec.byte_stream {
                    stream(bytes.clone(), text.clone());
                } else if let Some(stream) = &spec.stream {
                    if !text.is_empty() {
                        stream(text.clone());
                    }
                }
                if let Some(live) = &spec.live_output {
                    let mut live = live.lock().expect("live output");
                    if live.len() < LIVE_LIMIT {
                        let mut end = text.len().min(LIVE_LIMIT - live.len());
                        while !text.is_char_boundary(end) {
                            end -= 1;
                        }
                        live.push_str(&text[..end]);
                    }
                }
            }
        }
        if let HelperJobStatus::Exited { exit } = state {
            if !output.eof {
                continue;
            }
            let shell = if spec.capture_shell_state && exit.state_captured {
                Some(shared.helper.state(job).await?)
            } else {
                None
            };
            return Ok(CommandExit {
                code: exit.code,
                signal: exit.signal,
                timed_out: exit.timed_out,
                cancelled: cancelled && !exit.timed_out,
                shell,
            });
        }
        tokio::select! {
            _ = tokio::time::sleep(POLL) => {},
            _ = cancel.cancelled(), if !killed => {},
            _ = shared.kill.cancelled(), if !killed => {},
            _ = shared.stop.cancelled(), if !killed => {},
        }
    }
}

fn decode_stream(bytes: &[u8], pending: &mut Vec<u8>, eof: bool) -> String {
    pending.extend_from_slice(bytes);
    let mut output = String::new();
    loop {
        match std::str::from_utf8(pending) {
            Ok(text) => {
                output.push_str(text);
                pending.clear();
                break;
            }
            Err(error) => {
                let valid = error.valid_up_to();
                if valid > 0 {
                    output
                        .push_str(std::str::from_utf8(&pending[..valid]).expect("validated utf8"));
                    pending.drain(..valid);
                }
                match error.error_len() {
                    Some(len) => {
                        output.push('\u{fffd}');
                        pending.drain(..len);
                    }
                    None => break,
                }
            }
        }
    }
    if eof && !pending.is_empty() {
        output.push_str(&String::from_utf8_lossy(pending));
        pending.clear();
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::Notify;
    use tools::{
        ExecutionOwner, HelperExit, HelperOutput, PreparedShellJob, SandboxRequirement,
        ShellStateSnapshot,
    };

    struct HeldHelper {
        hold_prepare: bool,
        hold_admission: bool,
        hold_start: bool,
        entered: Notify,
        resume: Notify,
        starts: AtomicUsize,
        kills: AtomicUsize,
        releases: AtomicUsize,
        killed: AtomicBool,
    }
    #[async_trait]
    impl TerminalHelper for HeldHelper {
        async fn prepare(&self, spec: CommandSpec) -> BackendResult<PreparedShellJob> {
            assert!(spec.shell_dispatch_check.is_none());
            if self.hold_prepare {
                self.entered.notify_one();
                self.resume.notified().await;
            }
            Ok(PreparedShellJob {
                program: "helper".into(),
                args: vec![],
                cwd: spec.cwd,
                job: HelperJobId {
                    lease_id: "lease".into(),
                    owner: spec.owner,
                    namespace: "remote".into(),
                    token: "token".into(),
                },
            })
        }
        async fn start(
            &self,
            _: &HelperJobId,
            _: CancellationToken,
            admit: tools::CommandStartAdmission<'_>,
        ) -> BackendResult<()> {
            if self.hold_admission {
                self.entered.notify_one();
                self.resume.notified().await;
            }
            admit(&mut || {
                self.starts.fetch_add(1, Ordering::SeqCst);
            })
            .map_err(|err| *err)?;
            if self.hold_start {
                self.entered.notify_one();
                self.resume.notified().await;
            }
            Ok(())
        }
        async fn status(&self, _: &HelperJobId) -> BackendResult<HelperJobStatus> {
            if self.killed.load(Ordering::SeqCst) {
                Ok(HelperJobStatus::Exited {
                    exit: HelperExit {
                        code: None,
                        signal: Some(9),
                        timed_out: false,
                        state_captured: false,
                    },
                })
            } else {
                Ok(HelperJobStatus::Running)
            }
        }
        async fn output(
            &self,
            _: &HelperJobId,
            cursor: OutputCursor,
        ) -> BackendResult<HelperOutput> {
            Ok(HelperOutput {
                stdout: vec![],
                stderr: vec![],
                cursor,
                eof: true,
                snapshot: None,
            })
        }
        async fn state(&self, _: &HelperJobId) -> BackendResult<ShellStateSnapshot> {
            Ok(ShellStateSnapshot {
                cwd: PathBuf::from("/workspace"),
                exports: String::new(),
            })
        }
        async fn kill(&self, _: &HelperJobId) -> BackendResult<()> {
            self.kills.fetch_add(1, Ordering::SeqCst);
            self.killed.store(true, Ordering::SeqCst);
            Ok(())
        }
        async fn release(&self, _: &HelperJobId) -> BackendResult<()> {
            self.releases.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }
    fn spec() -> CommandSpec {
        CommandSpec::new(
            "true".into(),
            PathBuf::from("/workspace"),
            Default::default(),
            Duration::from_secs(5),
            ExecutionOwner {
                session_id: "session".into(),
                executor_id: None,
                turn_id: None,
            },
            SandboxRequirement::NotRequired,
        )
    }

    #[tokio::test]
    async fn cancelled_late_prepare_and_start_remain_owned_until_cleanup() {
        for hold_prepare in [true, false] {
            let helper = Arc::new(HeldHelper {
                hold_prepare,
                hold_admission: false,
                hold_start: !hold_prepare,
                entered: Notify::new(),
                resume: Notify::new(),
                starts: AtomicUsize::new(0),
                kills: AtomicUsize::new(0),
                releases: AtomicUsize::new(0),
                killed: AtomicBool::new(false),
            });
            let connection = crate::transport::ConnectionId::fresh();
            let registry = ResourceRegistry::new(connection, CancellationToken::new());
            let backend = Arc::new(RemoteHelperBackend::new(
                helper.clone(),
                registry.clone(),
                None,
                Duration::from_secs(5),
            ));
            let cancel = CancellationToken::new();
            let task = tokio::spawn({
                let backend = backend.clone();
                let cancel = cancel.clone();
                async move { backend.spawn(spec(), cancel).await }
            });
            tokio::time::timeout(Duration::from_secs(3), helper.entered.notified())
                .await
                .unwrap();
            assert_eq!(
                registry.live_count(),
                1,
                "owner exists before the pending RPC returns"
            );
            cancel.cancel();
            let result = tokio::time::timeout(Duration::from_secs(3), task)
                .await
                .unwrap()
                .unwrap();
            assert!(
                matches!(result, Err(ref error) if error.kind() == BackendErrorKind::Cancelled)
            );
            assert_eq!(
                registry.live_count(),
                1,
                "cancel alone cannot retire the owner"
            );
            assert_eq!(helper.releases.load(Ordering::SeqCst), 0);
            helper.resume.notify_one();
            tokio::time::timeout(Duration::from_secs(3), async {
                while registry.live_count() != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("late result must be actually cleaned");
            assert_eq!(
                helper.starts.load(Ordering::SeqCst),
                usize::from(!hold_prepare)
            );
            assert_eq!(helper.releases.load(Ordering::SeqCst), 1);
            assert!(helper.kills.load(Ordering::SeqCst) >= 1);
        }
    }

    #[tokio::test]
    async fn regression_stale_remote_start_check_releases_prepared_job_without_starting() {
        for hold_prepare in [true, false] {
            check_stale_remote_start(hold_prepare).await;
        }
    }

    async fn check_stale_remote_start(hold_prepare: bool) {
        let helper = Arc::new(HeldHelper {
            hold_prepare,
            hold_admission: !hold_prepare,
            hold_start: false,
            entered: Notify::new(),
            resume: Notify::new(),
            starts: AtomicUsize::new(0),
            kills: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
            killed: AtomicBool::new(false),
        });
        let registry = ResourceRegistry::new(
            crate::transport::ConnectionId::fresh(),
            CancellationToken::new(),
        );
        let backend = RemoteHelperBackend::new(
            helper.clone(),
            registry.clone(),
            None,
            Duration::from_secs(5),
        );
        let stale = Arc::new(AtomicBool::new(false));
        let checks = Arc::new(AtomicUsize::new(0));
        let mut spec = spec();
        spec.shell_dispatch_check = Some(Arc::new({
            let stale = stale.clone();
            let checks = checks.clone();
            move || {
                checks.fetch_add(1, Ordering::SeqCst);
                if stale.load(Ordering::SeqCst) {
                    tools::ShellDispatchCheck::Recheck
                } else {
                    tools::ShellDispatchCheck::Proceed
                }
            }
        }));
        let task = tokio::spawn(async move { backend.spawn(spec, CancellationToken::new()).await });
        tokio::time::timeout(Duration::from_secs(3), helper.entered.notified())
            .await
            .unwrap();
        assert_eq!(checks.load(Ordering::SeqCst), 0);
        stale.store(true, Ordering::SeqCst);
        helper.resume.notify_one();
        let result = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result, Err(ref err) if err.is_shell_dispatch_recheck()));
        tokio::time::timeout(Duration::from_secs(3), async {
            while registry.live_count() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(checks.load(Ordering::SeqCst), 1);
        assert_eq!(helper.starts.load(Ordering::SeqCst), 0);
        assert_eq!(helper.releases.load(Ordering::SeqCst), 1);
        assert!(
            !BackendError::conflict("shell approval changed before dispatch")
                .is_shell_dispatch_recheck()
        );
    }

    #[tokio::test]
    async fn missing_snapshot_preserves_error_and_live_owner() {
        let helper = Arc::new(HeldHelper {
            hold_prepare: false,
            hold_admission: false,
            hold_start: false,
            entered: Notify::new(),
            resume: Notify::new(),
            starts: AtomicUsize::new(0),
            kills: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
            killed: AtomicBool::new(false),
        });
        let registry = ResourceRegistry::new(
            crate::transport::ConnectionId::fresh(),
            CancellationToken::new(),
        );
        let backend = RemoteHelperBackend::new(
            helper.clone(),
            registry.clone(),
            None,
            Duration::from_secs(5),
        );
        let handle = backend
            .spawn(spec(), CancellationToken::new())
            .await
            .unwrap();
        let error = handle.output(None).await.unwrap_err();
        assert_eq!(error, BackendError::io("helper snapshot unavailable"));
        assert_eq!(registry.live_count(), 1);
        assert_eq!(helper.kills.load(Ordering::SeqCst), 0);
        assert_eq!(helper.releases.load(Ordering::SeqCst), 0);
        let cursor = OutputCursor {
            stdout: 7,
            stderr: 11,
        };
        let chunk = handle.output(Some(cursor)).await.unwrap();
        assert_eq!(chunk.cursor, cursor);
        assert_eq!(chunk.view, tools::OutputView::Chunk);
        handle.release().await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while registry.live_count() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("release must actually retire the owner");
        assert_eq!(registry.live_count(), 0);
        assert_eq!(helper.releases.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn stream_decoder_preserves_split_utf8() {
        let mut pending = Vec::new();
        assert_eq!(decode_stream(&[0xe4], &mut pending, false), "");
        assert_eq!(decode_stream(&[0xbd], &mut pending, false), "");
        assert_eq!(decode_stream(&[0xa0, b'!'], &mut pending, true), "你!");
        assert!(pending.is_empty());
    }

    #[tokio::test]
    async fn remote_helper_and_client_terminal_report_expected_capabilities_and_gate_state_captured(
    ) {
        struct UncapturedStateHelper {
            state_calls: AtomicUsize,
        }
        #[async_trait]
        impl TerminalHelper for UncapturedStateHelper {
            async fn prepare(&self, spec: CommandSpec) -> BackendResult<PreparedShellJob> {
                Ok(PreparedShellJob {
                    program: "helper".into(),
                    args: vec![],
                    cwd: spec.cwd,
                    job: HelperJobId {
                        lease_id: "lease".into(),
                        owner: spec.owner,
                        namespace: "remote".into(),
                        token: "token".into(),
                    },
                })
            }
            async fn start(
                &self,
                _: &HelperJobId,
                _: CancellationToken,
                admit: tools::CommandStartAdmission<'_>,
            ) -> BackendResult<()> {
                admit(&mut || {}).map_err(|err| *err)
            }
            async fn status(&self, _: &HelperJobId) -> BackendResult<HelperJobStatus> {
                Ok(HelperJobStatus::Exited {
                    exit: HelperExit {
                        code: Some(0),
                        signal: None,
                        timed_out: false,
                        state_captured: false,
                    },
                })
            }
            async fn output(
                &self,
                _: &HelperJobId,
                cursor: OutputCursor,
            ) -> BackendResult<HelperOutput> {
                Ok(HelperOutput {
                    stdout: vec![],
                    stderr: vec![],
                    cursor,
                    eof: true,
                    snapshot: None,
                })
            }
            async fn state(&self, _: &HelperJobId) -> BackendResult<tools::ShellStateSnapshot> {
                self.state_calls.fetch_add(1, Ordering::SeqCst);
                Ok(tools::ShellStateSnapshot {
                    cwd: std::path::PathBuf::from("/"),
                    exports: String::new(),
                })
            }
            async fn kill(&self, _: &HelperJobId) -> BackendResult<()> {
                Ok(())
            }
            async fn release(&self, _: &HelperJobId) -> BackendResult<()> {
                Ok(())
            }
        }

        let helper = Arc::new(UncapturedStateHelper {
            state_calls: AtomicUsize::new(0),
        });
        let registry = ResourceRegistry::new(
            crate::transport::ConnectionId::fresh(),
            CancellationToken::new(),
        );
        let backend = RemoteHelperBackend::new(
            helper.clone(),
            registry.clone(),
            None,
            Duration::from_secs(5),
        );
        assert_eq!(
            backend.shell_capability(),
            tools::BackendShell::PosixSh {
                program: "/bin/sh".into()
            }
        );
        assert_eq!(
            backend.readonly_env_policy(),
            tools::ReadonlyEnvPolicy::CleanIsolated
        );

        let mut s = spec();
        s.capture_shell_state = true;
        let handle = backend.spawn(s, CancellationToken::new()).await.unwrap();
        let exit = handle.wait().await.unwrap();
        assert!(exit.shell.is_none());
        assert_eq!(helper.state_calls.load(Ordering::SeqCst), 0);
        handle.release().await.unwrap();
    }

    #[tokio::test]
    async fn remote_helper_streams_chunks_to_raw_log_sink() {
        struct ChunkHelper;
        #[async_trait]
        impl TerminalHelper for ChunkHelper {
            async fn prepare(&self, spec: CommandSpec) -> BackendResult<PreparedShellJob> {
                Ok(PreparedShellJob {
                    program: "helper".into(),
                    args: vec![],
                    cwd: spec.cwd,
                    job: HelperJobId {
                        lease_id: "lease".into(),
                        owner: spec.owner,
                        namespace: "remote".into(),
                        token: "token".into(),
                    },
                })
            }
            async fn start(
                &self,
                _: &HelperJobId,
                _: CancellationToken,
                admit: tools::CommandStartAdmission<'_>,
            ) -> BackendResult<()> {
                admit(&mut || {}).map_err(|err| *err)
            }
            async fn status(&self, _: &HelperJobId) -> BackendResult<HelperJobStatus> {
                Ok(HelperJobStatus::Exited {
                    exit: HelperExit {
                        code: Some(0),
                        signal: None,
                        timed_out: false,
                        state_captured: false,
                    },
                })
            }
            async fn output(
                &self,
                _: &HelperJobId,
                cursor: OutputCursor,
            ) -> BackendResult<HelperOutput> {
                if cursor.stdout == 0 {
                    Ok(HelperOutput {
                        stdout: b"hello-".to_vec(),
                        stderr: b"err!".to_vec(),
                        cursor: OutputCursor {
                            stdout: 6,
                            stderr: 4,
                        },
                        eof: true,
                        snapshot: None,
                    })
                } else {
                    Ok(HelperOutput {
                        stdout: vec![],
                        stderr: vec![],
                        cursor,
                        eof: true,
                        snapshot: None,
                    })
                }
            }
            async fn state(&self, _: &HelperJobId) -> BackendResult<tools::ShellStateSnapshot> {
                unreachable!()
            }
            async fn kill(&self, _: &HelperJobId) -> BackendResult<()> {
                Ok(())
            }
            async fn release(&self, _: &HelperJobId) -> BackendResult<()> {
                Ok(())
            }
        }

        let registry = ResourceRegistry::new(
            crate::transport::ConnectionId::fresh(),
            CancellationToken::new(),
        );
        let backend = RemoteHelperBackend::new(
            Arc::new(ChunkHelper),
            registry,
            None,
            Duration::from_secs(5),
        );
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let sink_buf = Arc::clone(&captured);
        let mut s = spec();
        s.raw_log_sink = Some(Arc::new(move |chunk: &[u8]| {
            sink_buf.lock().unwrap().extend_from_slice(chunk);
        }));
        let handle = backend.spawn(s, CancellationToken::new()).await.unwrap();
        let exit = handle.wait().await.unwrap();
        assert_eq!(exit.code, Some(0));
        let recorded = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        assert!(recorded.contains("hello-"), "{recorded}");
        assert!(recorded.contains("err!"), "{recorded}");
        handle.release().await.unwrap();
    }
}
