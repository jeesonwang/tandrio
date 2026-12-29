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
    RouteSnapshot, SessionEvent, SessionHandle,
};
use tandrio::{run_headless, run_headless_with_event_observer, HeadlessPermission};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tools::{AgentControl, AgentSnapshot, AgentStatus, AtomicPermission, ForkTurns};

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
            header_values: Default::default(),
            command_cwd: None,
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
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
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
    pred: impl Fn(&AgentSnapshot) -> bool,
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
async fn subagent_headless_shutdown_reports_unfinished_child() {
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
            Some(ForkTurns::None),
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
    assert_eq!(code, 1);
    let stdout = String::from_utf8(stdout_buf.lock().expect("stdout").clone()).unwrap();
    let stderr = stderr_text();
    assert!(
        stderr.contains("unfinished subagent work when headless shutdown began"),
        "{stderr}"
    );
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
            Some(ForkTurns::None),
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
            Some(ForkTurns::None),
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
            Some(ForkTurns::None),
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
            Some(ForkTurns::None),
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

fn completed_calls(calls: Vec<(&str, &str, serde_json::Value)>) -> ScriptedResponse {
    let tool_calls = calls
        .into_iter()
        .map(|(id, name, args)| protocol::ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: args.to_string(),
        })
        .collect();
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: protocol::ConversationResponse::assistant("", tool_calls),
    }])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_unconfirmed_grandchild_cleanup_prints_path_to_stderr_and_exits_nonzero_while_keeping_stdout_clean(
) {
    let dir = tempfile::tempdir().expect("dir");
    let root_path = dir
        .path()
        .join("cccccccc-cccc-4ccc-8ccc-ccccccccccc9.jsonl");
    let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
    std::fs::write(&root_path, format!("{system}\n")).unwrap();

    let (parent_sampler, _parent_probe) = scripted_handle(vec![
        completed_calls(vec![(
            "c-root-bash",
            "bash",
            serde_json::json!({
                "command": "printf 'root-task-ok\\n'",
                "block_until_ms": 0
            }),
        )]),
        completed_calls(vec![(
            "c-spawn-build",
            "spawn_agent",
            serde_json::json!({
                "task_name": "build",
                "message": "spawn recovery and finish",
                "agent_type": "default",
                "fork_turns": "none"
            }),
        )]),
        completed_calls(vec![(
            "c-wait-build",
            "wait_agent",
            serde_json::json!({
                "timeout_ms": 10_000
            }),
        )]),
        completed("ROOT_FINAL_TEXT"),
    ]);

    let child_plans = Arc::new(Mutex::new(VecDeque::from(vec![
        // Child 1: /root/build
        vec![
            completed_calls(vec![(
                "c-spawn-recovery",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "recovery",
                    "message": "run recovery check",
                    "agent_type": "default",
                    "fork_turns": "none"
                }),
            )]),
            completed_calls(vec![(
                "c-wait-recovery",
                "wait_agent",
                serde_json::json!({
                    "timeout_ms": 10_000
                }),
            )]),
            completed("BUILD_FINAL_TEXT"),
        ],
        // Child 2: /root/build/recovery
        vec![
            completed_calls(vec![(
                "c-recovery-list",
                "list_dir",
                serde_json::json!({ "file_path": "." }),
            )]),
            completed("RECOVERY_FINAL_TEXT"),
        ],
    ])));

    let child_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let recovery_hold_started = Arc::new(Notify::new());
    let recovery_hold_release = Arc::new(Notify::new());
    recovery_hold_release.notify_one();

    let wiring = shell::SessionWiring::new(protocol::ProviderScope::new(
        protocol::ApiBackend::ChatCompletions,
        "startup",
        "startup-model",
    ))
    .with_active_route(route())
    .with_file_op_lock(tools::FileOpLock::new())
    .with_child_config_resolver(Arc::new(DenyResolver))
    .with_child_sampler_factory(move |_config| {
        let plan = child_plans
            .lock()
            .expect("plans")
            .pop_front()
            .unwrap_or_else(|| vec![ScriptedResponse::HangUntilCancel]);
        scripted_handle(plan).0
    })
    .with_child_observer({
        let child_count = Arc::clone(&child_count);
        let recovery_hold_started = Arc::clone(&recovery_hold_started);
        let recovery_hold_release = Arc::clone(&recovery_hold_release);
        move |child| {
            let idx = child_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if idx == 1 {
                child.set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
                    started: Arc::clone(&recovery_hold_started),
                    release: Arc::clone(&recovery_hold_release),
                    fail_with: Some("recovery cleanup failed".into()),
                }));
            }
        }
    })
    .with_sampler_override(parent_sampler);

    let sampler = shell::sampler_config_from_route(&route(), 85).expect("sampler");
    let handle = AgentHost::new_session_with_max_turns(
        dir.path().to_path_buf(),
        sampler,
        Arc::new(HeadlessPermission::new(true)),
        Some(root_path),
        None,
        wiring,
    )
    .await
    .expect("parent");
    let root_session_id = handle.session_id();

    let root_cleanup_started = Arc::new(Notify::new());
    let root_cleanup_release = Arc::new(Notify::new());
    root_cleanup_release.notify_one();
    handle.set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
        started: Arc::clone(&root_cleanup_started),
        release: Arc::clone(&root_cleanup_release),
        fail_with: None,
    }));

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut captured_events = Vec::new();
    let code = run_headless_with_event_observer(
        handle,
        "run 3-level tree".into(),
        &mut stdout,
        &mut stderr,
        CancellationToken::new(),
        |event| captured_events.push(event.clone()),
    )
    .await;

    let stdout_str = String::from_utf8(stdout).unwrap();
    let stderr_str = String::from_utf8(stderr).unwrap();

    assert_eq!(
        code, 1,
        "unconfirmed grandchild cleanup must exit 1; stderr:\n{stderr_str}"
    );
    assert_eq!(stdout_str, "ROOT_FINAL_TEXT\n");
    assert!(!stdout_str.contains("BUILD_FINAL_TEXT"), "{stdout_str}");
    assert!(!stdout_str.contains("RECOVERY_FINAL_TEXT"), "{stdout_str}");
    assert!(!stdout_str.contains("root-task-ok"), "{stdout_str}");

    assert!(
        stderr_str.contains("/root/build/recovery"),
        "stderr must name unconfirmed grandchild /root/build/recovery:\n{stderr_str}"
    );
    assert!(
        stderr_str.contains("subagent /root/build "),
        "stderr must emit canonical path diagnostics for /root/build:\n{stderr_str}"
    );
    assert!(
        stderr_str.contains("subagent /root/build/recovery "),
        "stderr must emit canonical path diagnostics for /root/build/recovery:\n{stderr_str}"
    );
    // In unified shutdown_tree_with_report(), failure report is emitted cleanly without
    // double-running shutdown_subagents() + shutdown_with_report() and emitting duplicate
    // "session shutdown failed:" after "subagent cleanup failed:".
    assert!(
        stderr_str.contains("subagent cleanup failed"),
        "stderr must report subagent cleanup failure:\n{stderr_str}"
    );
    assert!(
        !stderr_str.contains("session shutdown failed:"),
        "unified shutdown_tree_with_report must not emit duplicate session shutdown failed line:\n{stderr_str}"
    );

    // Verify AgentSnapshot fields on captured SubagentUpdated events.
    let recovery_snapshot = captured_events
        .iter()
        .rev()
        .find_map(|ev| match ev {
            SessionEvent::SubagentUpdated { snapshot }
                if snapshot.canonical_path == "/root/build/recovery" =>
            {
                Some(snapshot.clone())
            }
            _ => None,
        })
        .expect("expected SubagentUpdated AgentSnapshot for /root/build/recovery");
    assert_eq!(recovery_snapshot.root_session_id, root_session_id);
    assert!(!recovery_snapshot.parent_session_id.is_empty());
    assert_eq!(recovery_snapshot.task_name, "recovery");
    assert_eq!(recovery_snapshot.role_name, "default");
    assert!(recovery_snapshot.last_turn_id.is_some());

    tokio::time::timeout(Duration::from_secs(1), recovery_hold_started.notified())
        .await
        .expect("grandchild ShutdownTestHold must have been reached");
    tokio::time::timeout(Duration::from_secs(1), root_cleanup_started.notified())
        .await
        .expect("root local cleanup must run in the same unified shutdown_tree_with_report pass");

    // Verify captured SessionEvent stream has complete AgentEventCorrelation fields on
    // TaskStarted and SubagentTranscript.
    let task_started_corrs: Vec<_> = captured_events
        .iter()
        .filter_map(|ev| match ev {
            SessionEvent::TaskStarted {
                tool_call_id,
                correlation,
                ..
            } if tool_call_id.as_deref() == Some("c-root-bash") => Some(correlation.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        task_started_corrs.len(),
        1,
        "expected one TaskStarted for root bash call"
    );
    let root_corr = task_started_corrs[0]
        .as_ref()
        .expect("TaskStarted must carry complete AgentEventCorrelation");
    assert_eq!(root_corr.root_session_id, root_session_id);
    assert_eq!(root_corr.parent_session_id, None);
    assert_eq!(root_corr.session_id, root_session_id);
    assert_eq!(root_corr.agent_path, "/root");
    assert!(root_corr
        .turn_id
        .as_deref()
        .is_some_and(|id| !id.is_empty()));
    assert_eq!(root_corr.tool_call_id.as_deref(), Some("c-root-bash"));

    let build_corr = captured_events
        .iter()
        .find_map(|ev| match ev {
            SessionEvent::SubagentTranscript {
                correlation, event, ..
            } if correlation.agent_path == "/root/build"
                && matches!(
                    event.as_ref(),
                    SessionEvent::ToolStarted { call_id, .. } if call_id == "c-spawn-recovery"
                ) =>
            {
                Some(correlation.clone())
            }
            _ => None,
        })
        .expect("expected SubagentTranscript ToolStarted for /root/build");
    assert_eq!(build_corr.root_session_id, root_session_id);
    assert_eq!(
        build_corr.parent_session_id.as_deref(),
        Some(root_session_id.as_str())
    );
    assert!(!build_corr.session_id.is_empty());
    assert_ne!(build_corr.session_id, root_session_id);
    assert!(build_corr
        .turn_id
        .as_deref()
        .is_some_and(|id| !id.is_empty()));
    assert_eq!(build_corr.tool_call_id.as_deref(), Some("c-spawn-recovery"));

    let recovery_corr = captured_events
        .iter()
        .find_map(|ev| match ev {
            SessionEvent::SubagentTranscript {
                correlation, event, ..
            } if correlation.agent_path == "/root/build/recovery"
                && matches!(
                    event.as_ref(),
                    SessionEvent::ToolStarted { call_id, .. } if call_id == "c-recovery-list"
                ) =>
            {
                Some(correlation.clone())
            }
            _ => None,
        })
        .expect("expected SubagentTranscript ToolStarted for /root/build/recovery");
    assert_eq!(recovery_corr.root_session_id, root_session_id);
    assert_eq!(
        recovery_corr.parent_session_id.as_deref(),
        Some(build_corr.session_id.as_str())
    );
    assert!(!recovery_corr.session_id.is_empty());
    assert_ne!(recovery_corr.session_id, build_corr.session_id);
    assert!(recovery_corr
        .turn_id
        .as_deref()
        .is_some_and(|id| !id.is_empty()));
    assert_eq!(
        recovery_corr.tool_call_id.as_deref(),
        Some("c-recovery-list")
    );
}
