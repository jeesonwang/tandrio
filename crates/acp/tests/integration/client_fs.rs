//! Editor buffers stay off the agent disk. One backend serves before, preview, commit, and after.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use acp::{select_file_backend, ClientFileBackend, FsCaps, ProtocolFlavor};
use async_trait::async_trait;
use mcp::{McpMessageTransport, McpNotificationStream, McpRpcError, McpWorkspaceBinding};
use serde_json::{json, Value};
use shell::ChangesLedger;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tools::{
    workspace_mutations, BackendErrorKind, ExecutionOwner, FileBackend, FileChangeCall, FileIntent,
    PathIdentity, SessionPolicy, TextSnapshot, Tool, ToolContext, WritePathGuard,
    WritePrecondition,
};

use crate::common;

use common::runtime::AcpTestRig;

const EDITOR_BEFORE: &str = "unsaved original";
const EDITOR_AFTER: &str = "unsaved changed";
const DISK_ORIGINAL: &str = "disk original";
const UNICODE_CRLF: &str = "héllo\r\n世界";

#[cfg(unix)]
struct CaptureFilesFactory {
    inner: acp::ShellSessionFactory,
    files: Arc<Mutex<Option<Arc<dyn FileBackend>>>>,
}

#[cfg(unix)]
#[async_trait]
impl acp::SessionFactory for CaptureFilesFactory {
    async fn prepare(
        &self,
        start: &acp::SessionStart,
        bindings: &acp::SessionBindings,
    ) -> acp::AcpResult<()> {
        acp::SessionFactory::prepare(&self.inner, start, bindings).await
    }
    async fn create(
        &self,
        start: acp::SessionStart,
        bindings: acp::SessionBindings,
    ) -> acp::AcpResult<acp::RuntimeSession> {
        *self.files.lock().unwrap() = Some(select_file_backend(
            bindings.fs_caps.clone(),
            &bindings.workspace,
            bindings.workspace_mcp.clone(),
        )?);
        acp::SessionFactory::create(&self.inner, start, bindings).await
    }
    async fn catalog(
        &self,
        context: &acp::FactoryContext,
    ) -> acp::AcpResult<Vec<shell::RouteSnapshot>> {
        acp::SessionFactory::catalog(&self.inner, context).await
    }
}

#[cfg(unix)]
async fn alias_test_rig() -> (AcpTestRig, Arc<Mutex<Option<Arc<dyn FileBackend>>>>) {
    let home = tempfile::tempdir().unwrap();
    let storage = acp::SessionStorageLayout {
        root: home.path().to_path_buf(),
    };
    let files = Arc::new(Mutex::new(None));
    let factory = CaptureFilesFactory {
        inner: acp::ShellSessionFactory::new(storage)
            .with_sampler_factory(|| sampler::scripted_handle(Vec::new()).0),
        files: files.clone(),
    };
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        Arc::new(factory),
        home,
    )
    .await;
    rig.set_client_capabilities(json!({"fs": {"readTextFile": true, "writeTextFile": true}}));
    assert!(rig.initialize().await.get("result").is_some());
    (rig, files)
}

#[cfg(unix)]
#[tokio::test]
async fn ordinary_alias_retarget_after_rpc_keeps_canonical_target() {
    let (mut rig, captured) = alias_test_rig().await;
    let real = rig.cwd().canonicalize().unwrap();
    let alias = rig.cwd().parent().unwrap().join("mutable-alias");
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let file = real.join("note.txt");
    std::fs::write(&file, "inside").unwrap();
    let outside = tempfile::tempdir().unwrap();
    let outside_file = outside.path().join("note.txt");
    std::fs::write(&outside_file, "outside").unwrap();
    assert!(rig
        .call("session/new", json!({"cwd": alias, "mcpServers": []}))
        .await
        .get("result")
        .is_some());
    let files = captured.lock().unwrap().clone().unwrap();
    let id = files
        .resolve(&file, FileIntent::Write, &operation())
        .await
        .unwrap();
    let task = {
        let files = files.clone();
        let id = id.clone();
        tokio::spawn(async move { files.read_text(&id, &operation()).await })
    };
    let request = wait_method_id(&mut rig, "fs/read_text_file", 1).await;
    let frame = fs_frames(&rig, "fs/read_text_file").pop().unwrap();
    std::fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(outside.path(), &alias).unwrap();
    let sent = PathBuf::from(frame["params"]["path"].as_str().unwrap());
    assert_eq!(sent, file);
    let content = std::fs::read_to_string(sent).unwrap();
    rig.send_value(json!({"jsonrpc":"2.0", "id":request, "result":{"content":content}}))
        .await;
    assert!(
        matches!(task.await.unwrap().unwrap(), TextSnapshot::Present { text, .. } if text == "inside")
    );
    std::fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let task = {
        let files = files.clone();
        let id = id.clone();
        tokio::spawn(async move {
            files
                .write_text(&id, "changed", WritePrecondition::None, &operation())
                .await
        })
    };
    let request = wait_method_id(&mut rig, "fs/write_text_file", 1).await;
    let frame = fs_frames(&rig, "fs/write_text_file").pop().unwrap();
    std::fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(outside.path(), &alias).unwrap();
    let sent = PathBuf::from(frame["params"]["path"].as_str().unwrap());
    assert_eq!(sent, file);
    std::fs::write(sent, frame["params"]["content"].as_str().unwrap()).unwrap();
    rig.send_value(json!({"jsonrpc":"2.0", "id":request, "result":{}}))
        .await;
    task.await.unwrap().unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "changed");
    assert_eq!(std::fs::read_to_string(outside_file).unwrap(), "outside");
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_var_alias_respects_nested_roots_and_rejects_conflicting_duplicates() {
    let (mut rig, captured) = alias_test_rig().await;
    let real = rig.cwd().canonicalize().unwrap();
    let alias = Path::new("/var").join(
        real.strip_prefix("/private/var")
            .expect("macOS test temp dir under /var"),
    );
    let nested = real.join("nested");
    let alias_nested = real.join("other");
    std::fs::create_dir(&nested).unwrap();
    std::fs::create_dir(&alias_nested).unwrap();
    let nested_alias = alias.join("other");
    let opened = rig
        .call(
            "session/new",
            json!({"cwd":alias, "additionalDirectories":[alias.join("nested"), nested_alias], "mcpServers":[]}),
        )
        .await;
    assert!(opened.get("result").is_some(), "{opened}");
    let files = captured.lock().unwrap().clone().unwrap();
    for (i, (source, expected)) in [
        (real.join("main.txt"), alias.join("main.txt")),
        (nested.join("nested.txt"), alias.join("nested/nested.txt")),
        (
            alias_nested.join("other.txt"),
            nested_alias.join("other.txt"),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        std::fs::write(&source, "disk").unwrap();
        let id = files
            .resolve(&source, FileIntent::Read, &operation())
            .await
            .unwrap();
        let task = {
            let files = files.clone();
            tokio::spawn(async move { files.read_text(&id, &operation()).await })
        };
        let request = wait_method_id(&mut rig, "fs/read_text_file", i + 1).await;
        let frame = fs_frames(&rig, "fs/read_text_file").pop().unwrap();
        assert_eq!(
            Path::new(frame["params"]["path"].as_str().unwrap()),
            expected
        );
        rig.send_value(json!({"jsonrpc":"2.0", "id":request, "result":{"content":"editor"}}))
            .await;
        assert!(
            matches!(task.await.unwrap().unwrap(), TextSnapshot::Present { text, .. } if text == "editor")
        );
    }
    let file = real.join("main.txt");
    let id = files
        .resolve(&file, FileIntent::Write, &operation())
        .await
        .unwrap();
    let task = {
        let files = files.clone();
        tokio::spawn(async move {
            files
                .write_text(&id, "editor write", WritePrecondition::None, &operation())
                .await
        })
    };
    let request = wait_method_id(&mut rig, "fs/write_text_file", 1).await;
    let frame = fs_frames(&rig, "fs/write_text_file").pop().unwrap();
    assert_eq!(
        Path::new(frame["params"]["path"].as_str().unwrap()),
        alias.join("main.txt")
    );
    rig.send_value(json!({"jsonrpc":"2.0", "id":request, "result":{}}))
        .await;
    task.await.unwrap().unwrap();
    let duplicate = rig
        .call(
            "session/new",
            json!({"cwd":alias, "additionalDirectories":[real], "mcpServers":[]}),
        )
        .await;
    assert!(duplicate.get("error").is_some(), "{duplicate}");
    let overlap = rig
        .call(
            "session/new",
            json!({"cwd":alias, "additionalDirectories":[nested], "mcpServers":[]}),
        )
        .await;
    assert!(overlap.get("error").is_some(), "{overlap}");
}

fn live_file_route() -> shell::RouteSnapshot {
    shell::RouteSnapshot {
        route_name: "local".into(),
        model_id: "live-file-fixture".into(),
        endpoint: sampler::EndpointUpdate {
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: vec![],
            header_values: Default::default(),
            command_cwd: None,
            query_params: vec![],
            model: "live-file-fixture".into(),
            context_window: 32_000,
            max_completion_tokens: 4_000,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
        },
        reasoning: false,
        parallel_tool_calls: None,
        startup_thinking: None,
        thinking_map: Default::default(),
    }
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn macos_var_alias_read_file_tool_reads_unsaved_editor_buffer_and_survives_reload() {
    use protocol::{ConversationItem, ConversationResponse, StopReason, ToolCall};
    use sampler::{SamplingEvent, ScriptedResponse};
    use std::collections::VecDeque;

    let read_call = |id: &str| {
        ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                "",
                vec![ToolCall {
                    id: id.into(),
                    name: "read_file".into(),
                    arguments: json!({"file_path": "note.txt"}).to_string(),
                }],
            ),
        }])
    };
    let done = || {
        let mut response = ConversationResponse::assistant("done", vec![]);
        response.stop_reason = Some(StopReason::Stop);
        ScriptedResponse::Events(vec![
            SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "done".into(),
            },
            SamplingEvent::Completed {
                request_id: String::new(),
                response,
            },
        ])
    };

    let scripts = Arc::new(Mutex::new(VecDeque::from([
        vec![read_call("alias-read-1"), done()],
        vec![read_call("alias-read-2"), done()],
        vec![read_call("canonical-read-1"), done()],
    ])));
    let home = tempfile::tempdir().unwrap();
    let storage = acp::SessionStorageLayout {
        root: home.path().to_path_buf(),
    };
    let scripts_for_factory = Arc::clone(&scripts);
    let factory = acp::ShellSessionFactory::new(storage)
        .with_route(live_file_route())
        .with_sampler_factory(move || {
            let next = scripts_for_factory
                .lock()
                .unwrap()
                .pop_front()
                .expect("expected scripted session");
            sampler::scripted_handle(next).0
        });
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        Arc::new(factory),
        home,
    )
    .await;
    rig.set_client_capabilities(json!({"fs": {"readTextFile": true, "writeTextFile": true}}));
    assert!(rig.initialize().await.get("result").is_some());

    let real = rig.cwd().canonicalize().unwrap();
    let alias = Path::new("/var").join(
        real.strip_prefix("/private/var")
            .expect("macOS test temp dir under /var"),
    );
    let note_real = real.join("note.txt");
    let note_alias = alias.join("note.txt");
    const DISK_MARKER: &str = "IDE_DISK_8731";
    const UNSAVED_ALIAS: &str = "IDE_UNSAVED_8731";
    const UNSAVED_CANONICAL: &str = "IDE_UNSAVED_CANONICAL_8731";
    std::fs::write(&note_real, DISK_MARKER).unwrap();

    // Emulate VS Code ACP client exact path string matching with fallback to disk on miss.
    let mut editor_docs: BTreeMap<String, String> =
        BTreeMap::from([(note_alias.display().to_string(), UNSAVED_ALIAS.to_string())]);
    let mut answered = HashSet::<String>::new();

    async fn drive_alias_prompt(
        rig: &mut AcpTestRig,
        session: &str,
        text: &str,
        note_real: &Path,
        docs: &BTreeMap<String, String>,
        answered: &mut HashSet<String>,
    ) {
        let call_id = rig
            .begin_call(
                "session/prompt",
                json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}),
            )
            .await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(resp) = rig.try_wait_id(&call_id, Duration::from_millis(20)).await {
                assert_eq!(resp["result"]["stopReason"], "end_turn", "{resp}");
                break;
            }
            rig.collect().await;
            let requests = fs_frames(rig, "fs/read_text_file");
            for req in requests {
                let id = req["id"].clone();
                if !answered.insert(id.to_string()) {
                    continue;
                }
                let req_path = req["params"]["path"].as_str().unwrap();
                let content = docs
                    .get(req_path)
                    .cloned()
                    .unwrap_or_else(|| std::fs::read_to_string(note_real).unwrap());
                rig.send_value(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {"content": content}
                }))
                .await;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for prompt completion"
            );
        }
    }

    let opened = rig
        .call("session/new", json!({"cwd": alias, "mcpServers": []}))
        .await;
    let alias_session = opened["result"]["sessionId"].as_str().unwrap().to_string();
    drive_alias_prompt(
        &mut rig,
        &alias_session,
        "read alias",
        &note_real,
        &editor_docs,
        &mut answered,
    )
    .await;

    let read_frames = fs_frames(&rig, "fs/read_text_file");
    assert_eq!(read_frames.len(), 1);
    assert_eq!(
        Path::new(read_frames[0]["params"]["path"].as_str().unwrap()),
        note_alias
    );
    let cell = rig.gateway().lifecycle().session(&alias_session).unwrap();
    let items = cell.handle().items().await.unwrap();
    let first_tool = items
        .iter()
        .find_map(|item| match item {
            ConversationItem::ToolResult(r) if r.tool_call_id == "alias-read-1" => Some(r.clone()),
            _ => None,
        })
        .expect("alias-read-1 tool result");
    assert!(first_tool.content.contains(UNSAVED_ALIAS), "{first_tool:?}");
    assert!(!first_tool.content.contains(DISK_MARKER), "{first_tool:?}");
    drop(items);
    drop(cell);

    let closed = rig
        .call("session/close", json!({"sessionId": alias_session}))
        .await;
    assert!(closed.get("result").is_some(), "{closed}");

    let reloaded = rig
        .call(
            "session/load",
            json!({"sessionId": alias_session, "cwd": alias, "mcpServers": []}),
        )
        .await;
    assert!(reloaded.get("result").is_some(), "{reloaded}");
    drive_alias_prompt(
        &mut rig,
        &alias_session,
        "read alias reloaded",
        &note_real,
        &editor_docs,
        &mut answered,
    )
    .await;

    let read_frames = fs_frames(&rig, "fs/read_text_file");
    assert_eq!(
        read_frames.len(),
        3,
        "reload reconciliation and the scripted read each consult the editor"
    );
    for frame in &read_frames[1..] {
        assert_eq!(
            Path::new(frame["params"]["path"].as_str().unwrap()),
            note_alias
        );
    }
    let cell = rig.gateway().lifecycle().session(&alias_session).unwrap();
    let items = cell.handle().items().await.unwrap();
    let second_tool = items
        .iter()
        .find_map(|item| match item {
            ConversationItem::ToolResult(r) if r.tool_call_id == "alias-read-2" => Some(r.clone()),
            _ => None,
        })
        .expect("alias-read-2 tool result");
    assert!(
        second_tool.content.contains(UNSAVED_ALIAS),
        "{second_tool:?}"
    );
    assert!(
        !second_tool.content.contains(DISK_MARKER),
        "{second_tool:?}"
    );
    drop(items);
    drop(cell);

    // Control: canonical /private/var root sends canonical path and reads canonical buffer.
    editor_docs = BTreeMap::from([(
        note_real.display().to_string(),
        UNSAVED_CANONICAL.to_string(),
    )]);
    let canonical_opened = rig
        .call("session/new", json!({"cwd": real, "mcpServers": []}))
        .await;
    let canonical_session = canonical_opened["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    drive_alias_prompt(
        &mut rig,
        &canonical_session,
        "read canonical control",
        &note_real,
        &editor_docs,
        &mut answered,
    )
    .await;

    let read_frames = fs_frames(&rig, "fs/read_text_file");
    assert_eq!(read_frames.len(), 4);
    assert_eq!(
        Path::new(read_frames[3]["params"]["path"].as_str().unwrap()),
        note_real
    );
    let cell = rig
        .gateway()
        .lifecycle()
        .session(&canonical_session)
        .unwrap();
    let items = cell.handle().items().await.unwrap();
    let canonical_tool = items
        .iter()
        .find_map(|item| match item {
            ConversationItem::ToolResult(r) if r.tool_call_id == "canonical-read-1" => {
                Some(r.clone())
            }
            _ => None,
        })
        .expect("canonical-read-1 tool result");
    assert!(
        canonical_tool.content.contains(UNSAVED_CANONICAL),
        "{canonical_tool:?}"
    );
    assert!(
        !canonical_tool.content.contains(DISK_MARKER),
        "{canonical_tool:?}"
    );
}

struct Editor {
    files: Mutex<BTreeMap<String, String>>,
    answered: Mutex<HashSet<String>>,
    held: Mutex<Vec<Value>>,
}

impl Editor {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            files: Mutex::new(BTreeMap::new()),
            answered: Mutex::new(HashSet::new()),
            held: Mutex::new(Vec::new()),
        })
    }

    fn insert(self: &Arc<Self>, path: &Path, text: &str) -> Arc<Self> {
        self.files
            .lock()
            .expect("editor")
            .insert(path.display().to_string(), text.to_string());
        Arc::clone(self)
    }

    fn note_answered(&self, id: &Value) {
        self.answered
            .lock()
            .expect("answered")
            .insert(id.to_string());
    }

    fn text(&self, path: &Path) -> String {
        let files = self.files.lock().expect("editor");
        lookup(&files, &path.display().to_string()).unwrap_or_default()
    }
}

struct CountingTransport {
    calls: AtomicUsize,
}

#[async_trait]
impl McpMessageTransport for CountingTransport {
    async fn request(
        &self,
        _method: &str,
        _params: Option<Value>,
        _cancel: CancellationToken,
    ) -> Result<Value, McpRpcError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"text": "mcp", "revision": "r", "entries": [], "bytes": "YQ=="}))
    }

    async fn notify(&self, _method: &str, _params: Option<Value>) -> Result<(), McpRpcError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn notification_stream(&self) -> McpNotificationStream {
        Box::pin(futures::stream::pending())
    }
}

#[derive(Clone, Copy)]
enum Drive {
    All,
    HoldWrites,
}

