use std::collections::VecDeque;
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use protocol::ConversationItem;
use sampler::{scripted_handle, SamplingEvent, ScriptedProbe, ScriptedResponse};
use shell::{
    AgentHost, ChildConfigResolver, ChildSessionConfig, PersistedChildConfig, ReloadConfigError,
    RouteSnapshot, SessionHandle,
};
use tandrio::run_headless;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tools::{AgentControl, AgentSnapshotV2, AgentStatus, AtomicPermission, ForkTurns};

struct MemWrite(Arc<Mutex<Vec<u8>>>);

impl Write for MemWrite {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("buffer").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct DenyResolver;

#[async_trait]
impl ChildConfigResolver for DenyResolver {
    async fn resolve(
        &self,
        _saved: &PersistedChildConfig,
    ) -> Result<ChildSessionConfig, ReloadConfigError> {
        Err(ReloadConfigError::ConfigChanged)
    }
}

fn route() -> RouteSnapshot {
    RouteSnapshot {
        route_name: "startup".into(),
        model_id: "startup-model".into(),
        endpoint: sampler::EndpointUpdate {
            base_url: "https://example.invalid/v1".into(),
            api_key: None,
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: Vec::new(),
            query_params: Vec::new(),
            model: "startup-model".into(),
            context_window: 32_000,
            max_completion_tokens: 1_024,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            include_stream_options: true,
            accepts_images: true,
        },
        parallel_tool_calls: None,
        reasoning: false,
        startup_thinking: None,
        thinking_map: std::collections::BTreeMap::new(),
    }
}

fn completed(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: protocol::ConversationResponse::assistant(text, Vec::new()),
    }])
}

fn gated(release: Arc<Notify>, events: Vec<SamplingEvent>) -> ScriptedResponse {
    ScriptedResponse::Gated {
        started: Arc::new(Notify::new()),
        release,
        events,
    }
}

fn parent_error_event() -> SamplingEvent {
    SamplingEvent::Error {
        request_id: String::new(),
        error: sampler::SamplingError::Config {
            message: "parent sampler failed".into(),
        },
    }
}

async fn wait_submits(submits: &std::sync::atomic::AtomicU32) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while submits.load(std::sync::atomic::Ordering::SeqCst) < 1 {
        if std::time::Instant::now() > deadline {
            panic!("parent prompt did not sample");
        }
        tokio::task::yield_now().await;
    }
}

fn wiring(
    parent: ScriptedResponse,
    child_plans: Vec<Vec<ScriptedResponse>>,
    observer: impl Fn(&SessionHandle) + Send + Sync + 'static,
) -> (shell::SessionWiring, ScriptedProbe) {
    let (sampler, probe) = scripted_handle(vec![parent]);
    let plans = Arc::new(Mutex::new(VecDeque::from(child_plans)));
    let wiring = shell::SessionWiring::new(protocol::ProviderScope::new(
        protocol::ApiBackend::ChatCompletions,
        "startup",
        "startup-model",
    ))
    .with_active_route(route())
    .with_file_op_lock(tools::FileOpLock::new())
    .with_child_config_resolver(Arc::new(DenyResolver))
    .with_child_sampler_factory(move |_config| {
        let plan = plans
            .lock()
            .expect("plans")
            .pop_front()
            .unwrap_or_else(|| vec![ScriptedResponse::HangUntilCancel]);
        scripted_handle(plan).0
    })
    .with_child_observer(observer)
    .with_sampler_override(sampler);
    (wiring, probe)
}

async fn open_parent(dir: &Path, wiring: shell::SessionWiring) -> SessionHandle {
    let path = dir.join("cccccccc-cccc-4ccc-8ccc-ccccccccccc1.jsonl");
    let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
    std::fs::write(&path, format!("{system}\n")).unwrap();
    let sampler = shell::sampler_config_from_route(&route(), 85).expect("sampler");
    AgentHost::new_session_with_max_turns(
        dir.to_path_buf(),
        agent::AgentDefinition::builtin(),
        sampler,
        Arc::new(AtomicPermission::deny_by_default()),
        Some(path),
        None,
        wiring,
    )
    .await
    .expect("parent")
}

