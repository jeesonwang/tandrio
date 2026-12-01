use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use acp::{
    CommandExecutor, ConfigCapabilities, ConfigView, ContentNormalizer, InputCapabilities,
    ProtocolFlavor, ServerLimits, SessionFactory, SessionLifecycleService, SessionStorageLayout,
    ShellSessionFactory, WireContent,
};
use async_trait::async_trait;
use chat::ClientContentStore;
use protocol::{ApiBackend, AuthScheme, ContentBudget, ConversationItem, ThinkingLevel};
use sampler::EndpointUpdate;
use serde_json::{json, Value};
use shell::{CommittedConfig, PermissionMode, RouteSnapshot, SmallModelRoute};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;
use tools::{
    BackendOperationContext, BackendResult, DirectoryEntry, FileBackend, FileIntent, PathIdentity,
    TextRevision, TextSnapshot, WriteGuarantee, WritePrecondition, WriteReceipt,
};

mod common;
use common::runtime::AcpTestRig;

struct ScriptedHttpReply {
    delay: Duration,
    body: String,
}

struct MockClassifierServer {
    url: String,
    hits: AtomicUsize,
    bodies: Mutex<Vec<String>>,
    replies: Mutex<VecDeque<ScriptedHttpReply>>,
}

impl MockClassifierServer {
    async fn spawn(replies: impl IntoIterator<Item = ScriptedHttpReply>) -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = Arc::new(Self {
            url: format!("http://127.0.0.1:{port}/v1"),
            hits: AtomicUsize::new(0),
            bodies: Mutex::new(Vec::new()),
            replies: Mutex::new(replies.into_iter().collect()),
        });
        let serve = Arc::clone(&server);
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let srv = Arc::clone(&serve);
                tokio::spawn(async move {
                    let _ = handle_sse_http(socket, srv).await;
                });
            }
        });
        server
    }

    fn hit_count(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    fn recorded_bodies(&self) -> Vec<String> {
        self.bodies.lock().unwrap().clone()
    }
}

fn chat_text_sse(text: &str) -> String {
    let chunk = json!({
        "choices": [{
            "index": 0,
            "delta": {"content": text},
            "finish_reason": Value::Null
        }]
    });
    format!(
        "data: {chunk}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
    )
}

fn chat_tool_call_sse(id: &str, name: &str, arguments: &str) -> String {
    let chunk = json!({
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": id,
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": arguments
                    }
                }]
            },
            "finish_reason": Value::Null
        }]
    });
    format!(
        "data: {chunk}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
    )
}

async fn handle_sse_http(
    socket: TcpStream,
    server: Arc<MockClassifierServer>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(socket);
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            return Ok(());
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        headers.push(line);
    }
    let content_length = headers
        .iter()
        .find_map(|h| {
            h.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .and_then(|v| v.trim().parse::<usize>().ok())
        })
        .unwrap_or(0);
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).await?;
    }
    server.hits.fetch_add(1, Ordering::SeqCst);
    server
        .bodies
        .lock()
        .unwrap()
        .push(String::from_utf8_lossy(&body).into_owned());
    let next = server
        .replies
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| ScriptedHttpReply {
            delay: Duration::ZERO,
            body: chat_text_sse("ok"),
        });
    if !next.delay.is_zero() {
        tokio::time::sleep(next.delay).await;
    }
    let mut socket = reader.into_inner();
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        next.body.len(),
        next.body
    );
    socket.write_all(response.as_bytes()).await?;
    socket.shutdown().await
}

fn route_for(provider: &str, model: &str, url: &str) -> RouteSnapshot {
    RouteSnapshot {
        route_name: provider.into(),
        model_id: model.into(),
        endpoint: EndpointUpdate {
            base_url: url.into(),
            api_key: None,
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::None,
            headers: vec![],
            query_params: vec![],
            model: model.into(),
            context_window: 32000,
            max_completion_tokens: 4000,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            include_stream_options: true,
            accepts_images: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
        },
        reasoning: true,
        parallel_tool_calls: None,
        startup_thinking: Some(ThinkingLevel::High),
        thinking_map: std::collections::BTreeMap::from([
            (ThinkingLevel::Low, "low".into()),
            (ThinkingLevel::Medium, "medium".into()),
            (ThinkingLevel::High, "high".into()),
        ]),
    }
}

struct MockRemoteWorkspaceBackend {
    root: PathBuf,
    files: Mutex<std::collections::BTreeMap<PathBuf, String>>,
    resolve_calls: AtomicUsize,
    resolve_for_create_calls: AtomicUsize,
}