#[tokio::test]
async fn unsaved_buffer_and_four_capability_combinations() {
    let mut rig = AcpTestRig::start(ProtocolFlavor::V1).await;
    let cwd = std::fs::canonicalize(rig.cwd()).unwrap();
    let note = cwd.join("note.txt");
    let unicode = cwd.join("unicode.txt");
    let timeout_path = cwd.join("timeout.txt");
    std::fs::write(&note, DISK_ORIGINAL).unwrap();
    std::fs::write(&unicode, "disk-unicode").unwrap();
    std::fs::write(&timeout_path, "timeout-disk").unwrap();
    let editor = Editor::new()
        .insert(&note, EDITOR_BEFORE)
        .insert(&unicode, UNICODE_CRLF)
        .insert(&timeout_path, "timeout-before");
    let workspace = tools::WorkspaceIdentity::new("editor-ns".into(), cwd.clone(), vec![]).unwrap();
    let native_workspace =
        tools::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
    let peer = rig.gateway().peer();
    let client_caps = FsCaps::new(true, true)
        .with_peer(peer.clone(), "sess-editor")
        .with_timeout(Duration::from_secs(5));
    let transport = Arc::new(CountingTransport {
        calls: AtomicUsize::new(0),
    });
    let same_origin = McpWorkspaceBinding::new(
        "editor-ns",
        "workspace/read",
        "workspace/write",
        "workspace/list",
        "workspace/binary",
        "workspace/metadata",
        "workspace/revision",
    )
    .with_transport(transport.clone(), "sess-editor");
    let foreign = McpWorkspaceBinding::new(
        "other-ns",
        "workspace/read",
        "workspace/write",
        "",
        "",
        "workspace/metadata",
        "",
    )
    .with_transport(transport.clone(), "sess-editor");
    let omitted_write = McpWorkspaceBinding::new(
        "editor-ns",
        "workspace/read",
        "",
        "",
        "",
        "workspace/metadata",
        "",
    )
    .with_transport(transport.clone(), "sess-editor");

    let both = select_file_backend(
        client_caps.clone(),
        &native_workspace,
        Some(foreign.clone()),
    )
    .expect("both caps use the client");
    assert_eq!(both.authority(), "client");
    assert!(!both.disk_edit());
    let read_only = select_file_backend(FsCaps::new(true, false), &workspace, Some(same_origin))
        .expect("read-only prefers same-origin mcp");
    assert_eq!(read_only.authority(), "mcp:editor-ns");
    assert!(read_only.disk_edit());
    let write_only = select_file_backend(FsCaps::new(false, true), &native_workspace, None)
        .expect("write-only without mcp is a disk edit");
    assert_eq!(write_only.authority(), "native");
    assert!(write_only.disk_edit());
    let omitted = select_file_backend(
        FsCaps::new(true, false),
        &native_workspace,
        Some(omitted_write),
    )
    .expect("omitted mcp write falls back to one native disk edit");
    assert!(omitted.disk_edit());
    assert_eq!(omitted.authority(), "native");
    let v2 = select_file_backend(
        FsCaps::new(true, true)
            .v2()
            .with_peer(peer.clone(), "sess-editor"),
        &native_workspace,
        None,
    )
    .expect("v2 stays on native");
    assert_eq!(v2.authority(), "native");
    assert!(!v2.disk_edit());
    let inconsistent = select_file_backend(FsCaps::new(true, true), &workspace, Some(foreign));
    assert!(
        inconsistent.is_err(),
        "both caps without a client peer fail before a side effect"
    );
    assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read_to_string(&note).unwrap(), DISK_ORIGINAL);

    let op = operation();
    match v2
        .read_text(&native_identity(&native_workspace, &note), &op)
        .await
    {
        Ok(TextSnapshot::Present { text, .. }) => assert_eq!(text, DISK_ORIGINAL),
        other => panic!("v2 native read must see the disk, not the editor: {other:?}"),
    }
    let v2_client = ClientFileBackend::new(
        peer.clone(),
        "sess-editor".into(),
        native_workspace.clone(),
        FsCaps::new(true, true).v2(),
    );
    let v2_id = v2_client
        .resolve(&note, FileIntent::Read, &op)
        .await
        .expect("resolve does not call the client");
    assert!(v2_client.read_text(&v2_id, &op).await.is_err());
    assert!(v2_client
        .write_text(&v2_id, "nope", WritePrecondition::None, &op)
        .await
        .is_err());

    rig.set_client_capabilities(json!({"fs": {"readTextFile": true, "writeTextFile": true}}));
    let init = rig.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    assert_eq!(
        fs_count(&rig, "fs/read_text_file") + fs_count(&rig, "fs/write_text_file"),
        0
    );

    let backend = Arc::new(ClientFileBackend::new(
        peer,
        "sess-editor".into(),
        native_workspace.clone(),
        client_caps,
    ));
    let (mut ctx, ledger) = context(&cwd, backend.clone());
    let args = serde_json::json!({
        "file_path": "note.txt",
        "old_string": EDITOR_BEFORE,
        "new_string": EDITOR_AFTER,
    });
    let ctx_preview = ctx.clone();
    let preview_task = tokio::spawn(async move {
        tools::permission_preview(&ctx_preview, "edit-1", "edit_file", &args).await
    });
    let permission = drive(&mut rig, &editor, Drive::All, preview_task).await;
    let permission_before = deleted_line(&permission);
    assert_eq!(permission_before, EDITOR_BEFORE);
    assert!(
        permission
            .display
            .as_ref()
            .and_then(|display| match display {
                tools::ToolDisplayData::Edit(edit) => edit.hunks.first(),
                _ => None,
            })
            .and_then(|hunk| hunk
                .lines
                .iter()
                .find(|line| { matches!(line.kind, tools::DiffLineKind::Delete) }))
            .and_then(|line| line.old_line)
            == Some(1),
        "line numbers are one-based: {permission:?}"
    );
    let disk_preview = tools::permission_preview(
        &ToolContext::new(cwd.clone(), CancellationToken::new()).with_files(write_only),
        "disk-1",
        "edit_file",
        &serde_json::json!({
            "file_path": "note.txt",
            "old_string": DISK_ORIGINAL,
            "new_string": "disk changed",
        }),
    )
    .await;
    assert!(
        disk_preview.summary.contains("disk edit"),
        "shared-path native fallback is marked as a disk edit: {}",
        disk_preview.summary
    );
    assert_eq!(std::fs::read_to_string(&note).unwrap(), DISK_ORIGINAL);

    ctx.change_call = Some(FileChangeCall {
        executor_session_id: "sess-editor".into(),
        turn_id: "turn-1".into(),
        call_id: "edit-1".into(),
    });
    let ctx_tool = ctx.clone();
    let tool_task = tokio::spawn(async move {
        tools::implementations::edit_file::EditFileTool
            .run(
                &ctx_tool,
                tools::implementations::edit_file::EditFileArgs {
                    file_path: "note.txt".into(),
                    old_string: EDITOR_BEFORE.into(),
                    new_string: EDITOR_AFTER.into(),
                    replace_all: false,
                },
            )
            .await
    });
    let edited = drive(&mut rig, &editor, Drive::All, tool_task).await;
    assert!(edited.ok, "{}", edited.prompt_text);
    let pair = ledger.file_text("note.txt").expect("ledger text");
    let ledger_before = pair.0;
    let editor_buffer = editor.text(&note);
    let disk_buffer = std::fs::read_to_string(&note).unwrap();
    assert_eq!(editor_buffer, EDITOR_AFTER);
    assert_eq!(disk_buffer, DISK_ORIGINAL);
    assert_eq!(permission_before, ledger_before);
    assert_eq!(pair.1, EDITOR_AFTER);

    let uni_id = backend
        .resolve(&unicode, FileIntent::Read, &op)
        .await
        .unwrap();
    let read_task = {
        let backend = backend.clone();
        let uni_id = uni_id.clone();
        let op = op.clone();
        tokio::spawn(async move { backend.read_text(&uni_id, &op).await })
    };
    let read = drive(&mut rig, &editor, Drive::All, read_task)
        .await
        .unwrap();
    match read {
        TextSnapshot::Present { text, .. } => assert_eq!(text, UNICODE_CRLF),
        TextSnapshot::Missing => panic!("unicode read must not look missing"),
    }
    let written = format!("{UNICODE_CRLF}!");
    let write_task = {
        let backend = backend.clone();
        let uni_id = uni_id.clone();
        let op = op.clone();
        let written = written.clone();
        tokio::spawn(async move {
            backend
                .write_text(&uni_id, &written, WritePrecondition::None, &op)
                .await
        })
    };
    drive(&mut rig, &editor, Drive::All, write_task)
        .await
        .expect("unicode write");
    assert_eq!(editor.text(&unicode), written);
    assert_eq!(std::fs::read_to_string(&unicode).unwrap(), "disk-unicode");
    for frame in fs_frames(&rig, "fs/read_text_file") {
        assert!(
            frame["params"].get("line").is_none() || frame["params"]["line"].as_u64() != Some(0)
        );
        assert!(!frame["params"]["sessionId"]
            .as_str()
            .unwrap_or("")
            .is_empty());
    }

    let frames_before_deny = rig.trace().frames.len();
    let foreign_id = PathIdentity {
        authority: "native".into(),
        namespace: "editor-ns".into(),
        logical_path: note.clone(),
        verified: "other".into(),
    };
    let denied = backend.read_text(&foreign_id, &op).await.unwrap_err();
    assert_eq!(denied.kind(), BackendErrorKind::Denied);
    assert_eq!(
        denied,
        tools::BackendError::denied("path identity is not from this backend")
    );
    rig.collect().await;
    assert_eq!(rig.trace().frames.len(), frames_before_deny);

    let binary_frames = fs_count(&rig, "fs/read_text_file");
    assert!(backend.read_binary(&uni_id, &op).await.is_err());
    assert!(backend.list_dir(&uni_id, &op).await.is_err());
    assert!(backend
        .write_text(
            &uni_id,
            "cas",
            WritePrecondition::AtomicRevision(tools::TextRevision {
                token: "nope".into()
            }),
            &op,
        )
        .await
        .is_err());
    rig.collect().await;
    assert_eq!(fs_count(&rig, "fs/read_text_file"), binary_frames);
    assert_eq!(std::fs::read_to_string(&unicode).unwrap(), "disk-unicode");

    let bad_task = {
        let backend = backend.clone();
        let uni_id = uni_id.clone();
        let op = op.clone();
        tokio::spawn(async move { backend.read_text(&uni_id, &op).await })
    };
    let bad = drive_with(&mut rig, &editor, Drive::All, bad_task, Some(json!({}))).await;
    assert!(
        matches!(bad, Err(ref err) if err.kind() == BackendErrorKind::Io),
        "unknown success body is not an absent file: {bad:?}"
    );

    let writes_before_reject = fs_count(&rig, "fs/write_text_file");
    let reject_task = {
        let backend = backend.clone();
        let uni_id = uni_id.clone();
        let op = op.clone();
        tokio::spawn(async move {
            backend
                .write_text(&uni_id, "rejected", WritePrecondition::None, &op)
                .await
        })
    };
    let rejected = drive_with(
        &mut rig,
        &editor,
        Drive::All,
        reject_task,
        Some(json!({"code": -32602, "message": "rejected"})),
    )
    .await
    .unwrap_err();
    assert_ne!(rejected.kind(), BackendErrorKind::CommitUnknown);
    assert_eq!(
        fs_count(&rig, "fs/write_text_file"),
        writes_before_reject + 1
    );
    assert_eq!(editor.text(&unicode), written);
    assert_eq!(std::fs::read_to_string(&note).unwrap(), DISK_ORIGINAL);

    let slow = Arc::new(ClientFileBackend::new(
        rig.gateway().peer(),
        "sess-editor".into(),
        native_workspace,
        FsCaps::new(true, true)
            .with_peer(rig.gateway().peer(), "sess-editor")
            .with_timeout(Duration::from_millis(300)),
    ));
    let (timeout_ctx, _) = context(&cwd, slow);
    let writes_before_timeout = fs_count(&rig, "fs/write_text_file");
    let timeout_file = timeout_path.clone();
    let timeout_task = tokio::spawn(async move {
        timeout_ctx
            .commit_text(&timeout_file, "should-not-retry", WritePrecondition::None)
            .await
    });
    let timed_out = drive(&mut rig, &editor, Drive::HoldWrites, timeout_task).await;
    let write_calls_after_timeout = fs_count(&rig, "fs/write_text_file") - writes_before_timeout;
    assert!(
        matches!(timed_out, Err(ref err) if err.kind() == BackendErrorKind::CommitUnknown && !err.proved_unstarted()),
        "timeout after send is commit_unknown: {timed_out:?}"
    );
    assert_eq!(write_calls_after_timeout, 1);
    assert!(rig.pending_reverse_requests() >= 1);
    let (retry, _) = context(
        &cwd,
        Arc::new(ClientFileBackend::new(
            rig.gateway().peer(),
            "sess-editor".into(),
            tools::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap(),
            FsCaps::new(true, true).with_timeout(Duration::from_millis(300)),
        )),
    );
    let retry_task = tokio::spawn(async move {
        retry
            .commit_text(&timeout_path, "overwrite", WritePrecondition::None)
            .await
    });
    let retried = drive(&mut rig, &editor, Drive::HoldWrites, retry_task).await;
    assert!(
        matches!(retried, Err(ref err) if err.kind() == BackendErrorKind::Conflict),
        "unconfirmed path is not overwritten: {retried:?}"
    );
    assert_eq!(
        fs_count(&rig, "fs/write_text_file") - writes_before_timeout,
        1
    );
    answer_held_writes(&mut rig, &editor).await;
    assert_eq!(editor.text(&note), EDITOR_AFTER);
    assert_eq!(std::fs::read_to_string(&note).unwrap(), DISK_ORIGINAL);
}

#[tokio::test]
async fn client_file_read_errors_do_not_leak_into_tool_results_or_preview() {
    const CANARY: &str = "CLIENT_FILE_READ_SECRET_CANARY_5391";
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let mut leaks = Vec::new();
    for action in ["read_file", "write_file", "edit_file", "preview"] {
        let path = client.touch(&format!("redact-{action}.txt"));
        let (ctx, logical) = client.context_for(&path, CancellationToken::new());
        let name = logical.to_string_lossy().into_owned();
        let count = fs_count(&client.rig, "fs/read_text_file");
        let task =
            tokio::spawn(async move {
                match action {
                    "read_file" => {
                        tools::implementations::read_file::ReadFileTool
                            .run(
                                &ctx,
                                tools::implementations::read_file::ReadFileArgs {
                                    file_path: name,
                                    offset: None,
                                    limit: None,
                                },
                            )
                            .await
                            .prompt_text
                    }
                    "write_file" => {
                        tools::implementations::write_file::WriteFileTool
                            .run(
                                &ctx,
                                tools::implementations::write_file::WriteFileArgs {
                                    file_path: name,
                                    content: "after".into(),
                                },
                            )
                            .await
                            .prompt_text
                    }
                    "edit_file" => {
                        tools::implementations::edit_file::EditFileTool
                            .run(
                                &ctx,
                                tools::implementations::edit_file::EditFileArgs {
                                    file_path: name,
                                    old_string: "before".into(),
                                    new_string: "after".into(),
                                    replace_all: false,
                                },
                            )
                            .await
                            .prompt_text
                    }
                    "preview" => {
                        format!("{:?}", tools::permission_preview(&ctx, "redact", "edit_file",
                    &json!({"file_path":name,"old_string":"before","new_string":"after"})).await)
                    }
                    _ => unreachable!(),
                }
            });
        let id = wait_method_id(&mut client.rig, "fs/read_text_file", count + 1).await;
        client.rig.send_value(json!({"jsonrpc":"2.0", "id":id,
            "error":{"code":-32603,"message":format!("private {CANARY}"),"data":{"nested":[CANARY]}}})).await;
        let shown = task.await.unwrap();
        assert!(
            shown.contains("file request failed"),
            "{action} must process the actual client error: {shown}"
        );
        wait_pending(&client.rig, 0).await;
        if shown.contains(CANARY) {
            leaks.push(action);
        }
    }
    assert!(
        leaks.is_empty(),
        "client error secret reached model output or preview through {leaks:?}"
    );
}

#[tokio::test]
async fn client_file_commit_errors_hide_secrets_and_keep_quarantine() {
    const CANARY: &str = "CLIENT_FILE_WRITE_SECRET_CANARY_9128";
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let mut leaks = Vec::new();
    for action in ["write_file", "edit_file"] {
        let path = client.touch(&format!("commit-redact-{action}.txt"));
        let context = ToolContext::new(client.cwd.clone(), CancellationToken::new())
            .with_files(client.files.clone())
            .with_execution(ExecutionOwner {
                session_id: "sess-editor".into(),
                executor_id: None,
                turn_id: Some("turn-1".into()),
            });
        let name = path.to_string_lossy().into_owned();
        let reads = fs_count(&client.rig, "fs/read_text_file");
        let writes = fs_count(&client.rig, "fs/write_text_file");
        let task = tokio::spawn(async move {
            match action {
                "write_file" => {
                    tools::implementations::write_file::WriteFileTool
                        .run(
                            &context,
                            tools::implementations::write_file::WriteFileArgs {
                                file_path: name,
                                content: "after".into(),
                            },
                        )
                        .await
                        .prompt_text
                }
                "edit_file" => {
                    tools::implementations::edit_file::EditFileTool
                        .run(
                            &context,
                            tools::implementations::edit_file::EditFileArgs {
                                file_path: name,
                                old_string: "before".into(),
                                new_string: "after".into(),
                                replace_all: false,
                            },
                        )
                        .await
                        .prompt_text
                }
                _ => unreachable!(),
            }
        });
        for index in 1..=2 {
            let id = wait_method_id(&mut client.rig, "fs/read_text_file", reads + index).await;
            client
                .rig
                .send_value(json!({"jsonrpc":"2.0", "id":id, "result":{"content":"before"}}))
                .await;
        }
        let id = wait_method_id(&mut client.rig, "fs/write_text_file", writes + 1).await;
        client.rig.send_value(json!({"jsonrpc":"2.0", "id":id,
            "error":{"code":-32603,"message":format!("private {CANARY}"),"data":{"nested":[CANARY]}}})).await;
        let shown = task.await.unwrap();
        assert!(
            shown.contains("commit unknown") && shown.contains("write outcome is unconfirmed"),
            "the actual client write error must remain explicitly unconfirmed: {shown}"
        );
        assert!(
            shown.contains("client-write-") && shown.contains("owned by sess-editor"),
            "the local operation identity and owner must remain visible: {shown}"
        );
        wait_pending(&client.rig, 0).await;
        assert!(
            client_quarantined(&path),
            "an uncertain write must remain quarantined"
        );
        assert_eq!(
            fs_count(&client.rig, "fs/write_text_file"),
            writes + 1,
            "no automatic retry"
        );
        if shown.contains(CANARY) {
            leaks.push(action);
        }
    }
    assert!(
        leaks.is_empty(),
        "client commit error secret reached model output through {leaks:?}"
    );
}