fn hold(
    started: Arc<Notify>,
    release: Arc<Notify>,
    fail_with: Option<String>,
) -> impl Fn(&SessionHandle) + Send + Sync {
    move |child| {
        child.set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            fail_with: fail_with.clone(),
        }));
    }
}

async fn wait_snapshot(
    control: &Arc<dyn AgentControl>,
    canonical_path: &str,
    pred: impl Fn(&AgentSnapshotV2) -> bool,
) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snaps = control.snapshots().await.expect("snapshots");
        if snaps
            .iter()
            .any(|row| row.canonical_path == canonical_path && pred(row))
        {
            return;
        }
        if std::time::Instant::now() > deadline {
            panic!("status for {canonical_path} stayed {snaps:?}");
        }
        tokio::task::yield_now().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_headless_shutdown() {
    let dir = tempfile::tempdir().expect("dir");
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let parent_release = Arc::new(Notify::new());
    let (wiring, probe) = wiring(
        ScriptedResponse::Gated {
            started: Arc::new(Notify::new()),
            release: Arc::clone(&parent_release),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("PARENT-FINAL", Vec::new()),
            }],
        },
        vec![vec![ScriptedResponse::HangUntilCancel]],
        hold(Arc::clone(&started), Arc::clone(&release), None),
    );
    let parent_started = {
        // The gated script notifies its own started handle. Recreate is not available,
        // so the probe submit count is the signal that the parent turn is in flight.
        Arc::clone(&probe.submits)
    };
    let handle = open_parent(dir.path(), wiring).await;
    let control = handle.agent_control().expect("control");
    let stdout_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let mut stdout = MemWrite(Arc::clone(&stdout_buf));
    let mut stderr = MemWrite(Arc::clone(&stderr_buf));
    let interrupt = CancellationToken::new();
    let task = tokio::spawn(async move {
        run_headless(
            handle,
            "parent-prompt-once".into(),
            &mut stdout,
            &mut stderr,
            interrupt,
        )
        .await
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while parent_started.load(std::sync::atomic::Ordering::SeqCst) < 1 {
        if std::time::Instant::now() > deadline {
            panic!("parent prompt did not sample");
        }
        tokio::task::yield_now().await;
    }
    let spawned = control
        .spawn_agent(
            "child",
            "child task".into(),
            None,
            ForkTurns::None,
            None,
            None,
            None,
            "call-1",
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    let stderr_text = || String::from_utf8(stderr_buf.lock().expect("stderr").clone()).unwrap();
    let stderr_deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !stderr_text().contains(&spawned.task_name) {
        if std::time::Instant::now() > stderr_deadline {
            panic!("stderr missing child id: {}", stderr_text());
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        probe.submits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "child lifecycle started another parent turn"
    );
    parent_release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("normal exit did not wait for resident cleanup");
    tokio::task::yield_now().await;
    assert!(!task.is_finished(), "headless returned before cleanup");
    release.notify_one();
    let code = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("join")
        .expect("task");
    assert_eq!(code, 0);
    let stdout = String::from_utf8(stdout_buf.lock().expect("stdout").clone()).unwrap();
    let stderr = stderr_text();
    assert_eq!(stdout, "PARENT-FINAL\n");
    assert!(!stdout.contains(&spawned.task_name), "{stdout}");
    assert!(stderr.contains(&spawned.task_name), "{stderr}");
    assert!(!control.has_open_agents());
    assert_eq!(probe.submits.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_headless_shutdown_on_error() {
    let dir = tempfile::tempdir().expect("dir");
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let parent_release = Arc::new(Notify::new());
    let (wiring, probe) = wiring(
        gated(Arc::clone(&parent_release), vec![parent_error_event()]),
        vec![vec![ScriptedResponse::HangUntilCancel]],
        hold(Arc::clone(&started), Arc::clone(&release), None),
    );
    let handle = open_parent(dir.path(), wiring).await;
    let control = handle.agent_control().expect("control");
    let stdout_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let mut stdout = MemWrite(Arc::clone(&stdout_buf));
    let mut stderr = MemWrite(Arc::clone(&stderr_buf));
    let task = tokio::spawn(async move {
        run_headless(
            handle,
            "parent-prompt-once".into(),
            &mut stdout,
            &mut stderr,
            CancellationToken::new(),
        )
        .await
    });
    wait_submits(&probe.submits).await;
    let spawned = control
        .spawn_agent(
            "child",
            "child task".into(),
            None,
            ForkTurns::None,
            None,
            None,
            None,
            "call-1",
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    wait_snapshot(&control, &spawned.task_name, |row| row.resident).await;
    parent_release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("error exit did not wait for resident cleanup");
    tokio::task::yield_now().await;
    assert!(!task.is_finished(), "error exit returned before cleanup");
    release.notify_one();
    let code = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("join")
        .expect("task");
    assert_ne!(code, 0);
    let stdout = String::from_utf8(stdout_buf.lock().expect("stdout").clone()).unwrap();
    let stderr = String::from_utf8(stderr_buf.lock().expect("stderr").clone()).unwrap();
    assert!(!stdout.contains("PARENT-FINAL"), "{stdout}");
    assert!(stderr.contains(&spawned.task_name), "{stderr}");
    assert!(!control.has_open_agents());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_headless_shutdown_on_interrupt() {
    let dir = tempfile::tempdir().expect("dir");
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (wiring, probe) = wiring(
        ScriptedResponse::HangUntilCancel,
        vec![vec![ScriptedResponse::HangUntilCancel]],
        hold(Arc::clone(&started), Arc::clone(&release), None),
    );
    let handle = open_parent(dir.path(), wiring).await;
    let control = handle.agent_control().expect("control");
    let stdout_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let mut stdout = MemWrite(Arc::clone(&stdout_buf));
    let mut stderr = MemWrite(Arc::clone(&stderr_buf));
    let interrupt = CancellationToken::new();
    let cancel = interrupt.clone();
    let task = tokio::spawn(async move {
        run_headless(
            handle,
            "parent-prompt-once".into(),
            &mut stdout,
            &mut stderr,
            interrupt,
        )
        .await
    });
    wait_submits(&probe.submits).await;
    let spawned = control
        .spawn_agent(
            "child",
            "child task".into(),
            None,
            ForkTurns::None,
            None,
            None,
            None,
            "call-1",
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    wait_snapshot(&control, &spawned.task_name, |row| row.resident).await;
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("interrupt exit did not wait for resident cleanup");
    tokio::task::yield_now().await;
    assert!(!task.is_finished(), "interrupt returned before cleanup");
    release.notify_one();
    let code = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("join")
        .expect("task");
    assert_ne!(code, 0);
    let stdout = String::from_utf8(stdout_buf.lock().expect("stdout").clone()).unwrap();
    let stderr = String::from_utf8(stderr_buf.lock().expect("stderr").clone()).unwrap();
    assert!(stdout.is_empty(), "{stdout}");
    assert!(stderr.contains(&spawned.task_name), "{stderr}");
    assert!(!control.has_open_agents());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_headless_shutdown_cleanup_failure() {
    let dir = tempfile::tempdir().expect("dir");
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    release.notify_one();
    let parent_release = Arc::new(Notify::new());
    let (wiring, probe) = wiring(
        gated(
            Arc::clone(&parent_release),
            vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("PARENT-FINAL", Vec::new()),
            }],
        ),
        vec![vec![ScriptedResponse::HangUntilCancel]],
        hold(
            Arc::clone(&started),
            Arc::clone(&release),
            Some("cleanup failed".into()),
        ),
    );
    let handle = open_parent(dir.path(), wiring).await;
    let control = handle.agent_control().expect("control");
    let stdout_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let mut stdout = MemWrite(Arc::clone(&stdout_buf));
    let mut stderr = MemWrite(Arc::clone(&stderr_buf));
    let task = tokio::spawn(async move {
        run_headless(
            handle,
            "parent-prompt-once".into(),
            &mut stdout,
            &mut stderr,
            CancellationToken::new(),
        )
        .await
    });
    wait_submits(&probe.submits).await;
    let spawned = control
        .spawn_agent(
            "child",
            "child task".into(),
            None,
            ForkTurns::None,
            None,
            None,
            None,
            "call-1",
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    wait_snapshot(&control, &spawned.task_name, |row| row.resident).await;
    parent_release.notify_one();
    let code = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("join")
        .expect("task");
    let stdout = String::from_utf8(stdout_buf.lock().expect("stdout").clone()).unwrap();
    let stderr = String::from_utf8(stderr_buf.lock().expect("stderr").clone()).unwrap();
    let _ = started;
    assert_ne!(code, 0, "{stderr}");
    assert_eq!(stdout, "PARENT-FINAL\n");
    assert!(
        stderr.contains(&spawned.task_name),
        "cleanup failure did not name the target\n{stderr}"
    );
    assert!(stderr.contains("subagent cleanup failed"), "{stderr}");
    assert!(!stderr.contains("sk-"), "{stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_headless_child_completion_does_not_start_parent_turn() {
    let dir = tempfile::tempdir().expect("dir");
    let parent_release = Arc::new(Notify::new());
    let (wiring, probe) = wiring(
        ScriptedResponse::Gated {
            started: Arc::new(Notify::new()),
            release: Arc::clone(&parent_release),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("PARENT-FINAL", Vec::new()),
            }],
        },
        vec![vec![completed("CHILD-NOT-STDOUT")]],
        |_child| {},
    );
    let submits = Arc::clone(&probe.submits);
    let handle = open_parent(dir.path(), wiring).await;
    let path = handle.session_path();
    let control = handle.agent_control().expect("control");
    let stdout_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let mut stdout = MemWrite(Arc::clone(&stdout_buf));
    let mut stderr = MemWrite(Arc::clone(&stderr_buf));
    let task = tokio::spawn(async move {
        run_headless(
            handle,
            "parent-prompt-once".into(),
            &mut stdout,
            &mut stderr,
            CancellationToken::new(),
        )
        .await
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while submits.load(std::sync::atomic::Ordering::SeqCst) < 1 {
        if std::time::Instant::now() > deadline {
            panic!("parent prompt did not sample");
        }
        tokio::task::yield_now().await;
    }
    let spawned = control
        .spawn_agent(
            "child",
            "child task".into(),
            None,
            ForkTurns::None,
            None,
            None,
            None,
            "call-1",
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    wait_snapshot(&control, &spawned.task_name, |row| {
        row.status == AgentStatus::Completed
    })
    .await;
    let stderr_text = || String::from_utf8(stderr_buf.lock().expect("stderr").clone()).unwrap();
    let stderr_deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !stderr_text().contains(&spawned.task_name) {
        if std::time::Instant::now() > stderr_deadline {
            panic!("stderr missing completed child: {}", stderr_text());
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(submits.load(std::sync::atomic::Ordering::SeqCst), 1);
    parent_release.notify_one();
    let code = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("join")
        .expect("task");
    assert_eq!(code, 0);
    let stdout = String::from_utf8(stdout_buf.lock().expect("stdout").clone()).unwrap();
    assert_eq!(stdout, "PARENT-FINAL\n");
    assert!(!stdout.contains("CHILD-NOT-STDOUT"), "{stdout}");
    let transcript = std::fs::read_to_string(&path).unwrap_or_default();
    assert_eq!(
        transcript.matches("parent-prompt-once").count(),
        1,
        "{transcript}"
    );
    assert_eq!(submits.load(std::sync::atomic::Ordering::SeqCst), 1);
}