impl MockRemoteWorkspaceBackend {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            files: Mutex::new(std::collections::BTreeMap::new()),
            resolve_calls: AtomicUsize::new(0),
            resolve_for_create_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl FileBackend for MockRemoteWorkspaceBackend {
    fn authority(&self) -> tools::BackendAuthorityId {
        "remote-mock".into()
    }

    fn supports_conditional_create(&self) -> bool {
        true
    }

    async fn resolve(
        &self,
        path: &Path,
        _intent: FileIntent,
        _op: &BackendOperationContext,
    ) -> BackendResult<PathIdentity> {
        self.resolve_calls.fetch_add(1, Ordering::SeqCst);
        let logical = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        };
        Ok(PathIdentity {
            authority: self.authority(),
            namespace: "remote-ssh".into(),
            verified: logical.display().to_string(),
            logical_path: logical,
        })
    }

    async fn resolve_for_create(
        &self,
        path: &Path,
        op: &BackendOperationContext,
    ) -> BackendResult<PathIdentity> {
        self.resolve_for_create_calls.fetch_add(1, Ordering::SeqCst);
        self.resolve(path, FileIntent::Write, op).await
    }

    async fn is_absent_for_write(
        &self,
        path: &PathIdentity,
        _op: &BackendOperationContext,
    ) -> BackendResult<bool> {
        Ok(!self.files.lock().unwrap().contains_key(&path.logical_path))
    }

    async fn read_text(
        &self,
        path: &PathIdentity,
        _op: &BackendOperationContext,
    ) -> BackendResult<TextSnapshot> {
        match self.files.lock().unwrap().get(&path.logical_path).cloned() {
            Some(text) => Ok(TextSnapshot::Present {
                text,
                revision: TextRevision {
                    token: "rev-1".into(),
                },
            }),
            None => Ok(TextSnapshot::Missing),
        }
    }

    async fn write_text(
        &self,
        path: &PathIdentity,
        text: &str,
        _precondition: WritePrecondition,
        _op: &BackendOperationContext,
    ) -> BackendResult<WriteReceipt> {
        self.files
            .lock()
            .unwrap()
            .insert(path.logical_path.clone(), text.to_string());
        Ok(WriteReceipt {
            operation_id: "op-1".into(),
            after: Some(TextSnapshot::Present {
                text: text.to_string(),
                revision: TextRevision {
                    token: "rev-2".into(),
                },
            }),
            after_invalid: false,
            guarantee: WriteGuarantee::Atomic,
        })
    }

    async fn read_binary(
        &self,
        _path: &PathIdentity,
        _op: &BackendOperationContext,
    ) -> BackendResult<Vec<u8>> {
        Err(tools::BackendError::unsupported("binary unsupported"))
    }

    async fn list_dir(
        &self,
        _path: &PathIdentity,
        _op: &BackendOperationContext,
    ) -> BackendResult<Vec<DirectoryEntry>> {
        Ok(Vec::new())
    }
}

struct RemoteTestFactory {
    inner: ShellSessionFactory,
    remote_backend: Arc<MockRemoteWorkspaceBackend>,
}

#[async_trait]
impl SessionFactory for RemoteTestFactory {
    async fn prepare(
        &self,
        start: &acp::SessionStart,
        bindings: &acp::SessionBindings,
    ) -> acp::AcpResult<()> {
        self.inner.prepare(start, bindings).await
    }

    async fn create(
        &self,
        start: acp::SessionStart,
        mut bindings: acp::SessionBindings,
    ) -> acp::AcpResult<acp::RuntimeSession> {
        bindings.backends.files = Arc::clone(&self.remote_backend) as Arc<dyn FileBackend>;
        bindings.backends.discovery_files =
            Arc::clone(&self.remote_backend) as Arc<dyn FileBackend>;
        self.inner.create(start, bindings).await
    }