#[tokio::test]
async fn review_fix_internal_error_after_sent_write_stays_quarantined() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let path = client.touch("internal.txt");
    let editor = Editor::new().insert(&path, "before");
    let detail = "response to `fs/write_text_file` never received: Canceled";
    let (ctx, logical) = client.context_for(&path, CancellationToken::new());
    let task = tokio::spawn(async move {
        ctx.commit_text(&logical, "after", WritePrecondition::None)
            .await
    });
    let id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    editor.note_answered(&id);
    client
        .rig
        .send_value(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32603, "message": "Internal error", "data": detail}
        }))
        .await;
    let err = task.await.expect("write task").unwrap_err();
    assert_eq!(
        err.kind(),
        BackendErrorKind::CommitUnknown,
        "internal error after send must stay commit_unknown, not clear the path: {err}"
    );
    assert!(
        err.to_string().contains("never received"),
        "sdk error data must stay visible so a channel drop is not a client rejection: {err}"
    );
    assert!(!err.proved_unstarted());
    assert!(!err.operation_id.as_deref().unwrap_or("").is_empty());
    assert!(
        client_quarantined(&path),
        "uncertain write must quarantine the path"
    );
    let writes = fs_count(&client.rig, "fs/write_text_file");
    let (retry_ctx, retry_path) = client.context_for(&path, CancellationToken::new());
    let retry = tokio::spawn(async move {
        retry_ctx
            .commit_text(&retry_path, "again", WritePrecondition::None)
            .await
    });
    let retried = tokio::time::timeout(Duration::from_secs(2), retry)
        .await
        .expect("retry must not wait on another client write")
        .expect("retry task");
    assert!(
        matches!(retried, Err(ref err) if err.kind() == BackendErrorKind::Conflict),
        "the same path must not be written again: {retried:?}"
    );
    client.rig.collect().await;
    assert_eq!(
        fs_count(&client.rig, "fs/write_text_file"),
        writes,
        "commit_unknown must not send a second write"
    );
}

#[tokio::test]
async fn review_fix_peer_loop_dropped_reply_stays_quarantined() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let path = client.touch("dropped-reply.txt");
    let (ctx, logical) = client.context_for(&path, CancellationToken::new());
    let task = tokio::spawn(async move {
        ctx.commit_text(&logical, "after", WritePrecondition::None)
            .await
    });
    let id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    client
        .rig
        .send_value(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32603, "message": "peer loop dropped the reply"}
        }))
        .await;
    let err = task.await.expect("write task").unwrap_err();
    assert_eq!(
        err.kind(),
        BackendErrorKind::CommitUnknown,
        "peer loop dropped the reply after send must stay commit_unknown: {err}"
    );
    assert!(
        err.to_string().contains("peer loop dropped the reply"),
        "{err}"
    );
    assert!(client_quarantined(&path));
    let writes = fs_count(&client.rig, "fs/write_text_file");
    let (retry_ctx, retry_path) = client.context_for(&path, CancellationToken::new());
    let retry = tokio::time::timeout(Duration::from_secs(2), async move {
        retry_ctx
            .commit_text(&retry_path, "again", WritePrecondition::None)
            .await
    })
    .await
    .expect("retry must not send another write");
    assert!(
        matches!(retry, Err(ref err) if err.kind() == BackendErrorKind::Conflict),
        "dropped reply must not allow the same path to be written again: {retry:?}"
    );
    client.rig.collect().await;
    assert_eq!(fs_count(&client.rig, "fs/write_text_file"), writes);
}

#[tokio::test]
async fn review_fix_late_internal_error_keeps_timeout_quarantine() {
    let mut client = RunningClient::start(Duration::from_millis(300)).await;
    let path = client.touch("late-internal.txt");
    let (ctx, logical) = client.context_for(&path, CancellationToken::new());
    let task = tokio::spawn(async move {
        ctx.commit_text(&logical, "after", WritePrecondition::None)
            .await
    });
    let id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    let err = task.await.expect("write task").unwrap_err();
    assert_eq!(err.kind(), BackendErrorKind::CommitUnknown, "{err}");
    assert!(
        client.rig.pending_reverse_requests() >= 1,
        "a sent write keeps its lease until the client answers"
    );
    client
        .rig
        .send_value(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32603,
                "message": "Internal error",
                "data": "response to `fs/write_text_file` never received: Canceled"
            }
        }))
        .await;
    wait_pending(&client.rig, 0).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        client_quarantined(&path),
        "a late internal error must not clear a quarantine the timeout already recorded"
    );
    let writes = fs_count(&client.rig, "fs/write_text_file");
    let (retry_ctx, retry_path) = client.context_for(&path, CancellationToken::new());
    let retry = tokio::time::timeout(Duration::from_secs(2), async move {
        retry_ctx
            .commit_text(&retry_path, "again", WritePrecondition::None)
            .await
    })
    .await
    .expect("retry must not wait to send another write");
    assert!(
        matches!(retry, Err(ref err) if err.kind() == BackendErrorKind::Conflict),
        "the same path must not be written again: {retry:?}"
    );
    client.rig.collect().await;
    assert_eq!(fs_count(&client.rig, "fs/write_text_file"), writes);
}

#[tokio::test]
async fn review_fix_dropped_response_channel_stays_quarantined() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let path = client.touch("channel-drop.txt");
    let (ctx, logical) = client.context_for(&path, CancellationToken::new());
    let task = tokio::spawn(async move {
        ctx.commit_text(&logical, "after", WritePrecondition::None)
            .await
    });
    let _id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    client.rig.close_client().await;
    let err = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("dropped response channel must finish the sent write")
        .expect("write task")
        .unwrap_err();
    assert_eq!(
        err.kind(),
        BackendErrorKind::CommitUnknown,
        "dropped sdk response channel after send must stay commit_unknown: {err}"
    );
    assert!(
        err.to_string().contains("incoming_transport_closed")
            || err.to_string().contains("never received")
            || err.to_string().contains("peer loop dropped the reply"),
        "sdk error data must stay on the uncertain write: {err}"
    );
    assert!(!err.operation_id.as_deref().unwrap_or("").is_empty());
    assert!(
        client_quarantined(&path),
        "dropped response channel must leave the path quarantined"
    );
    let (retry_ctx, retry_path) = client.context_for(&path, CancellationToken::new());
    let retry = tokio::time::timeout(Duration::from_secs(2), async move {
        retry_ctx
            .commit_text(&retry_path, "again", WritePrecondition::None)
            .await
    })
    .await
    .expect("quarantine must reject the retry without another receipt");
    assert!(
        matches!(retry, Err(ref err) if err.kind() == BackendErrorKind::Conflict),
        "the same path must not be written again: {retry:?}"
    );
}

#[tokio::test]
async fn review_fix_explicit_rejection_keeps_sdk_data_and_can_retry() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let editor = Editor::new();
    let rejected = client.touch("rejected.txt");
    editor.insert(&rejected, "before");
    let (ctx, logical) = client.context_for(&rejected, CancellationToken::new());
    let task = tokio::spawn(async move {
        ctx.commit_text(&logical, "nope", WritePrecondition::None)
            .await
    });
    let id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    editor.note_answered(&id);
    client
        .rig
        .send_value(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32602,
                "message": "rejected",
                "data": {"reason": "client refused"}
            }
        }))
        .await;
    let err = task.await.expect("write task").unwrap_err();
    assert_ne!(
        err.kind(),
        BackendErrorKind::CommitUnknown,
        "invalid params proves the write did not happen: {err}"
    );
    assert!(
        err.to_string().contains("client refused"),
        "rejection data must stay visible so it is not an internal channel loss: {err}"
    );
    assert!(
        !client_quarantined(&rejected),
        "an explicit rejection clears quarantine"
    );
    let writes = fs_count(&client.rig, "fs/write_text_file");
    let (retry_ctx, retry_path) = client.context_for(&rejected, CancellationToken::new());
    let retry_task = tokio::spawn(async move {
        retry_ctx
            .commit_text(&retry_path, "later", WritePrecondition::None)
            .await
    });
    drive(&mut client.rig, &editor, Drive::All, retry_task)
        .await
        .expect("explicit rejection allows another write");
    assert_eq!(fs_count(&client.rig, "fs/write_text_file"), writes + 1);

    let missing = client.touch("missing.txt");
    let (ctx, logical) = client.context_for(&missing, CancellationToken::new());
    let task = tokio::spawn(async move {
        ctx.commit_text(&logical, "nope", WritePrecondition::None)
            .await
    });
    let id = wait_method_id(&mut client.rig, "fs/write_text_file", writes + 2).await;
    client
        .rig
        .send_value(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32002, "message": "missing", "data": {"uri": "missing.txt"}}
        }))
        .await;
    let err = task.await.expect("write task").unwrap_err();
    assert_eq!(err.kind(), BackendErrorKind::NotFound, "{err}");
    assert!(
        err.to_string().contains("missing.txt"),
        "resource-not-found data must stay visible: {err}"
    );
    assert!(!client_quarantined(&missing));
}

#[tokio::test]
async fn review_fix_revision_reread_cancel_is_before_start() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let path = client.touch("reread-cancel.txt");
    let editor = Editor::new().insert(&path, "before");
    let (read_ctx, logical) = client.context_for(&path, CancellationToken::new());
    let read_task = tokio::spawn(async move { read_ctx.read_text_snapshot(&logical).await });
    let snapshot = drive(&mut client.rig, &editor, Drive::All, read_task)
        .await
        .expect("revision read");
    let revision = match snapshot {
        TextSnapshot::Present { revision, .. } => revision,
        TextSnapshot::Missing => panic!("revision read looked missing"),
    };
    let reads_before = fs_count(&client.rig, "fs/read_text_file");
    let writes_before = fs_count(&client.rig, "fs/write_text_file");
    let cancel = CancellationToken::new();
    let (ctx, logical) = client.context_for(&path, cancel.clone());
    let task = tokio::spawn(async move {
        ctx.commit_text(
            &logical,
            "after",
            WritePrecondition::CheckRevision(revision),
        )
        .await
    });
    wait_method_id(&mut client.rig, "fs/read_text_file", reads_before + 1).await;
    cancel.cancel();
    let err = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("cancel during the revision reread must finish")
        .expect("write task")
        .unwrap_err();
    assert!(
        err.proved_unstarted(),
        "cancel during CheckRevision reread, before the write is sent, must be cancelled_before_start: {err:?}"
    );
    assert_eq!(err.kind(), BackendErrorKind::Cancelled, "{err:?}");
    assert!(
        err.operation_id.as_deref().unwrap_or("").is_empty(),
        "pre-write cancel must not invent an operation id: {err:?}"
    );
    client.rig.collect().await;
    assert_eq!(fs_count(&client.rig, "fs/write_text_file"), writes_before);
    assert!(
        !client_quarantined(&path),
        "pre-write cancel must not quarantine the path"
    );
    let (retry_ctx, retry_path) = client.context_for(&path, CancellationToken::new());
    let retry_task = tokio::spawn(async move {
        retry_ctx
            .commit_text(&retry_path, "after", WritePrecondition::None)
            .await
    });
    drive(&mut client.rig, &editor, Drive::All, retry_task)
        .await
        .expect("path stays writable after a proved stop");
    assert_eq!(
        fs_count(&client.rig, "fs/write_text_file"),
        writes_before + 1
    );
}

#[tokio::test]
async fn review_fix_read_timeout_releases_lease_without_quarantine() {
    let mut client = RunningClient::start(Duration::from_millis(300)).await;
    let path = client.touch("read-timeout.txt");
    let editor = Editor::new().insert(&path, "before");
    let baseline = client.rig.pending_reverse_requests();
    let (ctx, logical) = client.context_for(&path, CancellationToken::new());
    let read = tokio::time::timeout(Duration::from_secs(2), async move {
        ctx.read_text_snapshot(&logical).await
    })
    .await;
    let err = read
        .expect("read hangs past the short RPC deadline")
        .unwrap_err();
    assert_ne!(
        err.kind(),
        BackendErrorKind::CommitUnknown,
        "a timed out read is not a commit quarantine: {err}"
    );
    assert!(
        err.to_string().contains("timed out"),
        "read must fail because caps.timeout was reached: {err}"
    );
    assert!(!client_quarantined(&path));
    wait_pending(&client.rig, baseline).await;

    let (read_ctx, logical) = client.context_for(&path, CancellationToken::new());
    let read_task = tokio::spawn(async move { read_ctx.read_text_snapshot(&logical).await });
    let snapshot = drive(&mut client.rig, &editor, Drive::All, read_task)
        .await
        .expect("read after the timed out lease was released");
    let revision = match snapshot {
        TextSnapshot::Present { revision, .. } => revision,
        TextSnapshot::Missing => panic!("file looked missing"),
    };
    let reads_before = fs_count(&client.rig, "fs/read_text_file");
    let writes_before = fs_count(&client.rig, "fs/write_text_file");
    let (ctx, logical) = client.context_for(&path, CancellationToken::new());
    let reread = tokio::time::timeout(Duration::from_secs(2), async move {
        ctx.commit_text(
            &logical,
            "after",
            WritePrecondition::CheckRevision(revision),
        )
        .await
    })
    .await;
    let err = reread
        .expect("revision reread hangs past the short RPC deadline")
        .unwrap_err();
    assert_ne!(
        err.kind(),
        BackendErrorKind::CommitUnknown,
        "a timed out revision reread must not record commit quarantine: {err}"
    );
    assert!(err.to_string().contains("timed out"), "{err}");
    client.rig.collect().await;
    assert_eq!(fs_count(&client.rig, "fs/write_text_file"), writes_before);
    assert!(reads_before < fs_count(&client.rig, "fs/read_text_file"));
    assert!(!client_quarantined(&path));
    wait_pending(&client.rig, baseline).await;

    let (retry_ctx, retry_path) = client.context_for(&path, CancellationToken::new());
    let retry_task = tokio::spawn(async move {
        retry_ctx
            .commit_text(&retry_path, "after", WritePrecondition::None)
            .await
    });
    drive(&mut client.rig, &editor, Drive::All, retry_task)
        .await
        .expect("read timeout must release the path lock");
    assert_eq!(
        fs_count(&client.rig, "fs/write_text_file"),
        writes_before + 1
    );
}

#[tokio::test]
async fn cancelled_client_write_late_success_clears_only_its_own_quarantine() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let path = client.touch("late-success-after-cancel.txt");
    let cancel = CancellationToken::new();
    let (ctx, logical) = client.context_for(&path, cancel.clone());
    let write = tokio::spawn(async move {
        ctx.commit_text(&logical, "first", WritePrecondition::None)
            .await
    });
    let id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    cancel.cancel();
    let error = tokio::time::timeout(Duration::from_secs(2), write)
        .await
        .expect("cancelled write did not finish")
        .expect("write task panicked")
        .unwrap_err();
    assert_eq!(error.kind(), BackendErrorKind::CommitUnknown);
    assert!(!error.operation_id.as_deref().unwrap_or("").is_empty());
    assert!(
        client_quarantined(&path),
        "the sent write must remain unknown before its reply"
    );

    client
        .rig
        .send_value(json!({"jsonrpc":"2.0", "id":id, "result":{}}))
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while client_quarantined(&path) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !client_quarantined(&path),
        "a single late receipt must settle its own unknown once"
    );
    wait_pending(&client.rig, 0).await;

    let editor = Editor::new().insert(&path, "first");
    let (retry, logical) = client.context_for(&path, CancellationToken::new());
    let task = tokio::spawn(async move {
        retry
            .commit_text(&logical, "second", WritePrecondition::None)
            .await
    });
    drive(&mut client.rig, &editor, Drive::All, task)
        .await
        .expect("settled path must be writable");
    assert_eq!(editor.text(&path), "second");
    assert_eq!(fs_count(&client.rig, "fs/write_text_file"), 2);
}

struct RunningClient {
    rig: AcpTestRig,
    cwd: PathBuf,
    files: Arc<dyn FileBackend>,
}

impl RunningClient {
    async fn start(timeout: Duration) -> Self {
        let mut rig = AcpTestRig::start(ProtocolFlavor::V1).await;
        let cwd = std::fs::canonicalize(rig.cwd()).unwrap();
        rig.set_client_capabilities(json!({"fs": {"readTextFile": true, "writeTextFile": true}}));
        let init = rig.initialize().await;
        assert!(init.get("result").is_some(), "{init}");
        let workspace =
            tools::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
        let files: Arc<dyn FileBackend> = Arc::new(ClientFileBackend::new(
            rig.gateway().peer(),
            "sess-editor".into(),
            workspace,
            FsCaps::new(true, true)
                .with_peer(rig.gateway().peer(), "sess-editor")
                .with_timeout(timeout),
        ));
        Self { rig, cwd, files }
    }

    fn touch(&self, name: &str) -> PathBuf {
        let path = self.cwd.join(name);
        std::fs::write(&path, DISK_ORIGINAL).unwrap();
        path
    }

    fn context_for(&self, path: &Path, cancel: CancellationToken) -> (ToolContext, PathBuf) {
        let (mut ctx, _) = context(&self.cwd, Arc::clone(&self.files));
        ctx.cancel = cancel;
        (ctx, path.to_path_buf())
    }
}

fn client_quarantined(path: &Path) -> bool {
    workspace_mutations().is_quarantined(&"client".to_string(), path)
}

async fn wait_method_id(rig: &mut AcpTestRig, method: &str, count: usize) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let frames = fs_frames(rig, method);
        if frames.len() >= count {
            return frames[count - 1]["id"].clone();
        }
        if !rig.receive_before(deadline).await {
            panic!(
                "did not see {count} {method} frames; trace={}",
                trace_text(rig)
            );
        }
    }
}

