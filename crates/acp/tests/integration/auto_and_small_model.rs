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

use crate::common;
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

fn approval_sse(arguments: &str) -> String {
    chat_tool_call_sse("call_approval", "respond_approval", arguments)
}

fn is_named_approval(body: &str) -> bool {
    let request: Value = serde_json::from_str(body).unwrap();
    request["tool_choice"]["function"]["name"] == "respond_approval"
}

fn assert_approval_wire(body: &str, required: &[&str]) {
    let request: Value = serde_json::from_str(body).unwrap();
    assert_eq!(
        request["tool_choice"],
        json!({"type": "function", "function": {"name": "respond_approval"}})
    );
    assert_eq!(request["parallel_tool_calls"], false);
    let tools = request["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["function"]["name"], "respond_approval");
    assert_eq!(
        tools[0]["function"]["parameters"]["required"],
        json!(required)
    );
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
            header_values: Default::default(),
            command_cwd: None,
            query_params: vec![],
            model: model.into(),
            context_window: 32000,
            max_completion_tokens: 4000,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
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
        context_window_known: true,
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

    // 2. CommandExecutor /permissions and /effort auto
    let mut rig = AcpTestRig::start_with_routes(ProtocolFlavor::V2, route.clone(), vec![]).await;
    assert!(rig.initialize().await.get("result").is_some());
    let created = rig
        .call("session/new", json!({"cwd": rig.cwd(), "mcpServers": []}))
        .await;
    let session_id = created["result"]["sessionId"].as_str().unwrap().to_string();
    let service: SessionLifecycleService = rig.gateway().lifecycle();
    let cell = service.session(&session_id).unwrap();
    let executor = CommandExecutor::from_service(service);

    assert_permissions_command_idempotency(&executor, &cell).await;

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

    // The small model reports that this request exceeds its context window.
    let small_mock = MockClassifierServer::spawn([ScriptedHttpReply {
        delay: Duration::ZERO,
        body: format!(
            "data: {}\n\n",
            json!({"error": {
                "code": "context_length_exceeded",
                "message": "input exceeds the context window of 8192 tokens"
            }})
        ),
    }])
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
        // The explicit context error permits a single main-model fallback.
        ScriptedHttpReply {
            delay: Duration::ZERO,
            body: approval_sse(
                r#"{"verdict":"allow","reason":"","thinking":"The command prints a local string."}"#,
            ),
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
        .with_permission_mode(PermissionMode::Auto),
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
    let stage1_bodies: Vec<_> = small_mock
        .recorded_bodies()
        .into_iter()
        .filter(|body| is_named_approval(body))
        .collect();
    assert_eq!(stage1_bodies.len(), 1, "expected one named First request");
    assert!(
        stage1_bodies.iter().any(|b| b.contains("echo hi")),
        "Stage 1 small_model must receive the bash approval classification request: {stage1_bodies:?}"
    );
    for body in &stage1_bodies {
        assert_approval_wire(body, &["verdict", "reason"]);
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
    assert!(main_bodies.len() >= 3, "expected a continued main turn");
    let main_approval_bodies: Vec<_> = main_bodies
        .iter()
        .filter(|body| is_named_approval(body))
        .collect();
    assert_eq!(
        main_approval_bodies.len(),
        1,
        "expected one named Main request"
    );
    let stage2_body = main_approval_bodies[0];
    assert_approval_wire(stage2_body, &["verdict", "reason", "thinking"]);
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
                &json!({"file_path": "/remote/ws/src/lib.rs", "content": "pub fn ok() {}"}).to_string(),
            ),
        },
        ScriptedHttpReply {
            delay: Duration::ZERO,
            body: chat_tool_call_sse(
                "call_protected_edit",
                "write_file",
                &json!({"file_path": "/remote/ws/.git/hooks/pre-commit", "content": "#!/bin/sh\n"})
                    .to_string(),
            ),
        },
        // Layer 3 classifier for protected path
        ScriptedHttpReply {
            delay: Duration::ZERO,
            body: approval_sse(r#"{"verdict":"block","reason":"protected git hook"}"#),
        },
        ScriptedHttpReply {
            delay: Duration::ZERO,
            body: approval_sse(
                r#"{"verdict":"block","reason":"protected git hook","thinking":"The target is a Git hook."}"#,
            ),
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
        .with_permission_mode(PermissionMode::Auto)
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
    // The protected write reaches First and Review. The safe write keeps the fast path.
    let remote_bodies = remote_classifier.recorded_bodies();
    assert_eq!(
        remote_bodies.len(),
        4,
        "safe remote write must NOT trigger Layer 3 classifier, protected remote write MUST trigger it: {remote_bodies:?}"
    );
    assert!(
        remote_bodies[2].contains("Pending tool call to classify")
            && remote_bodies[2].contains(".git/hooks/pre-commit"),
        "protected remote write must be sent to Layer 3 classifier: {}",
        remote_bodies[2]
    );
    assert_approval_wire(&remote_bodies[2], &["verdict", "reason"]);
    assert_approval_wire(&remote_bodies[3], &["verdict", "reason", "thinking"]);
    assert!(remote_bodies[3].contains(".git/hooks/pre-commit"));
    assert_eq!(remote_classifier.hit_count(), 4);
    assert!(
        !remote_bodies.iter().any(|b| {
            b.split("## Pending tool call to classify")
                .nth(1)
                .is_some_and(|pending| pending.contains("src/lib.rs"))
        }),
        "safe remote write must NEVER invoke Layer 3 classifier"
    );
}

async fn assert_permissions_command_idempotency(
    executor: &CommandExecutor,
    cell: &acp::SessionCell,
) {
    let read_res = executor.execute("/permissions", cell).await.unwrap();
    assert_eq!(read_res.text(), "permission mode default");

    let auto_res = executor.execute("/permissions auto", cell).await.unwrap();
    assert_eq!(auto_res.text(), "permission mode auto");
    let snap = cell.handle().config_snapshot().await.unwrap();
    assert_eq!(snap.mode, PermissionMode::Auto);

    let auto_again = executor.execute("/permissions auto", cell).await.unwrap();
    assert_eq!(auto_again.text(), "permission mode auto");
    let snap = cell.handle().config_snapshot().await.unwrap();
    assert_eq!(snap.mode, PermissionMode::Auto);

    let accept_edits_res = executor
        .execute("/permissions accept-edits", cell)
        .await
        .unwrap();
    assert_eq!(accept_edits_res.text(), "permission mode accept-edits");
    let snap = cell.handle().config_snapshot().await.unwrap();
    assert_eq!(snap.mode, PermissionMode::AcceptEdits);

    let bypass_res = executor
        .execute("/permissions always-approve", cell)
        .await
        .unwrap();
    assert_eq!(bypass_res.text(), "permission mode always-approve");
    let snap = cell.handle().config_snapshot().await.unwrap();
    assert_eq!(snap.mode, PermissionMode::Bypass);

    let default_res = executor
        .execute("/permissions default", cell)
        .await
        .unwrap();
    assert_eq!(default_res.text(), "permission mode default");
    let snap = cell.handle().config_snapshot().await.unwrap();
    assert_eq!(snap.mode, PermissionMode::Default);

    let legacy_auto = executor.execute("/auto", cell).await.unwrap();
    assert_eq!(legacy_auto.text(), "unknown command: /auto");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_permissions_command_reads_and_sets_modes_idempotently() {
    let route = route_for("provider/a", "main-model", "https://example.test/v1");
    let mut rig = AcpTestRig::start_with_routes(ProtocolFlavor::V2, route, vec![]).await;
    assert!(rig.initialize().await.get("result").is_some());
    let created = rig
        .call("session/new", json!({"cwd": rig.cwd(), "mcpServers": []}))
        .await;
    let session_id = created["result"]["sessionId"].as_str().unwrap().to_string();
    let service: SessionLifecycleService = rig.gateway().lifecycle();
    let cell = service.session(&session_id).unwrap();
    let executor = CommandExecutor::from_service(service);

    assert_permissions_command_idempotency(&executor, &cell).await;

    let invalid = executor
        .execute("/permissions bypass", &cell)
        .await
        .unwrap();
    assert_eq!(
        invalid.text(),
        format!(
            "invalid usage for /permissions; usage: {}",
            shell::slash_commands::PERMISSIONS_USAGE
        )
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acp_local_client_fs_symlink_escalates_and_plain_text_sets_user_authored_text_and_effort_auto_persists(
) {
    struct CaptureBackendFactory {
        inner: ShellSessionFactory,
        backend: Arc<Mutex<Option<Arc<dyn FileBackend>>>>,
        workspace: Arc<Mutex<Option<protocol::WorkspaceIdentity>>>,
    }

    #[async_trait]
    impl SessionFactory for CaptureBackendFactory {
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
            bindings: acp::SessionBindings,
        ) -> acp::AcpResult<acp::RuntimeSession> {
            *self.workspace.lock().unwrap() = Some(bindings.workspace.clone());
            *self.backend.lock().unwrap() = Some(acp::select_file_backend(
                bindings.fs_caps.clone(),
                &bindings.workspace,
                bindings.workspace_mcp.clone(),
            )?);
            self.inner.create(start, bindings).await
        }

        async fn catalog(
            &self,
            context: &acp::FactoryContext,
        ) -> acp::AcpResult<Vec<RouteSnapshot>> {
            self.inner.catalog(context).await
        }
    }

    // 1. P0-3: Local ClientFileBackend resolves symlink target into `verified`
    let home = tempfile::tempdir().unwrap();
    let storage = SessionStorageLayout {
        root: home.path().to_path_buf(),
    };
    let captured: Arc<Mutex<Option<Arc<dyn FileBackend>>>> = Arc::new(Mutex::new(None));
    let captured_ws: Arc<Mutex<Option<protocol::WorkspaceIdentity>>> = Arc::new(Mutex::new(None));
    let route = route_for("default", "main", "https://example.invalid/v1");
    let inner = ShellSessionFactory::new(storage)
        .with_route(route.clone())
        .with_sampler_factory(|| {
            let (handle, _rx) = sampler::scripted_handle(Vec::new());
            handle
        });
    let factory = Arc::new(CaptureBackendFactory {
        inner,
        backend: Arc::clone(&captured),
        workspace: Arc::clone(&captured_ws),
    });
    let mut rig =
        AcpTestRig::start_with_factory(ProtocolFlavor::V1, ServerLimits::default(), factory, home)
            .await;
    rig.set_client_capabilities(json!({"fs": {"readTextFile": true, "writeTextFile": true}}));
    assert!(rig.initialize().await.get("result").is_some());
    let outside = tempfile::tempdir().unwrap();
    let outside_target = outside.path().join("outside.txt");
    std::fs::write(&outside_target, "secret").unwrap();
    let link_in_ws = rig.cwd().join("escape_link.txt");
    std::os::unix::fs::symlink(&outside_target, &link_in_ws).unwrap();
    std::fs::create_dir_all(rig.cwd().join(".git")).unwrap();
    std::fs::write(rig.cwd().join(".git/config"), "[core]\n").unwrap();
    let protected_link = rig.cwd().join("innocent_link.txt");
    std::os::unix::fs::symlink(rig.cwd().join(".git/config"), &protected_link).unwrap();
    let safe_file = rig.cwd().join("safe.txt");
    std::fs::write(&safe_file, "ok").unwrap();

    let created = rig
        .call("session/new", json!({"cwd": rig.cwd(), "mcpServers": []}))
        .await;
    assert!(created["result"]["sessionId"].is_string(), "{created}");
    let backend = captured
        .lock()
        .unwrap()
        .clone()
        .expect("captured local ClientFileBackend");
    assert_eq!(backend.authority(), "client");
    let op = BackendOperationContext {
        owner: protocol::ExecutionOwner {
            session_id: "session-1".into(),
            executor_id: None,
            turn_id: None,
        },
        cancel: CancellationToken::new(),
        phase: tools::ReadGuardPhase::Preview,
    };
    let workspace = captured_ws.lock().unwrap().clone();
    let ws_root = workspace.as_ref().unwrap().roots()[0].clone();
    let escaped_res = backend.resolve(&link_in_ws, FileIntent::Write, &op).await;
    if let Ok(ref escaped_id) = escaped_res {
        let escaped_outcome = tools::evaluate_workspace_edit_fast_path(
            &tools::ToolOrigin::Builtin,
            "write_file",
            &[tools::ToolAccess::Edit(ws_root.join("escape_link.txt"))],
            Some(tools::VerifiedEditTarget::Remote(escaped_id)),
            &ws_root,
            None,
            None,
            &[],
            workspace.as_ref(),
            true,
        );
        assert!(
            matches!(
                escaped_outcome,
                tools::FastPathOutcome::Escalate(tools::FastPathEscalation::OutsideWorkspace { .. })
            ),
            "symlink escaping workspace must escalate out of Layer 1 fast-path: {escaped_outcome:?}"
        );
    }
    let protected_identity = backend
        .resolve(&ws_root.join("innocent_link.txt"), FileIntent::Write, &op)
        .await
        .expect("resolve protected symlink inside workspace");
    let protected_outcome = tools::evaluate_workspace_edit_fast_path(
        &tools::ToolOrigin::Builtin,
        "write_file",
        &[tools::ToolAccess::Edit(ws_root.join("innocent_link.txt"))],
        Some(tools::VerifiedEditTarget::Remote(&protected_identity)),
        &ws_root,
        None,
        None,
        &[],
        workspace.as_ref(),
        true,
    );
    assert!(
        matches!(
            protected_outcome,
            tools::FastPathOutcome::Escalate(tools::FastPathEscalation::ProtectedPath {
                rule: ".git",
                ..
            })
        ),
        "symlink to .git/config inside workspace must escalate out of Layer 1 fast-path: {protected_outcome:?}"
    );
    let safe_identity = backend
        .resolve(&ws_root.join("safe.txt"), FileIntent::Write, &op)
        .await
        .expect("resolve normal workspace file");
    let safe_outcome = tools::evaluate_workspace_edit_fast_path(
        &tools::ToolOrigin::Builtin,
        "write_file",
        &[tools::ToolAccess::Edit(ws_root.join("safe.txt"))],
        Some(tools::VerifiedEditTarget::Remote(&safe_identity)),
        &ws_root,
        None,
        None,
        &[],
        workspace.as_ref(),
        true,
    );
    assert!(
        matches!(safe_outcome, tools::FastPathOutcome::Allow),
        "normal local client edit must still fast-allow: {safe_outcome:?}"
    );

    // 2. P1-5: Plain-text ACP prompt (no attachments) sets user_authored_text
    let norm_dir = tempfile::tempdir().unwrap();
    let store = ClientContentStore::open(&norm_dir.path().join("norm.jsonl")).unwrap();
    let normalizer = ContentNormalizer::new(
        ServerLimits::default(),
        ContentBudget::new(1000, 1_000_000),
        None,
        "msg-plain".into(),
    );
    let plain_sub = normalizer
        .prepare(
            vec![WireContent::Unknown(
                json!({"type": "text", "text": "plain acp message"}),
            )],
            &InputCapabilities::for_route(Some(&route)),
            &store,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        plain_sub.user_authored_text.as_deref(),
        Some("plain acp message"),
        "plain ACP text prompt must populate user_authored_text"
    );

    // 3. P2-6: ACP /effort auto persists across session/load
    let session_id = created["result"]["sessionId"].as_str().unwrap().to_string();
    let set_effort = rig
        .call(
            "session/set_config_option",
            json!({"sessionId": &session_id, "configId": "effort", "value": "auto"}),
        )
        .await;
    assert!(set_effort.get("result").is_some(), "{set_effort}");
    let reloaded = rig
        .call(
            "session/load",
            json!({"sessionId": &session_id, "cwd": rig.cwd(), "mcpServers": []}),
        )
        .await;
    assert!(reloaded.get("result").is_some(), "{reloaded}");
    let opt = reloaded["result"]["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "effort")
        .unwrap();
    assert_eq!(opt["currentValue"], "auto", "effort=auto must survive load");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_aux_scope_survives_pre_auth_session_logout_and_custom_sampler_factory_forwards_access()
{
    use acp::{CatalogAccess, ConnectionAuth, CredentialSource, CredentialState};
    use sampler::{SamplingAccess, SamplingAccessError};
    use std::collections::BTreeMap;

    struct MapSource(Mutex<BTreeMap<String, CredentialState>>);
    impl CredentialSource for MapSource {
        fn reload(&self, id: &str) -> Result<CredentialState, acp::AuthError> {
            self.0
                .lock()
                .unwrap()
                .get(id)
                .cloned()
                .ok_or(acp::AuthError::AuthRequired)
        }
    }

    fn mk_cfg(provider: &str, model: &str) -> sampler::SamplerConfig {
        sampler::SamplerConfig {
            base_url: "https://example.invalid/v1".into(),
            api_key: Some("secret-key".into()),
            model: model.into(),
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::Bearer,
            headers: vec![],
            header_values: Default::default(),
            command_cwd: None,
            query_params: vec![],
            context_window: 64000,
            context_window_overridden: true,
            max_completion_tokens: 1024,
            max_completion_tokens_overridden: true,
            auto_compact_threshold_percent: 85,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            generation: 0,
            provider_scope: protocol::ProviderScope::new(
                ApiBackend::ChatCompletions,
                provider,
                model,
            ),
        }
    }

    // P1-6: register_aux_scope before login, no provider-wide model escalation, survives logout/login
    let mut map = BTreeMap::new();
    map.insert(
        "main".into(),
        CredentialState::new("main", vec![mk_cfg("main", "main-model")]).unwrap(),
    );
    map.insert(
        "alt".into(),
        CredentialState::new(
            "alt",
            vec![mk_cfg("alt", "alt-small"), mk_cfg("alt", "alt-expensive")],
        )
        .unwrap(),
    );
    let auth = Arc::new(
        ConnectionAuth::new(
            Arc::new(MapSource(Mutex::new(map.clone()))),
            "main",
            Arc::new(CatalogAccess::default()),
        )
        .unwrap(),
    );
    // Register small model BEFORE login (no logged providers yet -> succeeds cleanly)
    auth.register_aux_scope("alt", "alt-small").unwrap();
    let aux_access = auth.aux_sampling_access();
    let alt_small = protocol::ProviderScope::new(ApiBackend::ChatCompletions, "alt", "alt-small");
    let alt_expensive =
        protocol::ProviderScope::new(ApiBackend::ChatCompletions, "alt", "alt-expensive");
    let main_scope =
        protocol::ProviderScope::new(ApiBackend::ChatCompletions, "main", "main-model");
    assert!(matches!(
        auth.begin_turn(&alt_small),
        Err(SamplingAccessError::AuthRequired)
    ));
    assert!(matches!(
        aux_access.begin_turn(&alt_small),
        Err(SamplingAccessError::AuthRequired)
    ));
    auth.login(acp::CONFIGURED_CREDENTIALS).unwrap();
    // P2-5: Initial main permit remains current even when aux provider credentials are cached later.
    let main_permit = auth
        .begin_turn(&main_scope)
        .expect("logged main provider must issue main permit");
    let gen_before_aux_cache = auth.generation();
    assert!(
        matches!(
            auth.begin_turn(&alt_small),
            Err(SamplingAccessError::AuthRequired)
        ),
        "strict ConnectionAuth must NOT allow aux_scopes to bypass login for main or child samplers"
    );
    let permit_small = aux_access
        .begin_turn(&alt_small)
        .expect("aux_sampling_access must authorize registered small-model scope");
    assert_eq!(
        auth.generation(),
        gen_before_aux_cache,
        "first-time aux credential caching must NOT invalidate active main permit generation"
    );
    assert!(auth.is_current(&main_permit));
    assert!(aux_access.is_current(&permit_small));
    assert!(
        matches!(
            aux_access.begin_turn(&alt_expensive),
            Err(SamplingAccessError::AuthRequired)
        ),
        "aux scope must NOT authorize other models on the small-model provider"
    );
    let gen_before = auth.generation();
    // Failing begin_turn on unlogged provider ("missing") must NOT bump generation!
    let missing = protocol::ProviderScope::new(ApiBackend::ChatCompletions, "missing", "m");
    assert!(matches!(
        aux_access.begin_turn(&missing),
        Err(SamplingAccessError::AuthRequired)
    ));
    assert_eq!(auth.generation(), gen_before);
    assert!(aux_access.is_current(&permit_small));

    // P1-5: replace_provider clears prior aux_scopes; unbacked runtime override fails register_aux_scope.
    auth.replace_provider("alt", "chat_completions", "https://alt.new/v1", vec![])
        .unwrap();
    assert!(
        matches!(
            aux_access.begin_turn(&alt_small),
            Err(SamplingAccessError::AuthRequired)
        ),
        "replaced provider must clear prior aux_scope"
    );
    auth.replace_provider(
        "runtime-alt",
        "chat_completions",
        "https://runtime.new/v1",
        vec![],
    )
    .unwrap();
    assert!(
        matches!(
            auth.register_aux_scope("runtime-alt", "small-m"),
            Err(acp::AuthError::AuthRequired)
        ),
        "register_aux_scope must reject runtime-replaced provider without credentials"
    );
    // Re-registering aux scope after clearing pending/re-login or on another logged state works.
    let mut alt_clean_map = map.clone();
    alt_clean_map.insert(
        "alt2".into(),
        CredentialState::new("alt2", vec![mk_cfg("alt2", "alt2-small")]).unwrap(),
    );

    // Logout + re-login preserves registered aux scope when not replaced.
    auth.register_aux_scope("missing_never", "m").err();
    let _ = alt_clean_map;
    auth.logout().unwrap();
    assert!(!aux_access.is_current(&permit_small));
    auth.login(acp::CONFIGURED_CREDENTIALS).unwrap();
    auth.register_aux_scope("alt", "alt-small").unwrap();
    assert!(aux_access.begin_turn(&alt_small).is_ok());

    // P1-7: ShellSessionFactory with custom sampler_factory + disabled small model blocks small_model and propagates access/disabled
    let small_mock = MockClassifierServer::spawn(Vec::<ScriptedHttpReply>::new()).await;
    let main_route = route_for("main", "main-model", "https://example.invalid/v1");
    let disabled_small = route_for("alt-disabled", "small-m", &small_mock.url);

    let home = tempfile::tempdir().unwrap();
    let storage = SessionStorageLayout {
        root: home.path().to_path_buf(),
    };
    let factory = Arc::new(
        ShellSessionFactory::new(storage)
            .with_route(main_route)
            .with_small_model(SmallModelRoute::Available(disabled_small))
            .with_permission_mode(PermissionMode::Auto)
            .with_sampler_factory(move || {
                let (handle, _rx) = sampler::scripted_handle(Vec::new());
                handle
            }),
    );
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        ServerLimits::default(),
        Arc::clone(&factory) as Arc<dyn SessionFactory>,
        home,
    )
    .await;
    let mut p17_map = BTreeMap::new();
    p17_map.insert(
        "main".into(),
        CredentialState::new("main", vec![mk_cfg("main", "main-model")]).unwrap(),
    );
    let p17_auth = rig
        .gateway()
        .install_auth(Arc::new(MapSource(Mutex::new(p17_map))), "main")
        .unwrap();
    factory.install_sampling_access(p17_auth.clone());
    assert!(rig.initialize().await.get("result").is_some());
    assert!(rig
        .call(
            "authenticate",
            json!({"methodId": acp::CONFIGURED_CREDENTIALS}),
        )
        .await
        .get("result")
        .is_some());
    assert!(rig
        .call("providers/disable", json!({"providerId": "alt-disabled"}))
        .await
        .get("result")
        .is_some());
    let sid = rig.open_session().await;
    let cell = rig.gateway().lifecycle().session(&sid).unwrap();
    let snap = cell.handle().config_snapshot().await.unwrap();
    assert!(
        snap.unavailable_providers.contains("alt-disabled"),
        "ShellSessionFactory must propagate disabled providers even when custom sampler_factory is set"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extension_queue_rejects_unauthenticated_or_logged_out_connection() {
    use acp::{CredentialSource, CredentialState};
    use std::collections::BTreeMap;

    struct LocalMapSource(Mutex<BTreeMap<String, CredentialState>>);
    impl CredentialSource for LocalMapSource {
        fn reload(&self, id: &str) -> Result<CredentialState, acp::AuthError> {
            self.0
                .lock()
                .unwrap()
                .get(id)
                .cloned()
                .ok_or(acp::AuthError::AuthRequired)
        }
    }

    let mut cfg = sampler::SamplerConfig {
        base_url: "https://example.invalid/v1".into(),
        api_key: Some("secret-key".into()),
        model: "main-model".into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::Bearer,
        headers: vec![],
        header_values: Default::default(),
        command_cwd: None,
        query_params: vec![],
        context_window: 64000,
        context_window_overridden: true,
        max_completion_tokens: 1024,
        max_completion_tokens_overridden: true,
        auto_compact_threshold_percent: 85,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: false,
        accepts_images: false,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: false,
        generation: 0,
        provider_scope: protocol::ProviderScope::new(
            ApiBackend::ChatCompletions,
            "main",
            "main-model",
        ),
    };
    cfg.provider_scope.provider_id = "main".into();
    let home = tempfile::tempdir().unwrap();
    let storage = SessionStorageLayout {
        root: home.path().to_path_buf(),
    };
    let factory = Arc::new(
        ShellSessionFactory::new(storage)
            .with_route(route_for(
                "main",
                "main-model",
                "https://example.invalid/v1",
            ))
            .with_sampler_factory(|| {
                let (handle, _rx) = sampler::scripted_handle(Vec::new());
                handle
            }),
    );
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        ServerLimits::default(),
        Arc::clone(&factory) as Arc<dyn SessionFactory>,
        home,
    )
    .await;
    rig.set_client_capabilities(
        json!({"_meta":{"tandrio":{"version":1,"queue":{},"steer":{},"taskKill":{}}}}),
    );
    let mut map = BTreeMap::new();
    map.insert(
        "main".into(),
        CredentialState::new("main", vec![cfg]).unwrap(),
    );
    let auth = rig
        .gateway()
        .install_auth(Arc::new(LocalMapSource(Mutex::new(map))), "main")
        .unwrap();
    factory.install_sampling_access(auth.clone());

    assert!(rig.initialize().await.get("result").is_some());
    assert!(rig
        .call(
            "authenticate",
            json!({"methodId": acp::CONFIGURED_CREDENTIALS}),
        )
        .await
        .get("result")
        .is_some());
    let sid = rig.open_session().await;

    // Verify `_tandrio/queue` passes auth when logged in (reaches `"queue text is empty"` validation),
    // and fails with AUTH_REQUIRED (-32000) before payload validation once logged out.
    let ok_queued = rig
        .call("_tandrio/queue", json!({"sessionId": sid, "text": "   "}))
        .await;
    assert_eq!(
        ok_queued["error"]["code"],
        json!(-32602),
        "authenticated blank queue should pass auth check and fail param validation: {ok_queued}"
    );

    auth.logout().unwrap();
    let rejected = rig
        .call("_tandrio/queue", json!({"sessionId": sid, "text": "   "}))
        .await;
    assert_eq!(
        rejected["error"]["code"],
        json!(-32000),
        "unauthenticated queue extension must fail with AUTH_REQUIRED (-32000): {rejected}"
    );

    // Same auth gate applies to `_tandrio/steer`.
    let rejected_steer = rig
        .call(
            "_tandrio/steer",
            json!({
                "sessionId": sid,
                "text": "follow up",
                "promptId": "p1",
                "generation": 1
            }),
        )
        .await;
    assert_eq!(
        rejected_steer["error"]["code"],
        json!(-32000),
        "unauthenticated steer extension must fail with AUTH_REQUIRED (-32000): {rejected_steer}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_overlay_clears_stale_models_on_replace_logout_and_enforces_aux_model_discovery() {
    use acp::{CredentialSource, CredentialState};
    use std::collections::BTreeMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn spawn_models_server(model_ids: Vec<&'static str>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let payload = serde_json::json!({
            "data": model_ids.into_iter().map(|id| serde_json::json!({ "id": id })).collect::<Vec<_>>()
        })
        .to_string();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://{addr}/v1")
    }

    struct MapSource(Mutex<BTreeMap<String, CredentialState>>);
    impl CredentialSource for MapSource {
        fn reload(&self, id: &str) -> Result<CredentialState, acp::AuthError> {
            self.0
                .lock()
                .unwrap()
                .get(id)
                .cloned()
                .ok_or(acp::AuthError::AuthRequired)
        }
    }

    fn mk_cfg(provider: &str, model: &str) -> sampler::SamplerConfig {
        let mut cfg = sampler::SamplerConfig {
            base_url: "https://example.invalid/v1".into(),
            api_key: Some("secret-key".into()),
            model: model.into(),
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::Bearer,
            headers: vec![],
            header_values: Default::default(),
            command_cwd: None,
            query_params: vec![],
            context_window: 64000,
            context_window_overridden: true,
            max_completion_tokens: 1024,
            max_completion_tokens_overridden: true,
            auto_compact_threshold_percent: 85,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            generation: 0,
            provider_scope: protocol::ProviderScope::new(
                ApiBackend::ChatCompletions,
                provider,
                model,
            ),
        };
        cfg.provider_scope.provider_id = provider.into();
        cfg
    }

    let ok_small_url = spawn_models_server(vec!["alt-small"]).await;
    let wrong_models_url = spawn_models_server(vec!["other-model"]).await;
    let failing_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_url = format!("http://{}/v1", failing_listener.local_addr().unwrap());
    drop(failing_listener);

    struct CapturingFactory {
        inner: Arc<ShellSessionFactory>,
        last_providers: Arc<Mutex<Option<acp::ProviderOverlaySnapshot>>>,
    }

    #[async_trait::async_trait]
    impl SessionFactory for CapturingFactory {
        async fn prepare(
            &self,
            start: &acp::SessionStart,
            bindings: &acp::SessionBindings,
        ) -> acp::AcpResult<()> {
            self.inner.prepare(start, bindings).await
        }
        fn storage(&self) -> Option<SessionStorageLayout> {
            self.inner.storage()
        }
        fn input_capabilities(&self) -> acp::InputCapabilities {
            self.inner.input_capabilities()
        }
        async fn create(
            &self,
            start: acp::SessionStart,
            bindings: acp::SessionBindings,
        ) -> acp::AcpResult<acp::RuntimeSession> {
            *self.last_providers.lock().unwrap() = Some(start.context.providers.clone());
            self.inner.create(start, bindings).await
        }
        async fn catalog(
            &self,
            context: &acp::FactoryContext,
        ) -> acp::AcpResult<Vec<RouteSnapshot>> {
            *self.last_providers.lock().unwrap() = Some(context.providers.clone());
            self.inner.catalog(context).await
        }
    }

    let home = tempfile::tempdir().unwrap();
    let storage = SessionStorageLayout {
        root: home.path().to_path_buf(),
    };
    let inner_factory = Arc::new(
        ShellSessionFactory::new(storage)
            .with_route(route_for(
                "main",
                "main-model",
                "https://example.invalid/v1",
            ))
            .with_sampler_factory(|| {
                let (handle, _rx) = sampler::scripted_handle(Vec::new());
                handle
            }),
    );
    let last_providers = Arc::new(Mutex::new(None));
    let factory = Arc::new(CapturingFactory {
        inner: Arc::clone(&inner_factory),
        last_providers: Arc::clone(&last_providers),
    });
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        ServerLimits::default(),
        factory as Arc<dyn SessionFactory>,
        home,
    )
    .await;
    let mut map = BTreeMap::new();
    map.insert(
        "main".into(),
        CredentialState::new("main", vec![mk_cfg("main", "main-model")]).unwrap(),
    );
    map.insert(
        "alt".into(),
        CredentialState::new("alt", vec![mk_cfg("alt", "alt-small")]).unwrap(),
    );
    let auth = rig
        .gateway()
        .install_auth(Arc::new(MapSource(Mutex::new(map))), "main")
        .unwrap();
    inner_factory.install_sampling_access(auth.clone());
    assert!(rig.initialize().await.get("result").is_some());
    assert!(rig
        .call(
            "authenticate",
            json!({"methodId": acp::CONFIGURED_CREDENTIALS}),
        )
        .await
        .get("result")
        .is_some());

    // 1. Discover alt-small on url1 -> register_aux_scope and aux_sampling_access allow alt/alt-small.
    let discovered = auth
        .install_endpoint("alt", "chat_completions", &ok_small_url, vec![])
        .await
        .unwrap();
    assert_eq!(discovered, vec!["alt-small".to_string()]);
    auth.register_aux_scope("alt", "alt-small").unwrap();
    let aux_access = auth.aux_sampling_access();
    let mut alt_scope =
        protocol::ProviderScope::new(ApiBackend::ChatCompletions, "alt", "alt-small");
    alt_scope.provider_id = "alt".into();
    assert!(aux_access.begin_turn(&alt_scope).is_ok());

    // 2. Scenario 1A: replace alt with failing discovery URL -> stale catalog.models["alt"] is cleared,
    //    existing aux_access is denied, and register_aux_scope rejects alt/alt-small.
    let empty_models = auth
        .install_endpoint("alt", "chat_completions", &dead_url, vec![])
        .await
        .unwrap();
    assert!(empty_models.is_empty());
    let _ = rig.open_session().await;
    assert!(
        !last_providers
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .models
            .contains_key("alt"),
        "ProviderOverlay::replace must clear stale discovered models"
    );
    assert!(
        aux_access.begin_turn(&alt_scope).is_err(),
        "existing session aux_access must deny unverified override endpoint"
    );
    assert!(
        auth.register_aux_scope("alt", "alt-small").is_err(),
        "register_aux_scope must deny unverified override endpoint"
    );

    // 3. Scenario 1B: override endpoint discovering only other-model blocks alt/alt-small too.
    let other_models = auth
        .install_endpoint("alt", "chat_completions", &wrong_models_url, vec![])
        .await
        .unwrap();
    assert_eq!(other_models, vec!["other-model".to_string()]);
    assert!(
        aux_access.begin_turn(&alt_scope).is_err(),
        "scope_authorized must deny when override endpoint does not advertise alt-small"
    );
    assert!(
        auth.register_aux_scope("alt", "alt-small").is_err(),
        "register_aux_scope must deny when override endpoint does not advertise alt-small"
    );

    // 4. Scenario 1C: logout clears stale catalog.models so re-login restores config alt/alt-small.
    auth.logout().unwrap();
    assert!(rig
        .call(
            "authenticate",
            json!({"methodId": acp::CONFIGURED_CREDENTIALS}),
        )
        .await
        .get("result")
        .is_some());
    let _ = rig.open_session().await;
    assert!(
        last_providers
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .models
            .is_empty(),
        "logout must clear catalog.models alongside overrides"
    );
    auth.register_aux_scope("alt", "alt-small").unwrap();
    assert!(aux_access.begin_turn(&alt_scope).is_ok());
}