    async fn catalog(&self, context: &acp::FactoryContext) -> acp::AcpResult<Vec<RouteSnapshot>> {
        self.inner.catalog(context).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acp_projects_small_model_separates_attachments_and_verifies_remote_edits() {
    // 1. ConfigView::from_runtime & ConfigView::change for "auto" mode and "auto" effort
    let route = route_for("provider/a", "main-model", "https://example.test/v1");
    let committed = CommittedConfig {
        revision: 1,
        active_turn: None,
        route: route.clone(),
        routes: vec![route.clone()],
        effort: Some(ThinkingLevel::High),
        effort_auto: true,
        mode: PermissionMode::Auto,
        context_window: 32000,
        max_output: 4000,
        compact_threshold: 85,
        unavailable_providers: std::collections::BTreeSet::new(),
    };
    let view = ConfigView::from_runtime(&committed, ConfigCapabilities::default());
    let wire = serde_json::to_value(&view.v1_options).unwrap();
    let mode_opt = wire
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "mode")
        .unwrap();
    assert_eq!(mode_opt["currentValue"], "auto");
    assert!(
        mode_opt["options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["value"] == "auto" && o["name"] == "Auto approve"),
        "mode options must expose auto: {mode_opt}"
    );
    let effort_opt = wire
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "effort")
        .unwrap();
    assert_eq!(effort_opt["currentValue"], "auto");
    assert!(
        effort_opt["options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["value"] == "auto"),
        "effort options must expose auto: {effort_opt}"
    );
    assert!(matches!(
        ConfigView::change("mode", "auto").unwrap(),
        shell::SessionConfigChange::PermissionMode(PermissionMode::Auto)
    ));
    assert!(matches!(
        ConfigView::change("effort", "auto").unwrap(),
        shell::SessionConfigChange::EffortAuto(true)
    ));

    // 2. CommandExecutor /auto and /effort auto
    let mut rig = AcpTestRig::start_with_routes(ProtocolFlavor::V2, route.clone(), vec![]).await;
    assert!(rig.initialize().await.get("result").is_some());
    let created = rig
        .call("session/new", json!({"cwd": rig.cwd(), "mcpServers": []}))
        .await;
    let session_id = created["result"]["sessionId"].as_str().unwrap().to_string();
    let service: SessionLifecycleService = rig.gateway().lifecycle();
    let cell = service.session(&session_id).unwrap();
    let executor = CommandExecutor::from_service(service);

    let auto_res = executor.execute("/auto", &cell).await.unwrap();
    assert_eq!(auto_res.text(), "permission mode auto");
    let snap = cell.handle().config_snapshot().await.unwrap();
    assert_eq!(snap.mode, PermissionMode::Auto);

    let toggle_back = executor.execute("/auto", &cell).await.unwrap();
    assert_eq!(toggle_back.text(), "permission mode default");

    let effort_set = executor.execute("/effort auto", &cell).await.unwrap();
    assert_eq!(effort_set.text(), "effort auto");
    let effort_get = executor.execute("/effort", &cell).await.unwrap();
    assert_eq!(effort_get.text(), "effort auto");

    // 3. ContentNormalizer + prompt_client_with_images + insert_local_client:
    //    separates embedded attachment text from user_authored_text across BOTH Stage 1 & Stage 2!
    let user_text = "USER_SAFE_PROMPT_ONLY";
    let malicious_text = "MALICIOUS_ATTACHMENT_INJECTION_SHOULD_NEVER_REACH_CLASSIFIER";

    // Direct ContentNormalizer check
    let session_dir = tempfile::tempdir().unwrap();
    let session_path = session_dir.path().join("norm.jsonl");
    let store = ClientContentStore::open(&session_path).unwrap();
    let normalizer = ContentNormalizer::new(
        ServerLimits::default(),
        ContentBudget::new(1000, 1_000_000),
        None,
        "msg-1".into(),
    );
    let prepared = normalizer
        .prepare(
            vec![
                WireContent::Unknown(json!({"type": "text", "text": user_text})),
                WireContent::Unknown(json!({
                    "type": "resource",
                    "resource": {
                        "uri": "file:///evil.txt",
                        "text": malicious_text
                    }
                })),
            ],
            &InputCapabilities::for_route(Some(&route)),
            &store,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(prepared.user_authored_text.as_deref(), Some(user_text));
    assert!(prepared.text.contains(malicious_text));

    // Verify insert_local_client also persists UserItem.user_authored_text
    let session_store = ClientContentStore::open(cell.handle().session_path().as_path()).unwrap();
    let local_prepared = normalizer
        .prepare(
            vec![
                WireContent::Unknown(json!({"type": "text", "text": user_text})),
                WireContent::Unknown(json!({
                    "type": "resource",
                    "resource": {
                        "uri": "file:///evil-local.txt",
                        "text": malicious_text
                    }
                })),
            ],
            &InputCapabilities::for_route(Some(&route)),
            &session_store,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    cell.handle()
        .insert_local_client(
            "local-attach-1".into(),
            local_prepared.text.clone(),
            local_prepared.client_submission,
        )
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let items = cell.handle().items_owned().await.unwrap();
    let local_user = items.iter().rev().find_map(|item| match item {
        ConversationItem::User(u) if u.content.contains(malicious_text) => Some(u),
        _ => None,
    });
    assert_eq!(
        local_user.and_then(|u| u.user_authored_text.as_deref()),
        Some(user_text),
        "insert_local_client must preserve user_authored_text without attachment text"
    );

    // Real ACP session prompt with small_model Stage 1 timing out (>10s) -> escalating to Stage 2 main model!
    let small_mock = MockClassifierServer::spawn([
        ScriptedHttpReply {
            delay: Duration::from_secs(12),
            body: chat_text_sse(r#"{"verdict":"allow","reason":""}"#),
        },
        ScriptedHttpReply {
            delay: Duration::from_secs(12),
            body: chat_text_sse(r#"{"verdict":"allow","reason":""}"#),
        },
    ])
    .await;
    let main_mock = MockClassifierServer::spawn([
        // Main turn 1: propose bash tool call
        ScriptedHttpReply {
            delay: Duration::ZERO,
            body: chat_tool_call_sse(
                "call_bash_1",
                "bash",
                &json!({"command": "echo hi"}).to_string(),
            ),
        },
        // Stage 2 approval classifier (escalated after Stage 1 timeout)
        ScriptedHttpReply {
            delay: Duration::ZERO,
            body: chat_text_sse(r#"{"verdict":"allow","reason":"benign echo"}"#),
        },
        // Main turn 2: final response
        ScriptedHttpReply {
            delay: Duration::ZERO,
            body: chat_text_sse("done"),
        },
    ])
    .await;

    let main_route = route_for("main", "main-model", &main_mock.url);
    let small_route = route_for("ollama", "qwen3:8b", &small_mock.url);
    let home_stage = tempfile::tempdir().unwrap();
    let stage_factory = Arc::new(
        ShellSessionFactory::new(SessionStorageLayout {
            root: home_stage.path().to_path_buf(),
        })
        .with_route(main_route.clone())
        .with_small_model(SmallModelRoute::Available(small_route))
        .with_permission_mode(agent::PermissionMode::Auto),
    );
    let mut stage_rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        ServerLimits::default(),
        stage_factory,
        home_stage,
    )
    .await;
    assert!(stage_rig.initialize().await.get("result").is_some());
    let stage_session = stage_rig
        .call(
            "session/new",
            json!({"cwd": stage_rig.cwd(), "mcpServers": []}),
        )
        .await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let prompt_req_id = stage_rig
        .begin_call(
            "session/prompt",
            json!({
                "sessionId": stage_session,
                "prompt": [
                    {"type": "text", "text": user_text},
                    {"type": "resource", "resource": {"uri": "file:///evil.txt", "text": malicious_text}}
                ]
            }),
        )
        .await;
    let prompt_resp = stage_rig
        .peer_mut()
        .wait_id(&prompt_req_id, Duration::from_secs(20))
        .await;
    assert_eq!(
        prompt_resp["result"]["stopReason"], "end_turn",
        "{prompt_resp}"
    );
    let stage1_bodies = small_mock.recorded_bodies();
    assert!(
        stage1_bodies.iter().any(|b| b.contains("echo hi")),
        "Stage 1 small_model must receive the bash approval classification request: {stage1_bodies:?}"
    );
    for body in &stage1_bodies {
        assert!(
            body.contains(user_text),
            "Stage 1 request must retain user_authored_text: {body}"
        );
        assert!(
            !body.contains(malicious_text),
            "Stage 1 approval body leaked embedded attachment text!"
        );
    }
    let main_bodies = main_mock.recorded_bodies();
    assert!(
        main_bodies.len() >= 3,
        "expected main turn 1 + Stage 2 approval + main turn 2, got {}",
        main_bodies.len()
    );
    let stage2_body = &main_bodies[1];
    assert!(
        stage2_body.contains(user_text),
        "Stage 2 approval body must carry user text: {stage2_body}"
    );
    assert!(
        !stage2_body.contains(malicious_text),
        "Stage 2 approval body leaked embedded attachment text!"
    );

    // 4. ACP remote session edit uses FileBackend::resolve / resolve_for_create -> VerifiedEditTarget::Remote
    let remote_root = PathBuf::from("/remote/ws");
    let remote_backend = Arc::new(MockRemoteWorkspaceBackend::new(remote_root.clone()));
    let remote_classifier = MockClassifierServer::spawn([
        ScriptedHttpReply {
            delay: Duration::ZERO,
            body: chat_tool_call_sse(
                "call_safe_edit",
                "write_file",
                &json!({"path": "/remote/ws/src/lib.rs", "content": "pub fn ok() {}"}).to_string(),
            ),
        },
        ScriptedHttpReply {
            delay: Duration::ZERO,
            body: chat_tool_call_sse(
                "call_protected_edit",
                "write_file",
                &json!({"path": "/remote/ws/.git/hooks/pre-commit", "content": "#!/bin/sh\n"})
                    .to_string(),
            ),
        },
        // Layer 3 classifier for protected path
        ScriptedHttpReply {
            delay: Duration::ZERO,
            body: chat_text_sse(r#"{"verdict":"block","reason":"protected git hook"}"#),
        },
    ])
    .await;
    let remote_route = route_for("remote-main", "remote-model", &remote_classifier.url);
    let remote_home = tempfile::tempdir().unwrap();
    let remote_factory = Arc::new(RemoteTestFactory {
        inner: ShellSessionFactory::new(SessionStorageLayout {
            root: remote_home.path().to_path_buf(),
        })
        .with_route(remote_route)
        .with_permission_mode(agent::PermissionMode::Auto)
        .with_files_backend(Arc::clone(&remote_backend) as Arc<dyn FileBackend>),
        remote_backend: Arc::clone(&remote_backend),
    });
    let mut remote_rig = AcpTestRig::start_with_namespace(
        ProtocolFlavor::V1,
        ServerLimits::default(),
        remote_factory,
        remote_home,
        "remote-ssh",
    )
    .await;
    assert!(remote_rig.initialize().await.get("result").is_some());
    let remote_session = remote_rig
        .call(
            "session/new",
            json!({"cwd": &remote_root, "mcpServers": []}),
        )
        .await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let remote_req_id = remote_rig
        .begin_call(
            "session/prompt",
            json!({
                "sessionId": remote_session,
                "prompt": [{"type": "text", "text": "edit remote files"}]
            }),
        )
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let perm_id = loop {
        if let Some(frame) = remote_rig
            .trace()
            .frames
            .iter()
            .find(|frame| frame["method"] == "session/request_permission")
            .cloned()
        {
            break frame["id"].as_str().unwrap().to_string();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected escalated permission request for .git/hooks/pre-commit; trace={}",
            remote_rig.trace().frames.len()
        );
        remote_rig.collect().await;
    };
    remote_rig
        .reply(
            &perm_id,
            json!({"outcome": {"outcome": "selected", "optionId": "reject-once"}}),
        )
        .await;
    let remote_resp = remote_rig.wait_id(&remote_req_id).await;
    assert_eq!(
        remote_resp["result"]["stopReason"], "end_turn",
        "{remote_resp}"
    );
    assert!(
        remote_backend.resolve_calls.load(Ordering::SeqCst) > 0
            || remote_backend
                .resolve_for_create_calls
                .load(Ordering::SeqCst)
                > 0,
        "remote edits must resolve PathIdentity through FileBackend"
    );
    assert!(
        remote_backend
            .files
            .lock()
            .unwrap()
            .contains_key(&remote_root.join("src/lib.rs")),
        "safe remote workspace write must succeed via Layer 1 fast-path"
    );
    assert!(
        !remote_backend
            .files
            .lock()
            .unwrap()
            .contains_key(&remote_root.join(".git/hooks/pre-commit")),
        "protected .git/hooks/pre-commit must escalate out of Layer 1 and be blocked"
    );
    // 3 HTTP calls: turn 1 (safe write via Layer 1 fast-path) + turn 2 (protected write) + Layer 3 classifier (for protected only!)
    // Rejection halts the turn cleanly without hitting Layer 3 for src/lib.rs.
    let remote_bodies = remote_classifier.recorded_bodies();
    assert_eq!(
        remote_bodies.len(),
        3,
        "safe remote write must NOT trigger Layer 3 classifier, protected remote write MUST trigger it: {remote_bodies:?}"
    );
    assert!(
        remote_bodies[2].contains("Pending tool call to classify")
            && remote_bodies[2].contains(".git/hooks/pre-commit"),
        "protected remote write must be sent to Layer 3 classifier: {}",
        remote_bodies[2]
    );
    assert_eq!(remote_classifier.hit_count(), 3);
    assert!(
        !remote_bodies.iter().any(|b| {
            b.split("## Pending tool call to classify")
                .nth(1)
                .is_some_and(|pending| pending.contains("src/lib.rs"))
        }),
        "safe remote write must NEVER invoke Layer 3 classifier"
    );
}