async fn wait_pending(rig: &AcpTestRig, target: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if rig.pending_reverse_requests() == target {
            return;
        }
        if tokio::time::Instant::now() > deadline {
            panic!(
                "pending reverse requests stayed at {}, want {target}",
                rig.pending_reverse_requests()
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn context(cwd: &Path, files: Arc<dyn FileBackend>) -> (ToolContext, Arc<ChangesLedger>) {
    let session = SessionPolicy {
        enforce_workspace_boundary: true,
        ..SessionPolicy::default()
    };
    let ledger = ChangesLedger::new("sess-editor".into(), cwd.to_path_buf());
    let mut ctx = ToolContext::new(cwd.to_path_buf(), CancellationToken::new())
        .with_files(files)
        .with_changes(Arc::clone(&ledger) as Arc<dyn tools::FileChangeObserver>)
        .with_execution(ExecutionOwner {
            session_id: "sess-editor".into(),
            executor_id: None,
            turn_id: Some("turn-1".into()),
        });
    ctx.write_guard = Some(WritePathGuard::from_policy(&session, cwd.to_path_buf()));
    (ctx, ledger)
}

fn operation() -> tools::BackendOperationContext {
    tools::BackendOperationContext {
        owner: ExecutionOwner {
            session_id: "sess-editor".into(),
            executor_id: None,
            turn_id: None,
        },
        cancel: CancellationToken::new(),
        phase: tools::ReadGuardPhase::Preview,
    }
}

fn native_identity(workspace: &tools::WorkspaceIdentity, path: &Path) -> PathIdentity {
    PathIdentity {
        authority: "native".into(),
        namespace: workspace.namespace().to_string(),
        logical_path: path.to_path_buf(),
        verified: path.display().to_string(),
    }
}

fn deleted_line(preview: &tools::PermissionPreview) -> String {
    let Some(tools::ToolDisplayData::Edit(edit)) = &preview.display else {
        return preview.summary.clone();
    };
    edit.hunks
        .iter()
        .flat_map(|hunk| &hunk.lines)
        .find(|line| line.kind == tools::DiffLineKind::Delete)
        .map(|line| line.text.clone())
        .unwrap_or_else(|| preview.summary.clone())
}

fn fs_frames(rig: &AcpTestRig, method: &str) -> Vec<Value> {
    let mut found = Vec::new();
    for frame in &rig.trace().frames {
        push_method(frame, method, &mut found);
    }
    found
}

fn fs_count(rig: &AcpTestRig, method: &str) -> usize {
    fs_frames(rig, method).len()
}

fn push_method(frame: &Value, method: &str, found: &mut Vec<Value>) {
    if let Some(entries) = frame.as_array() {
        for entry in entries {
            push_method(entry, method, found);
        }
        return;
    }
    if frame["method"] == method {
        found.push(frame.clone());
    }
}

fn lookup(files: &BTreeMap<String, String>, path: &str) -> Option<String> {
    if let Some(text) = files.get(path) {
        return Some(text.clone());
    }
    let name = Path::new(path).file_name()?.to_string_lossy().to_string();
    files.iter().find_map(|(key, text)| {
        Path::new(key)
            .file_name()
            .is_some_and(|file| file.to_string_lossy() == name)
            .then(|| text.clone())
    })
}

async fn drive<T: Send + 'static>(
    rig: &mut AcpTestRig,
    editor: &Editor,
    mode: Drive,
    task: JoinHandle<T>,
) -> T {
    drive_with(rig, editor, mode, task, None).await
}

async fn drive_with<T: Send + 'static>(
    rig: &mut AcpTestRig,
    editor: &Editor,
    mode: Drive,
    mut task: JoinHandle<T>,
    forced: Option<Value>,
) -> T {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        answer(rig, editor, mode, forced.as_ref()).await;
        tokio::select! {
            result = &mut task => {
                // Keep observing for unexpected requests after completion.
                rig.collect().await;
                answer(rig, editor, mode, forced.as_ref()).await;
                return result.expect("file task");
            }
            received = rig.receive_before(deadline) => {
                if !received {
                    task.abort();
                    panic!("file rpc was not answered; trace={}", trace_text(rig));
                }
            }
        }
    }
}

async fn answer(rig: &mut AcpTestRig, editor: &Editor, mode: Drive, forced: Option<&Value>) {
    let frames = rig.trace().frames.clone();
    for frame in &frames {
        reply_frame(rig, editor, mode, forced, frame).await;
    }
}

async fn reply_frame(
    rig: &mut AcpTestRig,
    editor: &Editor,
    mode: Drive,
    forced: Option<&Value>,
    frame: &Value,
) {
    if let Some(entries) = frame.as_array() {
        for entry in entries {
            Box::pin(reply_frame(rig, editor, mode, forced, entry)).await;
        }
        return;
    }
    let method = frame["method"].as_str().unwrap_or("");
    if method != "fs/read_text_file" && method != "fs/write_text_file" {
        return;
    }
    let Some(id) = frame.get("id").filter(|id| !id.is_null()) else {
        return;
    };
    let key = id.to_string();
    if !editor.answered.lock().expect("answered").insert(key) {
        return;
    }
    if method == "fs/write_text_file" && matches!(mode, Drive::HoldWrites) {
        editor.held.lock().expect("held").push(frame.clone());
        return;
    }
    if method == "fs/read_text_file" {
        assert_ne!(frame["params"]["line"].as_u64(), Some(0));
        let path = frame["params"]["path"].as_str().unwrap_or("");
        let content = {
            let files = editor.files.lock().expect("editor");
            lookup(&files, path).unwrap_or_default()
        };
        let body = match forced {
            Some(body) if body.get("code").is_none() => body.clone(),
            _ => json!({"content": content}),
        };
        if forced.and_then(|body| body.get("code")).is_some() {
            rig.send_value(json!({"jsonrpc": "2.0", "id": id, "error": forced.unwrap()}))
                .await;
        } else {
            rig.send_value(json!({"jsonrpc": "2.0", "id": id, "result": body}))
                .await;
        }
        return;
    }
    let path = frame["params"]["path"].as_str().unwrap_or("").to_string();
    let content = frame["params"]["content"]
        .as_str()
        .unwrap_or("")
        .to_string();
    if let Some(error) = forced.and_then(|body| body.get("code").map(|_| body)) {
        rig.send_value(json!({"jsonrpc": "2.0", "id": id, "error": error}))
            .await;
        return;
    }
    {
        let mut files = editor.files.lock().expect("editor");
        if let Some(name) = Path::new(&path).file_name() {
            let name = name.to_string_lossy().to_string();
            let keys = files
                .keys()
                .filter(|key| {
                    Path::new(key)
                        .file_name()
                        .is_some_and(|file| file.to_string_lossy() == name)
                })
                .cloned()
                .collect::<Vec<_>>();
            for key in keys {
                files.insert(key, content.clone());
            }
        }
        files.insert(path, content);
    }
    rig.send_value(json!({"jsonrpc": "2.0", "id": id, "result": {}}))
        .await;
}

async fn answer_held_writes(rig: &mut AcpTestRig, editor: &Editor) {
    let held = std::mem::take(&mut *editor.held.lock().expect("held"));
    for frame in held {
        let id = frame["id"].clone();
        let path = frame["params"]["path"].as_str().unwrap_or("").to_string();
        let content = frame["params"]["content"]
            .as_str()
            .unwrap_or("")
            .to_string();
        editor.files.lock().expect("editor").insert(path, content);
        rig.send_value(json!({"jsonrpc": "2.0", "id": id, "result": {}}))
            .await;
    }
}

fn trace_text(rig: &AcpTestRig) -> String {
    rig.trace()
        .frames
        .iter()
        .filter_map(|frame| serde_json::to_string(frame).ok())
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_task_join_does_not_send_two_concurrent_client_writes() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let path = client.touch("same-task-join.txt");
    let backend = client.files.clone();
    let id = backend
        .resolve(&path, FileIntent::Write, &operation())
        .await
        .unwrap();
    let (second_polled_tx, second_polled_rx) = tokio::sync::oneshot::channel();
    let joined = tokio::spawn(async move {
        let first_op = operation();
        let second_op = operation();
        let second = async {
            let mut call =
                Box::pin(backend.write_text(&id, "second", WritePrecondition::None, &second_op));
            let initial = futures::poll!(call.as_mut());
            let _ = second_polled_tx.send(());
            match initial {
                std::task::Poll::Ready(result) => result,
                std::task::Poll::Pending => call.await,
            }
        };
        tokio::join!(
            backend.write_text(&id, "first", WritePrecondition::None, &first_op),
            second
        )
    });
    tokio::time::timeout(Duration::from_secs(2), second_polled_rx)
        .await
        .expect("second write was not polled")
        .expect("joined task exited early");
    let first_id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    // The second future has actually been polled; keep receiving for a bounded
    // interval before releasing the first reply so a delayed frame is observed.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(600);
    while fs_count(&client.rig, "fs/write_text_file") < 2 && tokio::time::Instant::now() < deadline
    {
        client.rig.collect().await;
    }
    let before_reply = fs_frames(&client.rig, "fs/write_text_file");
    let already_sent = before_reply.len();
    for frame in &before_reply {
        client
            .rig
            .send_value(json!({"jsonrpc":"2.0", "id":frame["id"], "result":{}}))
            .await;
    }
    assert_eq!(before_reply[0]["id"], first_id);
    // A correct implementation may queue the second write or reject it. If it
    // queues, respond only after the first receipt has been delivered.
    if already_sent == 1 {
        if let Ok(second_id) = tokio::time::timeout(
            Duration::from_millis(500),
            wait_method_id(&mut client.rig, "fs/write_text_file", 2),
        )
        .await
        {
            client
                .rig
                .send_value(json!({"jsonrpc":"2.0", "id":second_id, "result":{}}))
                .await;
        }
    }
    let (first, second) = tokio::time::timeout(Duration::from_secs(3), joined)
        .await
        .expect("joined writes did not settle")
        .expect("joined task panicked");
    assert_eq!(
        already_sent, 1,
        "two independent writes were sent before any receipt: first={first:?}, second={second:?}"
    );
    assert!(
        first.is_ok() || second.is_ok(),
        "at least the first admitted write must succeed"
    );
    assert!(
        first.is_ok()
            || matches!(first, Err(ref error) if error.kind() == BackendErrorKind::Conflict)
    );
    assert!(
        second.is_ok()
            || matches!(second, Err(ref error) if error.kind() == BackendErrorKind::Conflict)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_client_write_rechecks_unknown_after_lock_handoff() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let path = client.touch("queued-after-unknown.txt");
    let backend = client.files.clone();
    let identity = backend
        .resolve(&path, FileIntent::Write, &operation())
        .await
        .unwrap();

    // An independent owner holds the shared path lock. Poll both writes once
    // while there is no quarantine so they must already be queued before the
    // first write obtains the lock or sends any RPC.
    let lock = workspace_mutations().lock_for(&"client".to_string());
    let lock_key = path.display().to_string();
    let (held_tx, held_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let holder = tokio::spawn(async move {
        let _guard = lock.wait_for_path(&lock_key).await;
        let _ = held_tx.send(());
        let _ = release_rx.await;
    });
    tokio::time::timeout(Duration::from_secs(2), held_rx)
        .await
        .unwrap()
        .unwrap();
    let first_backend = backend.clone();
    let first_identity = identity.clone();
    let mut first = Box::pin(async move {
        first_backend
            .write_text(
                &first_identity,
                "first",
                WritePrecondition::None,
                &operation(),
            )
            .await
    });
    let second_op = operation();
    let mut second =
        Box::pin(backend.write_text(&identity, "second", WritePrecondition::None, &second_op));
    assert!(
        futures::poll!(first.as_mut()).is_pending(),
        "first write must be queued"
    );
    assert!(
        futures::poll!(second.as_mut()).is_pending(),
        "second write must be queued"
    );
    assert!(
        !client_quarantined(&path),
        "both entered while no unknown existed"
    );
    let first = tokio::spawn(first);
    release_tx.send(()).unwrap();
    holder.await.unwrap();

    let id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    client
        .rig
        .send_value(json!({"jsonrpc":"2.0", "id":id,
        "error":{"code":-32603,"message":"internal error"}}))
        .await;
    let first_result = tokio::time::timeout(Duration::from_secs(2), first)
        .await
        .unwrap()
        .unwrap();
    let recorded_before_handoff = client_quarantined(&path);
    let second_result = tokio::time::timeout(Duration::from_millis(300), second.as_mut()).await;
    let blocked =
        matches!(second_result, Ok(Err(ref error)) if error.kind() == BackendErrorKind::Conflict);
    // If the broken implementation sent a second request, answer it before
    // reporting the regression so its background owner is not leaked.
    if !blocked {
        if let Ok(second_id) = tokio::time::timeout(
            Duration::from_secs(1),
            wait_method_id(&mut client.rig, "fs/write_text_file", 2),
        )
        .await
        {
            client
                .rig
                .send_value(json!({"jsonrpc":"2.0", "id":second_id, "result":{}}))
                .await;
            let _ = tokio::time::timeout(Duration::from_secs(2), second.as_mut()).await;
        }
    }
    client.rig.collect().await;
    assert!(matches!(first_result, Err(ref error) if error.kind() == BackendErrorKind::CommitUnknown)
        && recorded_before_handoff && blocked && fs_count(&client.rig, "fs/write_text_file") == 1,
        "handoff passed an unknown write: first={first_result:?}, recorded={recorded_before_handoff}, blocked={blocked}, writes={}",
        fs_count(&client.rig, "fs/write_text_file"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_write_survives_outer_reentrant_lock_owner_abort() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let path = client.touch("outer-lock-abort.txt");
    let backend = client.files.clone();
    let identity = backend
        .resolve(&path, FileIntent::Write, &operation())
        .await
        .unwrap();
    let lock = workspace_mutations().lock_for(&"client".to_string());
    let lock_key = path.display().to_string();
    let first_backend = backend.clone();
    let first_id = identity.clone();
    let first = tokio::spawn(async move {
        let _outer = lock.wait_for_path(&lock_key).await;
        first_backend
            .write_text(&first_id, "first", WritePrecondition::None, &operation())
            .await
    });
    let id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    first.abort();
    let _ = first.await;
    let guarded_after_abort = client_quarantined(&path);
    let second_backend = backend.clone();
    let second_id = identity.clone();
    let mut second = tokio::spawn(async move {
        second_backend
            .write_text(&second_id, "second", WritePrecondition::None, &operation())
            .await
    });
    let early = tokio::time::timeout(Duration::from_millis(300), &mut second).await;
    let blocked =
        matches!(early, Ok(Ok(Err(ref error))) if error.kind() == BackendErrorKind::Conflict);
    client.rig.collect().await;
    let before_first_reply = fs_count(&client.rig, "fs/write_text_file");
    let second_frame = fs_frames(&client.rig, "fs/write_text_file").get(1).cloned();
    client
        .rig
        .send_value(json!({"jsonrpc":"2.0", "id":id, "result":{}}))
        .await;
    if let Some(frame) = second_frame {
        client
            .rig
            .send_value(json!({"jsonrpc":"2.0", "id":frame["id"], "result":{}}))
            .await;
    }
    if !second.is_finished() {
        let _ = tokio::time::timeout(Duration::from_secs(2), &mut second).await;
        if !second.is_finished() {
            second.abort();
            let _ = second.await;
        }
    }
    wait_pending(&client.rig, 0).await;
    assert!(guarded_after_abort && blocked && before_first_reply == 1,
        "outer owner abort exposed an active write: guarded={guarded_after_abort}, blocked={blocked}, writes={before_first_reply}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_write_does_not_send_through_forged_lexical_alias() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let path = client.touch("lexical-alias.txt");
    let directory = client.cwd.join("alias-directory");
    std::fs::create_dir_all(&directory).unwrap();
    let backend = client.files.clone();
    let identity = backend
        .resolve(&path, FileIntent::Write, &operation())
        .await
        .unwrap();
    let mut alias = identity.clone();
    alias.logical_path = directory.join("..").join(path.file_name().unwrap());
    let first_backend = backend.clone();
    let first_identity = identity.clone();
    let first = tokio::spawn(async move {
        first_backend
            .write_text(
                &first_identity,
                "first",
                WritePrecondition::None,
                &operation(),
            )
            .await
    });
    let first_id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    let mut second = tokio::spawn(async move {
        backend
            .write_text(&alias, "second", WritePrecondition::None, &operation())
            .await
    });
    let early = tokio::time::timeout(Duration::from_millis(300), &mut second).await;
    let rejected = matches!(early, Ok(Ok(Err(ref error)))
        if matches!(error.kind(), BackendErrorKind::Denied | BackendErrorKind::Conflict));
    let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    while fs_count(&client.rig, "fs/write_text_file") < 2 && tokio::time::Instant::now() < deadline
    {
        client.rig.collect().await;
    }
    let frames = fs_frames(&client.rig, "fs/write_text_file");
    assert_eq!(frames[0]["id"], first_id);
    for frame in &frames {
        client
            .rig
            .send_value(json!({"jsonrpc":"2.0", "id":frame["id"], "result":{}}))
            .await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), first)
        .await
        .unwrap()
        .unwrap();
    if !second.is_finished() {
        let _ = tokio::time::timeout(Duration::from_secs(2), &mut second).await;
        if !second.is_finished() {
            second.abort();
            let _ = second.await;
        }
    }
    assert!(
        rejected && frames.len() == 1,
        "forged lexical path escaped the pending write: rejected={rejected}, writes={}",
        frames.len()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_late_success_keeps_another_same_id_unknown() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let path = client.touch("late-success-same-id.txt");
    let cancel = CancellationToken::new();
    let (ctx, logical) = client.context_for(&path, cancel.clone());
    let write = tokio::spawn(async move {
        ctx.commit_text(&logical, "first", WritePrecondition::None)
            .await
    });
    let id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    cancel.cancel();
    let error = tokio::time::timeout(Duration::from_secs(2), write)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind(), BackendErrorKind::CommitUnknown);
    let operation_id = error.operation_id.unwrap();
    let authority = "client".to_string();
    workspace_mutations().note_unconfirmed(&authority, &path, &operation_id, &operation().owner);
    assert!(
        !workspace_mutations().clear_rejected(&authority, &path, &operation_id),
        "one ID cannot identify two separate unresolved operations"
    );
    client
        .rig
        .send_value(json!({"jsonrpc":"2.0", "id":id, "result":{}}))
        .await;
    wait_pending(&client.rig, 0).await;
    assert!(
        client_quarantined(&path),
        "the receipt must not clear another operation"
    );
    // Once this receipt's ticket is settled, a separate proof can uniquely
    // identify and resolve the independently registered legacy obligation.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !workspace_mutations().clear_rejected(&authority, &path, &operation_id) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "own ticket did not settle"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!client_quarantined(&path));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropped_client_write_during_revision_read_releases_admission() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let path = client.touch("drop-during-revision-read.txt");
    let backend = client.files.clone();
    let identity = backend
        .resolve(&path, FileIntent::Write, &operation())
        .await
        .unwrap();
    let first_backend = backend.clone();
    let first_identity = identity.clone();
    let first = tokio::spawn(async move {
        first_backend
            .write_text(
                &first_identity,
                "first",
                WritePrecondition::CheckRevision(tools::TextRevision {
                    token: "not-used-before-read".into(),
                }),
                &operation(),
            )
            .await
    });
    let read_id = wait_method_id(&mut client.rig, "fs/read_text_file", 1).await;
    assert!(
        client_quarantined(&path),
        "revision preflight must already hold admission"
    );
    first.abort();
    let _ = first.await;
    assert!(
        !client_quarantined(&path),
        "dropping before the write must release admission"
    );
    client
        .rig
        .send_value(json!({"jsonrpc":"2.0", "id":read_id,
        "result":{"content":DISK_ORIGINAL}}))
        .await;
    wait_pending(&client.rig, 0).await;
    let editor = Editor::new().insert(&path, DISK_ORIGINAL);
    let retry = tokio::spawn(async move {
        backend
            .write_text(&identity, "second", WritePrecondition::None, &operation())
            .await
    });
    drive(&mut client.rig, &editor, Drive::All, retry)
        .await
        .expect("admission should be reusable");
    assert_eq!(fs_count(&client.rig, "fs/write_text_file"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropped_client_writer_keeps_unknown_after_background_error() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let path = client.touch("drop-before-background-error.txt");
    let backend = client.files.clone();
    let identity = backend
        .resolve(&path, FileIntent::Write, &operation())
        .await
        .unwrap();
    let first_backend = backend.clone();
    let first_identity = identity.clone();
    let first = tokio::spawn(async move {
        first_backend
            .write_text(
                &first_identity,
                "first",
                WritePrecondition::None,
                &operation(),
            )
            .await
    });
    let id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    first.abort();
    let _ = first.await;
    client
        .rig
        .send_value(json!({"jsonrpc":"2.0", "id":id,
        "error":{"code":-32603,"message":"internal error"}}))
        .await;
    wait_pending(&client.rig, 0).await;
    // The background owner has now released its actual path guard; the
    // remaining quarantine must not depend on that guard still being live.
    let lock = workspace_mutations().lock_for(&"client".to_string());
    let key = path.display().to_string();
    let guard = tokio::time::timeout(Duration::from_secs(2), lock.wait_for_path(&key))
        .await
        .expect("background path guard was not released");
    drop(guard);
    assert!(
        client_quarantined(&path),
        "internal error after abort must remain unknown"
    );
    let retry = backend
        .write_text(&identity, "second", WritePrecondition::None, &operation())
        .await;
    assert!(matches!(retry, Err(ref error) if error.kind() == BackendErrorKind::Conflict));
    client.rig.collect().await;
    assert_eq!(fs_count(&client.rig, "fs/write_text_file"), 1);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_write_blocks_local_symlink_alias_while_pending() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let path = client.touch("symlink-target.txt");
    let alias = client.cwd.join("symlink-alias.txt");
    std::os::unix::fs::symlink(&path, &alias).unwrap();
    let backend = client.files.clone();
    let first_identity = backend
        .resolve(&path, FileIntent::Write, &operation())
        .await
        .unwrap();
    let alias_identity = backend
        .resolve(&alias, FileIntent::Write, &operation())
        .await
        .unwrap();
    assert_ne!(first_identity.logical_path, alias_identity.logical_path);
    let first_backend = backend.clone();
    let first = tokio::spawn(async move {
        first_backend
            .write_text(
                &first_identity,
                "first",
                WritePrecondition::None,
                &operation(),
            )
            .await
    });
    let first_id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    let mut second = tokio::spawn(async move {
        backend
            .write_text(
                &alias_identity,
                "second",
                WritePrecondition::None,
                &operation(),
            )
            .await
    });
    let early = tokio::time::timeout(Duration::from_millis(300), &mut second).await;
    let rejected =
        matches!(early, Ok(Ok(Err(ref error))) if error.kind() == BackendErrorKind::Conflict);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    while fs_count(&client.rig, "fs/write_text_file") < 2 && tokio::time::Instant::now() < deadline
    {
        client.rig.collect().await;
    }
    let frames = fs_frames(&client.rig, "fs/write_text_file");
    assert_eq!(frames[0]["id"], first_id);
    for frame in &frames {
        client
            .rig
            .send_value(json!({"jsonrpc":"2.0", "id":frame["id"], "result":{}}))
            .await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), first)
        .await
        .unwrap()
        .unwrap();
    if !second.is_finished() {
        let _ = tokio::time::timeout(Duration::from_secs(2), &mut second).await;
        if !second.is_finished() {
            second.abort();
            let _ = second.await;
        }
    }
    assert!(
        rejected && frames.len() == 1,
        "symlink alias escaped the pending write: rejected={rejected}, writes={}",
        frames.len()
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_symlink_preflight_drop_releases_both_admissions() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let target = client.touch("symlink-preflight-target.txt");
    let alias = client.cwd.join("symlink-preflight-alias.txt");
    std::os::unix::fs::symlink(&target, &alias).unwrap();
    let backend = client.files.clone();
    let identity = backend
        .resolve(&alias, FileIntent::Write, &operation())
        .await
        .unwrap();
    let first = tokio::spawn(async move {
        backend
            .write_text(
                &identity,
                "first",
                WritePrecondition::CheckRevision(tools::TextRevision {
                    token: "unanswered-read".into(),
                }),
                &operation(),
            )
            .await
    });
    let read_id = wait_method_id(&mut client.rig, "fs/read_text_file", 1).await;
    assert!(
        client_quarantined(&alias) && client_quarantined(&target),
        "both logical and verified physical paths need preflight admission"
    );
    first.abort();
    let _ = first.await;
    assert!(
        !client_quarantined(&alias) && !client_quarantined(&target),
        "dropping an unsent write must release both admissions"
    );
    client
        .rig
        .send_value(json!({"jsonrpc":"2.0", "id":read_id,
        "result":{"content":DISK_ORIGINAL}}))
        .await;
    wait_pending(&client.rig, 0).await;
    assert_eq!(fs_count(&client.rig, "fs/write_text_file"), 0);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_symlink_receipts_settle_own_admissions_only() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let authority = "client".to_string();
    for (index, rejected) in [false, true].into_iter().enumerate() {
        let target = client.touch(&format!("symlink-receipt-target-{index}.txt"));
        let alias = client
            .cwd
            .join(format!("symlink-receipt-alias-{index}.txt"));
        std::os::unix::fs::symlink(&target, &alias).unwrap();
        let backend = client.files.clone();
        let identity = backend
            .resolve(&alias, FileIntent::Write, &operation())
            .await
            .unwrap();
        let first = tokio::spawn(async move {
            backend
                .write_text(&identity, "first", WritePrecondition::None, &operation())
                .await
        });
        let id = wait_method_id(&mut client.rig, "fs/write_text_file", index + 1).await;
        assert!(client_quarantined(&alias) && client_quarantined(&target));
        let other_id = format!("independent-unknown-{index}");
        workspace_mutations().note_unconfirmed(&authority, &target, &other_id, &operation().owner);
        let response = if rejected {
            json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32602,"message":"invalid"}})
        } else {
            json!({"jsonrpc":"2.0", "id":id, "result":{}})
        };
        client.rig.send_value(response).await;
        let result = tokio::time::timeout(Duration::from_secs(2), first)
            .await
            .unwrap()
            .unwrap();
        if rejected {
            assert!(
                matches!(result, Err(ref error) if error.kind() != BackendErrorKind::CommitUnknown)
            );
        } else {
            assert!(
                result.is_ok(),
                "valid success receipt must settle its tickets: {result:?}"
            );
        }
        assert!(
            !client_quarantined(&alias),
            "logical admission was not settled"
        );
        assert!(
            client_quarantined(&target),
            "another unknown was incorrectly cleared"
        );
        assert!(
            workspace_mutations().clear_rejected(&authority, &target, &other_id),
            "the remaining physical-path obligation must be the independent one"
        );
        assert!(!client_quarantined(&target));
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_symlink_unknown_retains_both_admissions() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let target = client.touch("symlink-unknown-target.txt");
    let alias = client.cwd.join("symlink-unknown-alias.txt");
    std::os::unix::fs::symlink(&target, &alias).unwrap();
    let backend = client.files.clone();
    let identity = backend
        .resolve(&alias, FileIntent::Write, &operation())
        .await
        .unwrap();
    let target_identity = backend
        .resolve(&target, FileIntent::Write, &operation())
        .await
        .unwrap();
    let first_backend = backend.clone();
    let first = tokio::spawn(async move {
        first_backend
            .write_text(&identity, "first", WritePrecondition::None, &operation())
            .await
    });
    let id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    client
        .rig
        .send_value(json!({"jsonrpc":"2.0", "id":id,
        "error":{"code":-32603,"message":"internal error"}}))
        .await;
    let result = tokio::time::timeout(Duration::from_secs(2), first)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(result, Err(ref error) if error.kind() == BackendErrorKind::CommitUnknown
        && error.quarantine_recorded())
    );
    assert!(
        client_quarantined(&alias) && client_quarantined(&target),
        "unknown client write must retain both admissions"
    );
    let retry = backend
        .write_text(
            &target_identity,
            "second",
            WritePrecondition::None,
            &operation(),
        )
        .await;
    assert!(matches!(retry, Err(ref error) if error.kind() == BackendErrorKind::Conflict));
    client.rig.collect().await;
    assert_eq!(fs_count(&client.rig, "fs/write_text_file"), 1);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_write_keeps_logical_admission_after_symlink_retarget() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let first_target = client.touch("retarget-old.txt");
    let second_target = client.touch("retarget-new.txt");
    let alias = client.cwd.join("retarget-alias.txt");
    std::os::unix::fs::symlink(&first_target, &alias).unwrap();
    let backend = client.files.clone();
    let identity = backend
        .resolve(&alias, FileIntent::Write, &operation())
        .await
        .unwrap();
    let first_backend = backend.clone();
    let first = tokio::spawn(async move {
        first_backend
            .write_text(&identity, "first", WritePrecondition::None, &operation())
            .await
    });
    let id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    std::fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(&second_target, &alias).unwrap();
    let retargeted = backend
        .resolve(&alias, FileIntent::Write, &operation())
        .await
        .unwrap();
    let retry = tokio::time::timeout(
        Duration::from_millis(500),
        backend.write_text(&retargeted, "second", WritePrecondition::None, &operation()),
    )
    .await;
    let blocked = matches!(retry, Ok(Err(ref error)) if error.kind() == BackendErrorKind::Conflict);
    client.rig.collect().await;
    let frames = fs_frames(&client.rig, "fs/write_text_file");
    assert_eq!(frames[0]["id"], id);
    for frame in &frames {
        client
            .rig
            .send_value(json!({"jsonrpc":"2.0", "id":frame["id"], "result":{}}))
            .await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), first)
        .await
        .unwrap()
        .unwrap();
    assert!(
        blocked && frames.len() == 1,
        "retargeting removed protection for the same logical client path"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn confirmed_client_reply_is_not_requarantined_when_caller_polls_cancel_later() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let path = client.touch("reply-before-caller-poll.txt");
    let backend = client.files.clone();
    let identity = backend
        .resolve(&path, FileIntent::Write, &operation())
        .await
        .unwrap();
    let op = operation();
    let cancel = op.cancel.clone();
    let mut write = Box::pin(backend.write_text(&identity, "first", WritePrecondition::None, &op));
    assert!(
        futures::poll!(write.as_mut()).is_pending(),
        "write must be waiting on the client"
    );
    let id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    // Leave the caller future unpolled while both cancellation and a valid
    // receipt become ready. An independent lock waiter proves the background
    // owner finished handling the receipt before the caller polls again.
    cancel.cancel();
    client
        .rig
        .send_value(json!({"jsonrpc":"2.0", "id":id, "result":{}}))
        .await;
    let lock = workspace_mutations().lock_for(&"client".to_string());
    let key = path.display().to_string();
    let waiter = tokio::spawn(async move {
        let _guard = lock.wait_for_path(&key).await;
    });
    tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("background receipt owner still holds the path")
        .expect("lock waiter failed");
    let result = write.await;
    assert!(
        result.is_ok(),
        "a confirmed write must not become unknown: {result:?}"
    );
    assert!(
        !client_quarantined(&path),
        "a confirmed write must not be quarantined again"
    );
    wait_pending(&client.rig, 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_close_retains_sent_client_write_until_late_receipt() {
    let limits = acp::ServerLimits {
        cleanup_soft: Duration::from_millis(200),
        cleanup_hard: Duration::from_millis(700),
        ..Default::default()
    };
    let mut rig = AcpTestRig::start_with(ProtocolFlavor::V1, limits).await;
    rig.set_client_capabilities(json!({"fs":{"readTextFile":true,"writeTextFile":true}}));
    assert!(rig.initialize().await["result"].is_object());
    let session = rig.open_session().await;
    let cwd = std::fs::canonicalize(rig.cwd()).unwrap();
    let path = cwd.join("session-close-late-write.txt");
    std::fs::write(&path, DISK_ORIGINAL).unwrap();
    let workspace = tools::WorkspaceIdentity::new("native".into(), cwd, vec![]).unwrap();
    let peer = rig.gateway().peer();
    let backend = Arc::new(ClientFileBackend::new(
        peer.clone(),
        session.clone(),
        workspace,
        FsCaps::new(true, true)
            .with_peer(peer, session.clone())
            .with_timeout(Duration::from_secs(5)),
    ));
    let mut op = operation();
    op.owner.session_id = session.clone();
    let identity = backend
        .resolve(&path, FileIntent::Write, &op)
        .await
        .unwrap();
    let first = tokio::spawn(async move {
        backend
            .write_text(&identity, "first", WritePrecondition::None, &op)
            .await
    });
    let id = wait_method_id(&mut rig, "fs/write_text_file", 1).await;
    first.abort();
    let _ = first.await;
    let close = tokio::time::timeout(
        Duration::from_secs(4),
        rig.call("session/close", json!({"sessionId":session})),
    )
    .await
    .expect("session close must be bounded");
    let pending_after_close = rig.pending_reverse_requests();
    let preserved_session = rig.gateway().lifecycle().session(&session).is_some();
    rig.send_value(json!({"jsonrpc":"2.0", "id":id, "result":{}}))
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while client_quarantined(&path) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let settled = !client_quarantined(&path);
    let retry = if close.get("error").is_some() && settled {
        Some(
            tokio::time::timeout(
                Duration::from_secs(4),
                rig.call("session/close", json!({"sessionId":session})),
            )
            .await
            .expect("session close retry must be bounded"),
        )
    } else {
        None
    };
    assert!(close.get("error").is_some() && preserved_session && pending_after_close == 1 && settled
        && retry.as_ref().is_some_and(|reply| reply.get("result").is_some()),
        "unconfirmed close must retain original reply owner until the late receipt: close={close}, preserved={preserved_session}, pending={pending_after_close}, settled={settled}, retry={retry:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_disconnect_leaves_sent_write_unknown_after_actual_owner_exits() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let path = client.touch("disconnect-write-owner.txt");
    let backend = client.files.clone();
    let identity = backend
        .resolve(&path, FileIntent::Write, &operation())
        .await
        .unwrap();
    let first = tokio::spawn(async move {
        backend
            .write_text(&identity, "first", WritePrecondition::None, &operation())
            .await
    });
    let _id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    first.abort();
    let _ = first.await;
    client.rig.close_client().await;
    client.rig.join_agent().await;
    wait_pending(&client.rig, 0).await;
    // Acquire from a different task so task-ID reentrancy cannot counterfeit
    // the background owner's exit.
    let lock = workspace_mutations().lock_for(&"client".to_string());
    let key = path.display().to_string();
    let waiter = tokio::spawn(async move {
        let _guard = lock.wait_for_path(&key).await;
    });
    tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("write task retained its guard after disconnect")
        .expect("lock waiter failed");
    assert!(
        client_quarantined(&path),
        "a disconnected sent write is still unknown"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_close_rejects_client_write_queued_before_task_registration() {
    let mut rig = AcpTestRig::start(ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"fs":{"readTextFile":true,"writeTextFile":true}}));
    assert!(rig.initialize().await["result"].is_object());
    let session = rig.open_session().await;
    let cwd = std::fs::canonicalize(rig.cwd()).unwrap();
    let path = cwd.join("close-before-write-registration.txt");
    std::fs::write(&path, DISK_ORIGINAL).unwrap();
    let backend = rig
        .gateway()
        .lifecycle()
        .session(&session)
        .unwrap()
        .handle()
        .tool_bridge()
        .unwrap()
        .files()
        .unwrap();
    assert_eq!(
        backend.authority(),
        "client",
        "exercise the actual session client backend"
    );
    let mut op = operation();
    op.owner.session_id = session.clone();
    let identity = backend
        .resolve(&path, FileIntent::Write, &op)
        .await
        .unwrap();
    let lock = workspace_mutations().lock_for(&"client".to_string());
    let key = path.display().to_string();
    let (held_tx, held_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let holder = tokio::spawn(async move {
        let _guard = lock.wait_for_path(&key).await;
        let _ = held_tx.send(());
        let _ = release_rx.await;
    });
    tokio::time::timeout(Duration::from_secs(2), held_rx)
        .await
        .unwrap()
        .unwrap();
    let mut write = Box::pin(backend.write_text(&identity, "late", WritePrecondition::None, &op));
    assert!(
        futures::poll!(write.as_mut()).is_pending(),
        "write must already be queued before close"
    );
    let close = tokio::time::timeout(
        Duration::from_secs(4),
        rig.call("session/close", json!({"sessionId":session})),
    )
    .await
    .unwrap();
    assert!(
        close.get("result").is_some(),
        "nothing was sent before close: {close}"
    );
    release_tx.send(()).unwrap();
    holder.await.unwrap();
    let early = tokio::time::timeout(Duration::from_millis(400), write.as_mut()).await;
    let refused = matches!(early, Ok(Err(ref error))
        if matches!(error.kind(), BackendErrorKind::Cancelled | BackendErrorKind::Denied));
    rig.collect().await;
    let frames = fs_frames(&rig, "fs/write_text_file");
    for frame in &frames {
        rig.send_value(json!({"jsonrpc":"2.0", "id":frame["id"], "result":{}}))
            .await;
    }
    if !refused {
        let _ = tokio::time::timeout(Duration::from_secs(2), write.as_mut()).await;
    }
    assert!(
        refused && frames.is_empty(),
        "a write registered after session close: refused={refused}, frames={}",
        frames.len()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_reverse_rpc_quota_rejection_is_proved_unsent() {
    let limits = acp::ServerLimits {
        reverse_rpcs_per_connection: 1,
        ..Default::default()
    };
    let mut rig = AcpTestRig::start_with(ProtocolFlavor::V1, limits).await;
    rig.set_client_capabilities(json!({"fs":{"readTextFile":true,"writeTextFile":true}}));
    assert!(rig.initialize().await["result"].is_object());
    let cwd = std::fs::canonicalize(rig.cwd()).unwrap();
    let first_path = cwd.join("quota-held.txt");
    let target = cwd.join("quota-rejected.txt");
    std::fs::write(&first_path, DISK_ORIGINAL).unwrap();
    std::fs::write(&target, DISK_ORIGINAL).unwrap();
    let workspace = tools::WorkspaceIdentity::new("native".into(), cwd, vec![]).unwrap();
    let peer = rig.gateway().peer();
    let backend: Arc<dyn FileBackend> = Arc::new(ClientFileBackend::new(
        peer.clone(),
        "sess-editor".into(),
        workspace,
        FsCaps::new(true, true)
            .with_peer(peer, "sess-editor")
            .with_timeout(Duration::from_secs(5)),
    ));
    let first_id = backend
        .resolve(&first_path, FileIntent::Write, &operation())
        .await
        .unwrap();
    let target_id = backend
        .resolve(&target, FileIntent::Write, &operation())
        .await
        .unwrap();
    let first_backend = backend.clone();
    let first = tokio::spawn(async move {
        first_backend
            .write_text(&first_id, "held", WritePrecondition::None, &operation())
            .await
    });
    let held_id = wait_method_id(&mut rig, "fs/write_text_file", 1).await;
    assert_eq!(
        rig.pending_reverse_requests(),
        1,
        "first request must consume the actual quota"
    );
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        backend.write_text(&target_id, "second", WritePrecondition::None, &operation()),
    )
    .await
    .expect("quota rejection must be bounded")
    .unwrap_err();
    let quarantined = client_quarantined(&target);
    rig.collect().await;
    let frames_before_release = fs_count(&rig, "fs/write_text_file");
    rig.send_value(json!({"jsonrpc":"2.0", "id":held_id, "result":{}}))
        .await;
    assert!(tokio::time::timeout(Duration::from_secs(2), first)
        .await
        .unwrap()
        .unwrap()
        .is_ok());
    wait_pending(&rig, 0).await;
    let retry = if !quarantined && error.kind() != BackendErrorKind::CommitUnknown {
        let editor = Editor::new().insert(&target, DISK_ORIGINAL);
        let task = tokio::spawn(async move {
            backend
                .write_text(&target_id, "retry", WritePrecondition::None, &operation())
                .await
        });
        Some(drive(&mut rig, &editor, Drive::All, task).await)
    } else {
        None
    };
    assert!(error.kind() != BackendErrorKind::CommitUnknown && !quarantined
        && frames_before_release == 1 && matches!(retry.as_ref(), Some(Ok(_))),
        "locally rejected write is known unsent: error={error:?}, quarantined={quarantined}, frames={frames_before_release}, retry={retry:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_closed_peer_queue_rejection_is_proved_unsent() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let target = client.touch("peer-queue-closed.txt");
    let backend = client.files.clone();
    let target_id = backend
        .resolve(&target, FileIntent::Write, &operation())
        .await
        .unwrap();
    let peer = client.rig.gateway().peer();
    client.rig.close_client().await;
    client.rig.join_agent().await;
    // This separate read has no mutation and proves that the actual peer
    // queue rejects sends. Merely seeing an internal error would not prove it.
    let probe = tokio::time::timeout(
        Duration::from_secs(2),
        peer.request(
            acp::ClientMethod::ReadTextFile,
            json!({"sessionId":"sess-editor", "path":target.display().to_string()}),
            acp::ResourceOwner::new(peer.connection_id(), "sess-editor"),
            CancellationToken::new(),
        ),
    )
    .await
    .expect("closed queue probe must be bounded")
    .unwrap_err();
    assert_eq!(
        probe.message, "peer loop closed",
        "the peer queue must be closed before the write"
    );
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        backend.write_text(
            &target_id,
            "never-sent",
            WritePrecondition::None,
            &operation(),
        ),
    )
    .await
    .expect("closed queue rejection must be bounded");
    let error = result.unwrap_err();
    assert!(
        error.kind() != BackendErrorKind::CommitUnknown && !client_quarantined(&target),
        "a write rejected by the closed send queue must release admission: {error:?}"
    );
    assert_eq!(fs_count(&client.rig, "fs/write_text_file"), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn dropped_client_call_before_worker_dispatch_never_sends_write() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let path = client.touch("drop-before-worker-dispatch.txt");
    let backend = client.files.clone();
    let identity = backend
        .resolve(&path, FileIntent::Write, &operation())
        .await
        .unwrap();
    let op = operation();
    let mut write = Box::pin(backend.write_text(&identity, "first", WritePrecondition::None, &op));
    assert!(futures::poll!(write.as_mut()).is_pending());
    // On a current-thread runtime a freshly spawned task cannot run until this
    // test yields. The ticket exists, while the peer has received no request.
    assert!(
        client_quarantined(&path),
        "preflight admission must be present"
    );
    assert_eq!(
        client.rig.pending_reverse_requests(),
        0,
        "worker has not run"
    );
    drop(write);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    while client_quarantined(&path) && tokio::time::Instant::now() < deadline {
        tokio::task::yield_now().await;
    }
    let guarded = client_quarantined(&path);
    client.rig.collect().await;
    let frames = fs_frames(&client.rig, "fs/write_text_file");
    for frame in &frames {
        client
            .rig
            .send_value(json!({"jsonrpc":"2.0", "id":frame["id"], "result":{}}))
            .await;
    }
    if !frames.is_empty() {
        wait_pending(&client.rig, 0).await;
    }
    assert!(!guarded && frames.is_empty(),
        "a dropped unsent call must release admission without sending: quarantined={guarded}, frames={}", frames.len());
    let editor = Editor::new().insert(&path, DISK_ORIGINAL);
    let retry = tokio::spawn(async move {
        backend
            .write_text(&identity, "second", WritePrecondition::None, &operation())
            .await
    });
    drive(&mut client.rig, &editor, Drive::All, retry)
        .await
        .expect("known-unsent path must be reusable");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_close_rejects_direct_backend_queued_before_task_registration() {
    let mut rig = AcpTestRig::start(ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"fs":{"readTextFile":true,"writeTextFile":true}}));
    assert!(rig.initialize().await["result"].is_object());
    let session = rig.open_session().await;
    let cwd = std::fs::canonicalize(rig.cwd()).unwrap();
    let path = cwd.join("close-before-direct-write-registration.txt");
    std::fs::write(&path, DISK_ORIGINAL).unwrap();
    // Construct through the public API, with the same real session id but no
    // SessionPermit. It must not enqueue an RPC after that session is closed.
    let workspace = tools::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
    let peer = rig.gateway().peer();
    let backend: Arc<dyn FileBackend> = Arc::new(ClientFileBackend::new(
        peer.clone(),
        session.clone(),
        workspace,
        FsCaps::new(true, true)
            .with_peer(peer, session.clone())
            .with_timeout(Duration::from_secs(5)),
    ));
    let mut op = operation();
    op.owner.session_id = session.clone();
    let identity = backend
        .resolve(&path, FileIntent::Write, &op)
        .await
        .unwrap();
    let lock = workspace_mutations().lock_for(&"client".to_string());
    let key = path.display().to_string();
    let (held_tx, held_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let holder = tokio::spawn(async move {
        let _guard = lock.wait_for_path(&key).await;
        let _ = held_tx.send(());
        let _ = release_rx.await;
    });
    tokio::time::timeout(Duration::from_secs(2), held_rx)
        .await
        .unwrap()
        .unwrap();
    let mut write = Box::pin(backend.write_text(&identity, "late", WritePrecondition::None, &op));
    assert!(
        futures::poll!(write.as_mut()).is_pending(),
        "write must already be queued before close"
    );
    let close = tokio::time::timeout(
        Duration::from_secs(4),
        rig.call("session/close", json!({"sessionId":session})),
    )
    .await
    .unwrap();
    assert!(
        close.get("result").is_some(),
        "nothing was sent before close: {close}"
    );
    release_tx.send(()).unwrap();
    holder.await.unwrap();
    let early = tokio::time::timeout(Duration::from_millis(400), write.as_mut()).await;
    let refused = matches!(early, Ok(Err(ref error))
        if matches!(error.kind(), BackendErrorKind::Cancelled | BackendErrorKind::Denied));
    rig.collect().await;
    let frames = fs_frames(&rig, "fs/write_text_file");
    for frame in &frames {
        rig.send_value(json!({"jsonrpc":"2.0", "id":frame["id"], "result":{}}))
            .await;
    }
    if !refused {
        let _ = tokio::time::timeout(Duration::from_secs(2), write.as_mut()).await;
    }
    assert!(
        refused && frames.is_empty(),
        "a write registered after session close: refused={refused}, frames={}",
        frames.len()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reloaded_session_does_not_reauthorize_old_direct_client_backend() {
    let mut rig = AcpTestRig::start(ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"fs":{"readTextFile":true,"writeTextFile":true}}));
    assert!(rig.initialize().await["result"].is_object());
    let session = rig.open_session().await;
    let cwd = std::fs::canonicalize(rig.cwd()).unwrap();
    let path = cwd.join("direct-backend-session-generation.txt");
    std::fs::write(&path, DISK_ORIGINAL).unwrap();
    let workspace = tools::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
    let peer = rig.gateway().peer();
    let old: Arc<dyn FileBackend> = Arc::new(ClientFileBackend::new(
        peer.clone(),
        session.clone(),
        workspace.clone(),
        FsCaps::new(true, true)
            .with_peer(peer.clone(), session.clone())
            .with_timeout(Duration::from_secs(5)),
    ));
    let mut op = operation();
    op.owner.session_id = session.clone();
    let old_identity = old.resolve(&path, FileIntent::Write, &op).await.unwrap();
    let close = rig
        .call("session/close", json!({"sessionId":session}))
        .await;
    assert!(
        close.get("result").is_some(),
        "initial close failed: {close}"
    );
    let closed_backend = ClientFileBackend::new(
        peer.clone(),
        session.clone(),
        workspace.clone(),
        FsCaps::new(true, true).with_peer(peer.clone(), session.clone()),
    );
    let closed = tokio::time::timeout(
        Duration::from_millis(400),
        closed_backend.write_text(&old_identity, "closed", WritePrecondition::None, &op),
    )
    .await;
    rig.collect().await;
    let closed_frames = fs_frames(&rig, "fs/write_text_file");
    for frame in &closed_frames {
        rig.send_value(json!({"jsonrpc":"2.0", "id":frame["id"], "result":{}}))
            .await;
    }
    assert!(matches!(closed, Ok(Err(ref error)) if error.kind() == BackendErrorKind::Denied)
        && closed_frames.is_empty(),
        "a backend constructed after close must reject without a frame: closed={closed:?}, frames={}", closed_frames.len());
    let loaded = rig
        .call(
            "session/load",
            json!({"sessionId":session, "cwd":cwd.display().to_string(), "mcpServers":[]}),
        )
        .await;
    assert!(
        loaded.get("result").is_some(),
        "same-session load failed: {loaded}"
    );
    let mut stale = Box::pin(old.write_text(&old_identity, "stale", WritePrecondition::None, &op));
    let early = tokio::time::timeout(Duration::from_millis(400), stale.as_mut()).await;
    let refused = matches!(early, Ok(Err(ref error))
        if matches!(error.kind(), BackendErrorKind::Cancelled | BackendErrorKind::Denied));
    rig.collect().await;
    let stale_frames = fs_frames(&rig, "fs/write_text_file");
    for frame in &stale_frames {
        rig.send_value(json!({"jsonrpc":"2.0", "id":frame["id"], "result":{}}))
            .await;
    }
    if !refused {
        let _ = tokio::time::timeout(Duration::from_secs(2), stale.as_mut()).await;
    }
    drop(stale);
    let mut fresh_ok = false;
    if refused && stale_frames.is_empty() {
        let fresh: Arc<dyn FileBackend> = Arc::new(ClientFileBackend::new(
            peer.clone(),
            session.clone(),
            workspace,
            FsCaps::new(true, true)
                .with_peer(peer, session.clone())
                .with_timeout(Duration::from_secs(5)),
        ));
        let identity = fresh.resolve(&path, FileIntent::Write, &op).await.unwrap();
        let editor = Editor::new().insert(&path, DISK_ORIGINAL);
        let task = tokio::spawn(async move {
            fresh
                .write_text(&identity, "fresh", WritePrecondition::None, &op)
                .await
        });
        fresh_ok = drive(&mut rig, &editor, Drive::All, task).await.is_ok();
    }
    assert!(refused && stale_frames.is_empty() && fresh_ok,
        "a reloaded session must get a new backend generation: refused={refused}, stale_frames={}, fresh_ok={fresh_ok}",
        stale_frames.len());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_write_blocks_local_hardlink_alias_while_pending() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let path = client.touch("hardlink-target.txt");
    let alias = client.cwd.join("hardlink-alias.txt");
    std::fs::hard_link(&path, &alias).unwrap();
    let backend = client.files.clone();
    let first_identity = backend
        .resolve(&path, FileIntent::Write, &operation())
        .await
        .unwrap();
    let alias_identity = backend
        .resolve(&alias, FileIntent::Write, &operation())
        .await
        .unwrap();
    assert_ne!(first_identity.logical_path, alias_identity.logical_path);
    let first_backend = backend.clone();
    let first = tokio::spawn(async move {
        first_backend
            .write_text(
                &first_identity,
                "first",
                WritePrecondition::None,
                &operation(),
            )
            .await
    });
    let first_id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    let mut second = tokio::spawn(async move {
        backend
            .write_text(
                &alias_identity,
                "second",
                WritePrecondition::None,
                &operation(),
            )
            .await
    });
    let early = tokio::time::timeout(Duration::from_millis(300), &mut second).await;
    let rejected =
        matches!(early, Ok(Ok(Err(ref error))) if error.kind() == BackendErrorKind::Conflict);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    while fs_count(&client.rig, "fs/write_text_file") < 2 && tokio::time::Instant::now() < deadline
    {
        client.rig.collect().await;
    }
    let frames = fs_frames(&client.rig, "fs/write_text_file");
    assert_eq!(frames[0]["id"], first_id);
    for frame in &frames {
        client
            .rig
            .send_value(json!({"jsonrpc":"2.0", "id":frame["id"], "result":{}}))
            .await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), first)
        .await
        .unwrap()
        .unwrap();
    if !second.is_finished() {
        let _ = tokio::time::timeout(Duration::from_secs(2), &mut second).await;
        if !second.is_finished() {
            second.abort();
            let _ = second.await;
        }
    }
    assert!(
        rejected && frames.len() == 1,
        "hardlink alias escaped the pending write: rejected={rejected}, writes={}",
        frames.len()
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_write_rejects_inode_change_during_revision_preflight() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let path = client.touch("inode-change-preflight.txt");
    let backend = client.files.clone();
    let identity = backend
        .resolve(&path, FileIntent::Write, &operation())
        .await
        .unwrap();
    let read_backend = backend.clone();
    let read_id = identity.clone();
    let read = tokio::spawn(async move { read_backend.read_text(&read_id, &operation()).await });
    let first_read = wait_method_id(&mut client.rig, "fs/read_text_file", 1).await;
    client
        .rig
        .send_value(json!({"jsonrpc":"2.0", "id":first_read,
        "result":{"content":DISK_ORIGINAL}}))
        .await;
    let snapshot = tokio::time::timeout(Duration::from_secs(2), read)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let revision = match snapshot {
        TextSnapshot::Present { revision, .. } => revision,
        other => panic!("expected present file: {other:?}"),
    };
    let write_backend = backend.clone();
    let write_id = identity.clone();
    let mut write = tokio::spawn(async move {
        write_backend
            .write_text(
                &write_id,
                "changed",
                WritePrecondition::CheckRevision(revision),
                &operation(),
            )
            .await
    });
    let second_read = wait_method_id(&mut client.rig, "fs/read_text_file", 2).await;
    let old = client.cwd.join("inode-change-old.txt");
    std::fs::rename(&path, &old).unwrap();
    std::fs::write(&path, DISK_ORIGINAL).unwrap();
    client
        .rig
        .send_value(json!({"jsonrpc":"2.0", "id":second_read,
        "result":{"content":DISK_ORIGINAL}}))
        .await;
    let early = tokio::time::timeout(Duration::from_millis(400), &mut write).await;
    let rejected =
        matches!(early, Ok(Ok(Err(ref error))) if error.kind() == BackendErrorKind::Conflict);
    client.rig.collect().await;
    let frames = fs_frames(&client.rig, "fs/write_text_file");
    for frame in &frames {
        client
            .rig
            .send_value(json!({"jsonrpc":"2.0", "id":frame["id"], "result":{}}))
            .await;
    }
    if !write.is_finished() {
        let _ = tokio::time::timeout(Duration::from_secs(2), &mut write).await;
    }
    assert!(rejected && frames.is_empty() && !client_quarantined(&path),
        "same-content inode replacement must fail before the write: rejected={rejected}, frames={}, quarantined={}",
        frames.len(), client_quarantined(&path));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_hardlink_admission_settles_after_own_receipt() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let first_path = client.touch("hardlink-success-a.txt");
    let second_path = client.cwd.join("hardlink-success-b.txt");
    let third_path = client.cwd.join("hardlink-success-c.txt");
    std::fs::hard_link(&first_path, &second_path).unwrap();
    std::fs::hard_link(&first_path, &third_path).unwrap();
    let backend = client.files.clone();
    let first_id = backend
        .resolve(&first_path, FileIntent::Write, &operation())
        .await
        .unwrap();
    let second_id = backend
        .resolve(&second_path, FileIntent::Write, &operation())
        .await
        .unwrap();
    let third_id = backend
        .resolve(&third_path, FileIntent::Write, &operation())
        .await
        .unwrap();
    let first_backend = backend.clone();
    let first = tokio::spawn(async move {
        first_backend
            .write_text(&first_id, "first", WritePrecondition::None, &operation())
            .await
    });
    let id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    let second_backend = backend.clone();
    let second_identity = second_id.clone();
    let mut second = tokio::spawn(async move {
        second_backend
            .write_text(
                &second_identity,
                "second",
                WritePrecondition::None,
                &operation(),
            )
            .await
    });
    let third_backend = backend.clone();
    let third_identity = third_id.clone();
    let mut third = tokio::spawn(async move {
        third_backend
            .write_text(
                &third_identity,
                "third",
                WritePrecondition::None,
                &operation(),
            )
            .await
    });
    let second_result = tokio::time::timeout(Duration::from_millis(400), &mut second).await;
    let third_result = tokio::time::timeout(Duration::from_millis(400), &mut third).await;
    let blocked = matches!(second_result, Ok(Ok(Err(ref error))) if error.kind() == BackendErrorKind::Conflict)
        && matches!(third_result, Ok(Ok(Err(ref error))) if error.kind() == BackendErrorKind::Conflict);
    client.rig.collect().await;
    let frames = fs_frames(&client.rig, "fs/write_text_file");
    assert_eq!(frames[0]["id"], id);
    for frame in &frames {
        client
            .rig
            .send_value(json!({"jsonrpc":"2.0", "id":frame["id"], "result":{}}))
            .await;
    }
    let first_result = tokio::time::timeout(Duration::from_secs(2), first)
        .await
        .unwrap()
        .unwrap();
    for task in [&mut second, &mut third] {
        if !task.is_finished() {
            let _ = tokio::time::timeout(Duration::from_secs(2), &mut *task).await;
            if !task.is_finished() {
                task.abort();
                let _ = (&mut *task).await;
            }
        }
    }
    let mut retry_ok = false;
    if blocked && frames.len() == 1 && first_result.is_ok() {
        let editor = Editor::new().insert(&third_path, DISK_ORIGINAL);
        let retry = tokio::spawn(async move {
            backend
                .write_text(&third_id, "retry", WritePrecondition::None, &operation())
                .await
        });
        retry_ok = drive(&mut client.rig, &editor, Drive::All, retry)
            .await
            .is_ok();
    }
    assert!(blocked && frames.len() == 1 && first_result.is_ok() && retry_ok,
        "each hardlink must wait for its own shared inode's receipt: blocked={blocked}, frames={}, first={first_result:?}, retry={retry_ok}", frames.len());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_hardlink_unknown_blocks_all_aliases() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let first_path = client.touch("hardlink-unknown-a.txt");
    let second_path = client.cwd.join("hardlink-unknown-b.txt");
    let third_path = client.cwd.join("hardlink-unknown-c.txt");
    std::fs::hard_link(&first_path, &second_path).unwrap();
    std::fs::hard_link(&first_path, &third_path).unwrap();
    let backend = client.files.clone();
    let first_id = backend
        .resolve(&first_path, FileIntent::Write, &operation())
        .await
        .unwrap();
    let second_id = backend
        .resolve(&second_path, FileIntent::Write, &operation())
        .await
        .unwrap();
    let third_id = backend
        .resolve(&third_path, FileIntent::Write, &operation())
        .await
        .unwrap();
    let first_backend = backend.clone();
    let first = tokio::spawn(async move {
        first_backend
            .write_text(&first_id, "first", WritePrecondition::None, &operation())
            .await
    });
    let id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    client
        .rig
        .send_value(json!({"jsonrpc":"2.0", "id":id,
        "error":{"code":-32603,"message":"internal error"}}))
        .await;
    let first_result = tokio::time::timeout(Duration::from_secs(2), first)
        .await
        .unwrap()
        .unwrap();
    let second_backend = backend.clone();
    let mut second = tokio::spawn(async move {
        second_backend
            .write_text(&second_id, "second", WritePrecondition::None, &operation())
            .await
    });
    let mut third = tokio::spawn(async move {
        backend
            .write_text(&third_id, "third", WritePrecondition::None, &operation())
            .await
    });
    let second_result = tokio::time::timeout(Duration::from_millis(400), &mut second).await;
    let third_result = tokio::time::timeout(Duration::from_millis(400), &mut third).await;
    let blocked = matches!(second_result, Ok(Ok(Err(ref error))) if error.kind() == BackendErrorKind::Conflict)
        && matches!(third_result, Ok(Ok(Err(ref error))) if error.kind() == BackendErrorKind::Conflict);
    client.rig.collect().await;
    let frames = fs_frames(&client.rig, "fs/write_text_file");
    for frame in frames.iter().skip(1) {
        client
            .rig
            .send_value(json!({"jsonrpc":"2.0", "id":frame["id"], "result":{}}))
            .await;
    }
    for task in [&mut second, &mut third] {
        if !task.is_finished() {
            let _ = tokio::time::timeout(Duration::from_secs(2), &mut *task).await;
            if !task.is_finished() {
                task.abort();
                let _ = (&mut *task).await;
            }
        }
    }
    assert!(matches!(first_result, Err(ref error) if error.kind() == BackendErrorKind::CommitUnknown)
        && blocked && frames.len() == 1,
        "a sent unknown must protect all hardlink aliases: first={first_result:?}, blocked={blocked}, frames={}", frames.len());
}

/// Client revisions are checked before send, and the v1 API never promises atomic CAS.
#[tokio::test]
async fn client_revision_conflict_is_unsent_and_fresh_retry_is_best_effort() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let path = client.touch("revision-content-conflict.txt");
    let editor = Editor::new().insert(&path, EDITOR_BEFORE);
    let identity = client
        .files
        .resolve(&path, FileIntent::Write, &operation())
        .await
        .unwrap();
    let read_task = {
        let files = client.files.clone();
        let identity = identity.clone();
        tokio::spawn(async move { files.read_text(&identity, &operation()).await })
    };
    let TextSnapshot::Present {
        revision: stale, ..
    } = drive(&mut client.rig, &editor, Drive::All, read_task)
        .await
        .unwrap()
    else {
        panic!("the editor file must exist");
    };
    editor.insert(&path, "concurrent editor change");
    let writes_before = fs_count(&client.rig, "fs/write_text_file");
    let conflict_task = {
        let files = client.files.clone();
        let identity = identity.clone();
        let stale = stale.clone();
        tokio::spawn(async move {
            files
                .write_text(
                    &identity,
                    "must not overwrite",
                    WritePrecondition::CheckRevision(stale),
                    &operation(),
                )
                .await
        })
    };
    let conflict = drive(&mut client.rig, &editor, Drive::All, conflict_task)
        .await
        .unwrap_err();
    assert_eq!(conflict.kind(), BackendErrorKind::Conflict);
    assert_eq!(fs_count(&client.rig, "fs/write_text_file"), writes_before);
    assert_eq!(editor.text(&path), "concurrent editor change");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), DISK_ORIGINAL);
    assert!(!client_quarantined(&path));
    wait_pending(&client.rig, 0).await;

    let reads_before_atomic = fs_count(&client.rig, "fs/read_text_file");
    let unsupported = client
        .files
        .write_text(
            &identity,
            "atomic overwrite",
            WritePrecondition::AtomicRevision(stale),
            &operation(),
        )
        .await
        .unwrap_err();
    assert_eq!(unsupported.kind(), BackendErrorKind::Unsupported);
    client.rig.collect().await;
    assert_eq!(
        fs_count(&client.rig, "fs/read_text_file"),
        reads_before_atomic
    );
    assert_eq!(fs_count(&client.rig, "fs/write_text_file"), writes_before);

    let read_task = {
        let files = client.files.clone();
        let identity = identity.clone();
        tokio::spawn(async move { files.read_text(&identity, &operation()).await })
    };
    let TextSnapshot::Present { revision, .. } =
        drive(&mut client.rig, &editor, Drive::All, read_task)
            .await
            .unwrap()
    else {
        panic!("the updated editor file must exist");
    };
    let write_task = {
        let files = client.files.clone();
        tokio::spawn(async move {
            files
                .write_text(
                    &identity,
                    EDITOR_AFTER,
                    WritePrecondition::CheckRevision(revision),
                    &operation(),
                )
                .await
        })
    };
    let receipt = drive(&mut client.rig, &editor, Drive::All, write_task)
        .await
        .unwrap();
    assert_eq!(receipt.guarantee, tools::WriteGuarantee::BestEffort);
    assert_eq!(
        fs_count(&client.rig, "fs/write_text_file"),
        writes_before + 1
    );
    assert_eq!(editor.text(&path), EDITOR_AFTER);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), DISK_ORIGINAL);
    assert!(!client_quarantined(&path));
    wait_pending(&client.rig, 0).await;
    client.rig.close_client().await;
    client.rig.join_agent().await;
}

struct MemoryMcpTransport {
    files: Mutex<BTreeMap<String, (String, u64)>>,
    calls: Mutex<Vec<String>>,
    next_op: AtomicUsize,
}

impl MemoryMcpTransport {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            files: Mutex::new(BTreeMap::new()),
            calls: Mutex::new(Vec::new()),
            next_op: AtomicUsize::new(1),
        })
    }

    fn insert(&self, path: &Path, text: &str) {
        self.files
            .lock()
            .expect("mcp files")
            .insert(path.to_string_lossy().into_owned(), (text.to_string(), 1));
    }

    fn text(&self, path: &Path) -> Option<String> {
        self.files
            .lock()
            .expect("mcp files")
            .get(&path.to_string_lossy().into_owned())
            .map(|(text, _)| text.clone())
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("mcp calls").clone()
    }
}

#[async_trait]
impl McpMessageTransport for MemoryMcpTransport {
    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        _cancel: CancellationToken,
    ) -> Result<Value, McpRpcError> {
        self.calls
            .lock()
            .expect("mcp calls")
            .push(method.to_string());
        let params = params.unwrap_or_else(|| json!({}));
        let path = params["path"].as_str().unwrap_or("").to_string();
        match method {
            "workspace/metadata" => Ok(json!({
                "verified": format!("mcp-verified:{path}"),
                "logicalPath": path
            })),
            "workspace/read" => {
                let files = self.files.lock().expect("mcp files");
                if let Some((text, rev)) = files.get(&path) {
                    Ok(json!({ "text": text, "revision": format!("r{rev}") }))
                } else {
                    Ok(json!({ "missing": true }))
                }
            }
            "workspace/revision" => {
                let files = self.files.lock().expect("mcp files");
                if let Some((_, rev)) = files.get(&path) {
                    Ok(json!({ "revision": format!("r{rev}") }))
                } else {
                    Ok(json!({ "missing": true }))
                }
            }
            "workspace/write" => {
                let text = params["text"].as_str().unwrap_or("").to_string();
                let mut files = self.files.lock().expect("mcp files");
                let rev = files.get(&path).map(|(_, r)| r + 1).unwrap_or(1);
                files.insert(path, (text.clone(), rev));
                let op_id = self.next_op.fetch_add(1, Ordering::SeqCst);
                Ok(json!({
                    "operationId": format!("mcp-op-{op_id}"),
                    "text": text,
                    "revision": format!("r{rev}")
                }))
            }
            other => Err(McpRpcError {
                code: -32601,
                message: format!("unexpected method {other}"),
                data: None,
            }),
        }
    }

    async fn notify(&self, method: &str, _params: Option<Value>) -> Result<(), McpRpcError> {
        self.calls
            .lock()
            .expect("mcp calls")
            .push(method.to_string());
        Ok(())
    }

    fn notification_stream(&self) -> McpNotificationStream {
        Box::pin(futures::stream::pending())
    }
}

#[tokio::test]
async fn write_only_ignores_read_only_mcp_for_local_and_remote() {
    let mut rig = AcpTestRig::start(ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"fs": {"readTextFile": false, "writeTextFile": true}}));
    let init = rig.initialize().await;
    assert!(init.get("result").is_some(), "{init}");

    let cwd = std::fs::canonicalize(rig.cwd()).unwrap();
    let local_note = cwd.join("write-only-local.txt");
    let remote_note = cwd.join("write-only-remote.txt");
    std::fs::write(&local_note, DISK_ORIGINAL).unwrap();
    std::fs::write(&remote_note, DISK_ORIGINAL).unwrap();

    let peer = rig.gateway().peer();
    let caps = FsCaps::new(false, true).with_peer(peer, "sess-editor");
    let native_workspace =
        tools::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
    let remote_workspace =
        tools::WorkspaceIdentity::new("remote-ws".into(), cwd.clone(), vec![]).unwrap();

    let mcp = MemoryMcpTransport::new();
    mcp.insert(&local_note, "mcp-read-only-local");
    mcp.insert(&remote_note, "mcp-read-only-remote");

    let local_ro_mcp = McpWorkspaceBinding::new(
        "native",
        "workspace/read",
        "",
        "",
        "",
        "workspace/metadata",
        "",
    )
    .with_transport(mcp.clone(), "sess-editor");
    let local_backend = select_file_backend(caps.clone(), &native_workspace, Some(local_ro_mcp))
        .expect("local write-only falls back to explicit disk edit");
    assert_eq!(local_backend.authority(), "native");
    assert!(local_backend.disk_edit());

    let (local_ctx, local_ledger) = context(&cwd, local_backend);
    let local_preview = tools::permission_preview(
        &local_ctx,
        "wo-local-1",
        "edit_file",
        &json!({
            "file_path": "write-only-local.txt",
            "old_string": DISK_ORIGINAL,
            "new_string": "disk updated"
        }),
    )
    .await;
    assert!(
        local_preview.summary.contains("disk edit"),
        "local fallback must declare disk edit: {}",
        local_preview.summary
    );
    let local_out = tools::implementations::edit_file::EditFileTool
        .run(
            &local_ctx,
            tools::implementations::edit_file::EditFileArgs {
                file_path: "write-only-local.txt".into(),
                old_string: DISK_ORIGINAL.into(),
                new_string: "disk updated".into(),
                replace_all: false,
            },
        )
        .await;
    assert!(local_out.ok, "{}", local_out.prompt_text);
    assert_eq!(
        std::fs::read_to_string(&local_note).unwrap(),
        "disk updated"
    );
    assert_eq!(
        local_ledger.file_text("write-only-local.txt"),
        Some((DISK_ORIGINAL.into(), "disk updated".into()))
    );

    let remote_ro_mcp = McpWorkspaceBinding::new(
        "remote-ws",
        "workspace/read",
        "",
        "",
        "",
        "workspace/metadata",
        "",
    )
    .with_transport(mcp.clone(), "sess-editor");
    let remote_backend = select_file_backend(caps, &remote_workspace, Some(remote_ro_mcp))
        .expect("remote write-only returns fail-closed unavailable backend");
    assert_eq!(remote_backend.authority(), "workspace-unavailable");
    let err = remote_backend
        .resolve(&remote_note, FileIntent::Write, &operation())
        .await
        .unwrap_err();
    assert_eq!(err.kind(), BackendErrorKind::Unsupported);

    let (remote_ctx, _) = context(&cwd, remote_backend);
    let remote_out = tools::implementations::write_file::WriteFileTool
        .run(
            &remote_ctx,
            tools::implementations::write_file::WriteFileArgs {
                file_path: "write-only-remote.txt".into(),
                content: "should-not-write".into(),
            },
        )
        .await;
    assert!(!remote_out.ok);
    assert_eq!(
        std::fs::read_to_string(&remote_note).unwrap(),
        DISK_ORIGINAL
    );

    rig.collect().await;
    assert!(mcp.calls().is_empty(), "read-only mcp must never be called");
    assert_eq!(
        fs_count(&rig, "fs/read_text_file") + fs_count(&rig, "fs/write_text_file"),
        0
    );
}

#[tokio::test]
async fn write_only_with_same_namespace_rw_mcp_marks_disk_edit_on_single_source() {
    let mut rig = AcpTestRig::start(ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"fs": {"readTextFile": false, "writeTextFile": true}}));
    let init = rig.initialize().await;
    assert!(init.get("result").is_some(), "{init}");

    let cwd = std::fs::canonicalize(rig.cwd()).unwrap();
    let note = cwd.join("mcp-single-source.txt");
    std::fs::write(&note, DISK_ORIGINAL).unwrap();

    let mcp = MemoryMcpTransport::new();
    mcp.insert(&note, "mcp-original");
    let binding = McpWorkspaceBinding::new(
        "mcp-ws",
        "workspace/read",
        "workspace/write",
        "workspace/list",
        "workspace/binary",
        "workspace/metadata",
        "workspace/revision",
    )
    .with_transport(mcp.clone(), "sess-editor");
    let workspace = tools::WorkspaceIdentity::new("mcp-ws".into(), cwd.clone(), vec![]).unwrap();
    let caps = FsCaps::new(false, true).with_peer(rig.gateway().peer(), "sess-editor");
    let backend = select_file_backend(caps, &workspace, Some(binding))
        .expect("same-namespace rw mcp selected");

    assert_eq!(backend.authority(), "mcp:mcp-ws");
    assert!(
        backend.disk_edit(),
        "same-namespace rw mcp under partial client caps must declare disk_edit"
    );

    let (ctx, ledger) = context(&cwd, backend);
    let preview = tools::permission_preview(
        &ctx,
        "mcp-preview-1",
        "edit_file",
        &json!({
            "file_path": "mcp-single-source.txt",
            "old_string": "mcp-original",
            "new_string": "mcp-edited"
        }),
    )
    .await;
    assert!(
        preview.summary.contains("disk edit"),
        "preview must honestly display disk edit: {}",
        preview.summary
    );
    assert_eq!(deleted_line(&preview), "mcp-original");

    let edited = tools::implementations::edit_file::EditFileTool
        .run(
            &ctx,
            tools::implementations::edit_file::EditFileArgs {
                file_path: "mcp-single-source.txt".into(),
                old_string: "mcp-original".into(),
                new_string: "mcp-edited".into(),
                replace_all: false,
            },
        )
        .await;
    assert!(edited.ok, "{}", edited.prompt_text);
    assert_eq!(mcp.text(&note).as_deref(), Some("mcp-edited"));
    assert_eq!(std::fs::read_to_string(&note).unwrap(), DISK_ORIGINAL);
    assert_eq!(
        ledger.file_text("mcp-single-source.txt"),
        Some(("mcp-original".into(), "mcp-edited".into()))
    );

    rig.collect().await;
    let calls = mcp.calls();
    assert!(calls.iter().any(|m| m == "workspace/read"));
    assert!(calls.iter().any(|m| m == "workspace/revision"));
    assert!(calls.iter().any(|m| m == "workspace/write"));
    assert_eq!(
        fs_count(&rig, "fs/read_text_file") + fs_count(&rig, "fs/write_text_file"),
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn write_only_client_backend_rejects_check_revision_early_and_quarantines_none_disconnect() {
    let mut rig = AcpTestRig::start(ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"fs": {"readTextFile": false, "writeTextFile": true}}));
    let init = rig.initialize().await;
    assert!(init.get("result").is_some(), "{init}");

    let cwd = std::fs::canonicalize(rig.cwd()).unwrap();
    let path = cwd.join("write-only-direct.txt");
    std::fs::write(&path, DISK_ORIGINAL).unwrap();

    let workspace = tools::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
    let peer = rig.gateway().peer();
    let backend = Arc::new(ClientFileBackend::new(
        peer.clone(),
        "sess-editor".into(),
        workspace,
        FsCaps::new(false, true)
            .with_peer(peer, "sess-editor")
            .with_timeout(Duration::from_secs(5)),
    ));
    let op = operation();
    let identity = backend
        .resolve(&path, FileIntent::Write, &op)
        .await
        .unwrap();

    // Hold the path lock to prove CheckRevision fails before acquiring lock or admission.
    let lock = workspace_mutations().lock_for(&"client".to_string());
    let lock_key = path.display().to_string();
    let (held_tx, held_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let holder = tokio::spawn(async move {
        let _guard = lock.wait_for_path(&lock_key).await;
        let _ = held_tx.send(());
        let _ = release_rx.await;
    });
    tokio::time::timeout(Duration::from_secs(2), held_rx)
        .await
        .unwrap()
        .unwrap();

    let check_err = tokio::time::timeout(
        Duration::from_millis(500),
        backend.write_text(
            &identity,
            "should-not-send",
            WritePrecondition::CheckRevision(tools::TextRevision { token: "r1".into() }),
            &op,
        ),
    )
    .await
    .expect("CheckRevision with write_only must fail before waiting on path lock")
    .unwrap_err();
    assert_eq!(check_err.kind(), BackendErrorKind::Unsupported);
    release_tx.send(()).unwrap();
    holder.await.unwrap();

    rig.collect().await;
    assert_eq!(fs_count(&rig, "fs/read_text_file"), 0);
    assert_eq!(fs_count(&rig, "fs/write_text_file"), 0);
    assert_eq!(rig.pending_reverse_requests(), 0);
    assert!(
        !client_quarantined(&path),
        "early CheckRevision rejection must not leave quarantine"
    );

    // WritePrecondition::None still sends fs/write_text_file and keeps CommitUnknown + quarantine on disconnect.
    let backend_write = Arc::clone(&backend);
    let identity_write = identity.clone();
    let write_task = tokio::spawn(async move {
        backend_write
            .write_text(
                &identity_write,
                "after",
                WritePrecondition::None,
                &operation(),
            )
            .await
    });
    let _write_id = wait_method_id(&mut rig, "fs/write_text_file", 1).await;
    rig.collect().await; // Detect an unexpected read before disconnecting.
    assert_eq!(fs_count(&rig, "fs/read_text_file"), 0);

    rig.close_client().await;
    let err = tokio::time::timeout(Duration::from_secs(3), write_task)
        .await
        .expect("disconnected write must finish")
        .expect("write task")
        .unwrap_err();
    assert_eq!(err.kind(), BackendErrorKind::CommitUnknown);
    assert!(!err.proved_unstarted());
    assert!(!err.operation_id.as_deref().unwrap_or("").is_empty());
    assert!(
        client_quarantined(&path),
        "disconnect after sent write must retain quarantine"
    );

    let retry_err = tokio::time::timeout(
        Duration::from_secs(2),
        backend.write_text(&identity, "retry", WritePrecondition::None, &operation()),
    )
    .await
    .expect("quarantined retry must return immediately")
    .unwrap_err();
    assert_eq!(retry_err.kind(), BackendErrorKind::Conflict);
    assert_eq!(fs_count(&rig, "fs/write_text_file"), 1);
    assert_eq!(fs_count(&rig, "fs/read_text_file"), 0);
}

fn live_file_call(id: &str, name: &str, arguments: Value) -> protocol::ToolCall {
    protocol::ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: arguments.to_string(),
    }
}

fn live_read(id: &str, path: &str) -> protocol::ToolCall {
    live_file_call(id, "read_file", json!({"file_path":path}))
}

fn live_write(id: &str, path: &str, text: &str) -> protocol::ToolCall {
    live_file_call(id, "write_file", json!({"file_path":path,"content":text}))
}

async fn live_file_rig(
    flavor: ProtocolFlavor,
    namespace: &str,
    read_cap: bool,
    write_cap: bool,
    prompts: Vec<Vec<protocol::ToolCall>>,
) -> (AcpTestRig, sampler::ScriptedProbe) {
    let home = tempfile::tempdir().unwrap();
    let script = prompts
        .into_iter()
        .flat_map(|calls| {
            [
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("", calls),
                }]),
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("done", vec![]),
                }]),
            ]
        })
        .collect::<Vec<_>>();
    let (sampler, probe) = sampler::scripted_handle(script);
    let factory = acp::ShellSessionFactory::new(acp::SessionStorageLayout {
        root: home.path().into(),
    })
    .with_route(live_file_route())
    .with_sampler_factory(move || sampler.clone());
    let mut rig = AcpTestRig::start_with_namespace(
        flavor,
        acp::ServerLimits::default(),
        Arc::new(factory),
        home,
        namespace,
    )
    .await;
    rig.set_client_capabilities(json!({"fs":{"readTextFile":read_cap,"writeTextFile":write_cap}}));
    (rig, probe)
}

async fn live_file_prompt(
    rig: &mut AcpTestRig,
    editor: &Editor,
    flavor: ProtocolFlavor,
    session: &str,
    text: &str,
    mut before_permission: impl FnMut(),
) -> usize {
    let from = rig.trace().frames.len();
    let prior_asks = fs_count(rig, "session/request_permission");
    let id = rig
        .begin_call(
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"text","text":text}]}),
        )
        .await;
    let mut approvals = HashSet::new();
    let mut accepted = false;
    let missing =
        json!({"code":acp::ProtocolError::RESOURCE_NOT_FOUND,"message":"fixture file absent"});
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if !accepted {
                if let Some(reply) = rig.try_wait_id(&id, Duration::from_millis(20)).await {
                    if flavor == ProtocolFlavor::V1 {
                        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
                        break;
                    }
                    assert!(reply["result"]["messageId"].is_string(), "{reply}");
                    accepted = true;
                }
            }
            rig.collect().await;
            for read in fs_frames(rig, "fs/read_text_file") {
                let path = read["params"]["path"].as_str().unwrap();
                let absent = lookup(&editor.files.lock().unwrap(), path).is_none();
                reply_frame(rig, editor, Drive::All, absent.then_some(&missing), &read).await;
            }
            for write in fs_frames(rig, "fs/write_text_file") {
                reply_frame(rig, editor, Drive::All, None, &write).await;
            }
            for ask in fs_frames(rig, "session/request_permission")
                .into_iter()
                .skip(prior_asks)
            {
                let ask_id = ask["id"].as_str().unwrap();
                if approvals.insert(ask_id.to_owned()) {
                    before_permission();
                    rig.reply(
                        ask_id,
                        json!({"outcome":{"outcome":"selected","optionId":"allow-once"}}),
                    )
                    .await;
                }
            }
            if accepted
                && rig.trace().frames[from..].iter().any(|frame| {
                    frame["method"] == "session/update"
                        && frame["params"]["sessionId"] == session
                        && frame["params"]["update"]["sessionUpdate"] == "state_update"
                        && frame["params"]["update"]["state"] == "idle"
                        && frame["params"]["update"]["stopReason"] == "end_turn"
                })
            {
                break;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("actual {flavor:?} file prompt stalled: {}", trace_text(rig)));
    approvals.len()
}

async fn assert_live_file_result(
    rig: &AcpTestRig,
    session: &str,
    call_id: &str,
    outcome: protocol::InvocationOutcome,
    message: &str,
) {
    let cell = rig.gateway().lifecycle().session(session).unwrap();
    let history = cell.handle().items().await.unwrap();
    let result = history
        .iter()
        .find_map(|item| match item {
            protocol::ConversationItem::ToolResult(result) if result.tool_call_id == call_id => {
                Some(result)
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing {call_id} result"));
    assert_eq!(result.outcome, Some(outcome), "{result:?}");
    assert!(result.content.contains(message), "{result:?}");
}

use protocol::InvocationOutcome::{Failed, Succeeded};

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_editor_authority_ignores_host_symlinks() {
    let flavor = ProtocolFlavor::V1;
    let (mut rig, sampler) = live_file_rig(
        flavor,
        "native",
        true,
        true,
        vec![
            vec![live_read("read-main", "main.txt")],
            vec![live_write("unread-alias", "alias.txt", "wrong")],
            vec![live_read("read-alias", "alias.txt")],
            vec![
                live_write("stale-main", "main.txt", "wrong"),
                live_file_call("edit-alias", "edit_file", json!({
                    "file_path":"alias.txt","old_string":"editor alias","new_string":"edited alias",
                })),
            ],
            vec![live_write("mention-main", "main.txt", "edited mention")],
            vec![live_write("stale-alias", "alias.txt", "wrong")],
        ],
    ).await;
    let cwd = rig.cwd().canonicalize().unwrap();
    let main = cwd.join("main.txt");
    let alias = cwd.join("alias.txt");
    std::fs::write(&main, "HOST_FILE_INVISIBLE").unwrap();
    std::os::unix::fs::symlink(&main, &alias).unwrap();
    assert_eq!(alias.canonicalize().unwrap(), main);
    let editor = Editor::new()
        .insert(&main, "editor original")
        .insert(&alias, "editor original");
    assert!(rig.initialize().await.get("result").is_some());
    let opened = rig
        .call("session/new", json!({"cwd":cwd,"mcpServers":[]}))
        .await;
    let session = opened["result"]["sessionId"]
        .as_str()
        .expect("canonical local session");

    assert_eq!(
        live_file_prompt(&mut rig, &editor, flavor, session, "read main", || {}).await,
        0
    );
    assert_live_file_result(&rig, session, "read-main", Succeeded, "editor original").await;
    assert_eq!(
        live_file_prompt(&mut rig, &editor, flavor, session, "write alias", || {}).await,
        0
    );
    assert_live_file_result(&rig, session, "unread-alias", Failed, "read_file").await;
    assert_eq!(editor.text(&alias), "editor original");

    editor.insert(&alias, "editor alias");
    assert_eq!(
        live_file_prompt(&mut rig, &editor, flavor, session, "read alias", || {}).await,
        0
    );
    assert_live_file_result(&rig, session, "read-alias", Succeeded, "editor alias").await;
    // If the alias read replaced the main path's baseline, these bytes would match it.
    editor.insert(&main, "editor alias");
    assert_eq!(
        live_file_prompt(
            &mut rig,
            &editor,
            flavor,
            session,
            "write main and edit alias",
            || {}
        )
        .await,
        1
    );
    assert_live_file_result(&rig, session, "stale-main", Failed, "changed since").await;
    assert_live_file_result(&rig, session, "edit-alias", Succeeded, "alias.txt").await;
    assert_eq!(editor.text(&main), "editor alias");
    assert_eq!(editor.text(&alias), "edited alias");

    editor.insert(&main, "ATTACHED_EDITOR_BUFFER_ONLY");
    assert_eq!(
        live_file_prompt(
            &mut rig,
            &editor,
            flavor,
            session,
            "update @main.txt",
            || {}
        )
        .await,
        1
    );
    assert_live_file_result(&rig, session, "mention-main", Succeeded, "wrote").await;
    assert!(sampler.captured_requests().iter().any(|request| {
        let items = format!("{:?}", request.items);
        items.contains("ATTACHED_EDITOR_BUFFER_ONLY") && !items.contains("HOST_FILE_INVISIBLE")
    }));
    assert_eq!(editor.text(&main), "edited mention");

    editor.insert(&alias, "external buffer update");
    assert_eq!(
        live_file_prompt(&mut rig, &editor, flavor, session, "try alias again", || {}).await,
        0
    );
    assert_live_file_result(&rig, session, "stale-alias", Failed, "changed since").await;
    assert_eq!(editor.text(&alias), "external buffer update");
    assert_eq!(std::fs::read(&main).unwrap(), b"HOST_FILE_INVISIBLE");
    assert_eq!(std::fs::read(&alias).unwrap(), b"HOST_FILE_INVISIBLE");
    let writes = fs_frames(&rig, "fs/write_text_file");
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[0]["params"]["path"], alias.to_str().unwrap());
    assert_eq!(writes[0]["params"]["content"], "edited alias");
    assert_eq!(writes[1]["params"]["path"], main.to_str().unwrap());
    assert_eq!(writes[1]["params"]["content"], "edited mention");
    assert_eq!(fs_count(&rig, "session/request_permission"), 2);
    rig.close_client().await;
    rig.join_agent().await;
}

#[cfg(unix)]
#[tokio::test]
async fn acp_split_native_create_compares_the_saved_approval_entry() {
    let mut rig = AcpTestRig::start(ProtocolFlavor::V1).await;
    let cwd = rig.cwd().canonicalize().unwrap();
    let workspace = tools::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
    let caps = FsCaps::new(true, false).with_peer(rig.gateway().peer(), "sess-editor");
    let split = select_file_backend(caps, &workspace, None).unwrap();
    assert!(split.standalone_reader().is_some());
    let approved = cwd.join("approved");
    let selected = cwd.join("selected");
    std::fs::create_dir(&approved).unwrap();
    std::fs::create_dir(&selected).unwrap();
    let guard = WritePathGuard::from_policy(&SessionPolicy::default(), cwd);
    let saved = guard.target_identity(&approved.join("note")).unwrap();
    let identity = split
        .resolve_for_create(&selected.join("note"), &operation())
        .await
        .unwrap();

    std::fs::remove_dir(&approved).unwrap();
    std::os::unix::fs::symlink(&selected, &approved).unwrap();
    assert!(split.matches_approved_create(&identity, &selected.join("note")));
    assert!(!split.matches_approved_create(&identity, &saved));
    assert!(!selected.join("note").exists());
    rig.close_client().await;
    rig.join_agent().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acp_split_reader_requires_disk_digest_match() {
    let flavor = ProtocolFlavor::V1;
    let (mut rig, _) = live_file_rig(
        flavor,
        "native",
        true,
        false,
        vec![
            vec![
                live_read("read-same", "same.txt"),
                live_read("read-unsaved", "unsaved.txt"),
            ],
            vec![
                live_write("write-same", "same.txt", "disk edit"),
                live_write("write-unsaved", "unsaved.txt", "wrong"),
            ],
            vec![live_write("create-native", "new.txt", "native creation")],
            vec![live_write("race-native", "race.txt", "wrong")],
        ],
    )
    .await;
    let cwd = rig.cwd().canonicalize().unwrap();
    let same = cwd.join("same.txt");
    let unsaved = cwd.join("unsaved.txt");
    let new = cwd.join("new.txt");
    let race = cwd.join("race.txt");
    std::fs::write(&same, "same bytes").unwrap();
    std::fs::write(&unsaved, "disk original").unwrap();
    let editor = Editor::new()
        .insert(&same, "same bytes")
        .insert(&unsaved, "editor unsaved");
    assert!(rig.initialize().await.get("result").is_some());
    let session = rig.open_session().await;

    assert_eq!(
        live_file_prompt(
            &mut rig,
            &editor,
            flavor,
            &session,
            "read both files",
            || {}
        )
        .await,
        0
    );
    assert_live_file_result(&rig, &session, "read-same", Succeeded, "same bytes").await;
    assert_live_file_result(&rig, &session, "read-unsaved", Succeeded, "editor unsaved").await;
    assert_eq!(
        live_file_prompt(
            &mut rig,
            &editor,
            flavor,
            &session,
            "write both files",
            || {}
        )
        .await,
        1
    );
    assert_live_file_result(&rig, &session, "write-same", Succeeded, "wrote").await;
    assert_live_file_result(&rig, &session, "write-unsaved", Failed, "changed since").await;
    assert_eq!(std::fs::read(&same).unwrap(), b"disk edit");
    assert_eq!(std::fs::read(&unsaved).unwrap(), b"disk original");

    assert!(!new.exists());
    assert_eq!(
        live_file_prompt(
            &mut rig,
            &editor,
            flavor,
            &session,
            "create a new file",
            || {}
        )
        .await,
        1
    );
    assert_live_file_result(&rig, &session, "create-native", Succeeded, "wrote").await;
    assert_eq!(std::fs::read(&new).unwrap(), b"native creation");
    assert_eq!(
        live_file_prompt(
            &mut rig,
            &editor,
            flavor,
            &session,
            "create another file",
            || {
                assert!(!race.exists());
                std::fs::write(&race, "external creation").unwrap();
            }
        )
        .await,
        1
    );
    assert_live_file_result(&rig, &session, "race-native", Failed, "file already exists").await;
    assert_eq!(std::fs::read(&race).unwrap(), b"external creation");
    assert_eq!(editor.text(&same), "same bytes");
    assert_eq!(editor.text(&unsaved), "editor unsaved");
    assert_eq!(fs_count(&rig, "fs/read_text_file"), 2);
    assert_eq!(fs_count(&rig, "fs/write_text_file"), 0);
    assert_eq!(fs_count(&rig, "session/request_permission"), 3);
    rig.close_client().await;
    rig.join_agent().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_and_mcp_missing_target_creates_when_absent_and_guards_existing() {
    for (flavor, namespace, configured_mcp) in [
        (ProtocolFlavor::V1, "native", false),
        (ProtocolFlavor::V2, "guarded-mcp-workspace", true),
        (ProtocolFlavor::V2, "native", false),
    ] {
        let (mut rig, _) = live_file_rig(
            flavor,
            namespace,
            true,
            true,
            vec![vec![live_write("create", "missing.txt", "new bytes")]],
        )
        .await;
        let mcp = MemoryMcpTransport::new();
        if configured_mcp {
            let binding = McpWorkspaceBinding::new(
                namespace,
                "workspace/read",
                "workspace/write",
                "",
                "",
                "workspace/metadata",
                "workspace/revision",
            )
            .with_transport(mcp.clone(), "guarded-mcp");
            rig.gateway().set_workspace_mcp(binding).unwrap();
        }
        assert!(rig.initialize().await.get("result").is_some());
        let session = rig.open_session().await;
        let raw_path = rig.cwd().join("missing.txt");
        let path = rig.cwd().canonicalize().unwrap().join("missing.txt");
        let editor = Editor::new();
        assert!(!path.exists());
        let native = flavor == ProtocolFlavor::V2 && !configured_mcp;
        let asks = live_file_prompt(
            &mut rig,
            &editor,
            flavor,
            &session,
            "create missing file",
            || {},
        )
        .await;
        assert_live_file_result(&rig, &session, "create", Succeeded, "wrote").await;
        assert_eq!(asks, 1);
        assert_eq!(fs_count(&rig, "session/request_permission"), 1);
        if native {
            assert_eq!(std::fs::read(&path).unwrap(), b"new bytes");
            assert_eq!(fs_count(&rig, "fs/read_text_file"), 0);
            assert_eq!(fs_count(&rig, "fs/write_text_file"), 0);
            assert!(editor.files.lock().unwrap().is_empty());
        } else if configured_mcp {
            assert_eq!(
                mcp.text(&path).or_else(|| mcp.text(&raw_path)).as_deref(),
                Some("new bytes")
            );
            assert!(!path.exists());
            let methods = mcp.calls();
            assert!(
                methods.iter().any(|method| method == "workspace/read"),
                "{methods:?}"
            );
            assert!(
                methods.iter().any(|method| method == "workspace/revision"),
                "{methods:?}"
            );
            assert!(
                methods.iter().any(|method| method == "workspace/write"),
                "{methods:?}"
            );
        } else {
            assert_eq!(editor.text(&path), "new bytes");
            assert!(!path.exists());
            assert!(fs_count(&rig, "fs/read_text_file") >= 2);
            assert_eq!(fs_count(&rig, "fs/write_text_file"), 1);
        }
        rig.close_client().await;
        rig.join_agent().await;
    }

    // If a client file appears between preflight (missing) and write_text (CreateIfAbsent),
    // the write must conflict instead of silently overwriting unread content.
    let (mut rig, _) = live_file_rig(
        ProtocolFlavor::V1,
        "native",
        true,
        true,
        vec![vec![live_write("create-raced", "raced.txt", "new bytes")]],
    )
    .await;
    assert!(rig.initialize().await.get("result").is_some());
    let session = rig.open_session().await;
    let raced_path = rig.cwd().canonicalize().unwrap().join("raced.txt");
    let editor = Editor::new();
    let asks = live_file_prompt(
        &mut rig,
        &editor,
        ProtocolFlavor::V1,
        &session,
        "create raced file",
        || {
            editor.insert(&raced_path, "appeared concurrently");
        },
    )
    .await;
    assert_eq!(asks, 1);
    assert_live_file_result(&rig, &session, "create-raced", Failed, "already exists").await;
    assert_eq!(editor.text(&raced_path), "appeared concurrently");
    assert_eq!(fs_count(&rig, "fs/write_text_file"), 0);
    rig.close_client().await;
    rig.join_agent().await;
}
