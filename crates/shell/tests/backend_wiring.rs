use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use protocol::{ExecutionOwner, WorkspaceIdentity};
use sampler::{scripted_handle, EndpointUpdate};
use shell::{
    definition_fingerprint, AgentHost, ChildSessionConfig, ChildSessionFactory, ConfigRef,
    ConfigSourceRef, EventDeliveryPolicy, PersistedAgentDefinition, PersistedChildConfig,
    PersistedRouteSettings, PersistedSessionPolicy, RouteSnapshot, SessionCommand,
    SessionInheritance, SessionWiring, ToolBackends,
};
use skills::{DiscoveryRoots, SkillsConfig};
use tokio::sync::{oneshot, watch, Notify};
use tokio_util::sync::CancellationToken;
use tools::{
    workspace_mutations, BackendError, BackendErrorKind, BackendOperationContext, DiffLineKind,
    DirectoryEntry, DirectoryEntryKind, EditKind, FileBackend, FileChangeCall, FileIntent,
    NativeCommandBackend, PathIdentity, PermissionPolicy, PermissionPreview, PermissionRule,
    ReadGuardPhase, ReadPathGuard, RuleAction, RuleTool, SessionPolicy, TextRevision, TextSnapshot,
    Tool, ToolContext, ToolDisplayData, WriteGuarantee, WritePathGuard, WritePrecondition,
    WriteReceipt,
};

const EDITOR_TEXT: &str = "editor-body";
const COMMITTED_TEXT: &str = "committed-body";
const NATIVE_TEXT: &str = "native-disk";

struct MemFile {
    authority: String,
    files: Mutex<BTreeMap<PathBuf, String>>,
    revisions: Mutex<BTreeMap<PathBuf, u64>>,
    reads: Mutex<Vec<PathBuf>>,
    preconditions: Mutex<Vec<WritePrecondition>>,
    hold: Mutex<Option<Arc<Notify>>>,
    unknown_id: Mutex<Option<String>>,
    outside: Mutex<Vec<PathBuf>>,
    list_gate: Mutex<Option<Arc<ListGate>>>,
    read_error: Mutex<Option<String>>,
    resolve_alias: Mutex<BTreeMap<PathBuf, PathBuf>>,
    write_gate: Mutex<Option<Arc<WriteGate>>>,
    writes: AtomicUsize,
}

#[derive(Clone, Copy, Debug)]
enum StartedWrite {
    Receipt,
    Cancelled,
    ProvedUnstarted,
}

struct WriteGate {
    tx: watch::Sender<bool>,
    entered: AtomicBool,
    outcome: StartedWrite,
}

impl WriteGate {
    fn new(outcome: StartedWrite) -> Arc<Self> {
        let (tx, _rx) = watch::channel(false);
        Arc::new(Self {
            tx,
            entered: AtomicBool::new(false),
            outcome,
        })
    }

    fn release(&self) {
        let _ = self.tx.send(true);
    }

    fn entered(&self) -> bool {
        self.entered.load(Ordering::SeqCst)
    }
}

struct ListGate {
    tx: watch::Sender<bool>,
    entered: AtomicBool,
}

impl ListGate {
    fn new() -> Arc<Self> {
        let (tx, _rx) = watch::channel(false);
        Arc::new(Self {
            tx,
            entered: AtomicBool::new(false),
        })
    }

    fn release(&self) {
        let _ = self.tx.send(true);
    }

    fn entered(&self) -> bool {
        self.entered.load(Ordering::SeqCst)
    }
}

impl MemFile {
    fn new(authority: &str) -> Arc<Self> {
        Arc::new(Self {
            authority: authority.into(),
            files: Mutex::new(BTreeMap::new()),
            revisions: Mutex::new(BTreeMap::new()),
            reads: Mutex::new(Vec::new()),
            preconditions: Mutex::new(Vec::new()),
            hold: Mutex::new(None),
            unknown_id: Mutex::new(None),
            outside: Mutex::new(Vec::new()),
            list_gate: Mutex::new(None),
            read_error: Mutex::new(None),
            resolve_alias: Mutex::new(BTreeMap::new()),
            write_gate: Mutex::new(None),
            writes: AtomicUsize::new(0),
        })
    }

    fn alias_resolve(self: &Arc<Self>, from: PathBuf, to: PathBuf) -> Arc<Self> {
        self.resolve_alias
            .lock()
            .expect("alias")
            .insert(normalize(&from), normalize(&to));
        Arc::clone(self)
    }

    fn arm_write_gate(&self, outcome: StartedWrite) -> Arc<WriteGate> {
        let gate = WriteGate::new(outcome);
        *self.write_gate.lock().expect("write gate") = Some(Arc::clone(&gate));
        gate
    }

    fn writes(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }

    fn arm_list_gate(&self) -> Arc<ListGate> {
        let gate = ListGate::new();
        *self.list_gate.lock().expect("list gate") = Some(Arc::clone(&gate));
        gate
    }

    fn fail_reads(&self, message: &str) {
        *self.read_error.lock().expect("read error") = Some(message.into());
    }

    fn push_outside(&self, path: PathBuf) {
        self.outside.lock().expect("outside").push(path);
    }

    fn insert(self: &Arc<Self>, path: PathBuf, text: &str) -> Arc<Self> {
        let key = normalize(&path);
        self.files
            .lock()
            .expect("files")
            .insert(key.clone(), text.into());
        self.revisions.lock().expect("revisions").insert(key, 1);
        Arc::clone(self)
    }

    fn text(&self, path: &Path) -> Option<String> {
        self.files
            .lock()
            .expect("files")
            .get(&normalize(path))
            .cloned()
    }

    fn revision(&self, path: &Path) -> u64 {
        self.revisions
            .lock()
            .expect("revisions")
            .get(&normalize(path))
            .copied()
            .unwrap_or(0)
    }

    fn token(&self, path: &Path) -> String {
        format!("rev-{}", self.revision(path))
    }

    fn bump(&self, path: &Path) {
        let key = normalize(path);
        let mut revisions = self.revisions.lock().expect("revisions");
        let entry = revisions.entry(key).or_insert(1);
        *entry += 1;
    }

    fn arm_unknown(&self, operation_id: &str) {
        *self.unknown_id.lock().expect("unknown") = Some(operation_id.into());
    }

    fn hold_reads(&self) -> Arc<Notify> {
        let notify = Arc::new(Notify::new());
        *self.hold.lock().expect("hold") = Some(Arc::clone(&notify));
        notify
    }

    fn saw_read(&self, path: &Path) -> bool {
        let needle = normalize(path);
        self.reads
            .lock()
            .expect("reads")
            .iter()
            .any(|read| normalize(read) == needle)
    }
}

fn normalize(path: &Path) -> PathBuf {
    protocol::workspace::normalize_lexically(path)
}

#[async_trait]
impl FileBackend for MemFile {
    fn authority(&self) -> String {
        self.authority.clone()
    }

    async fn resolve(
        &self,
        path: &Path,
        _intent: FileIntent,
        op: &BackendOperationContext,
    ) -> Result<PathIdentity, BackendError> {
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled());
        }
        let requested = normalize(path);
        let logical = self
            .resolve_alias
            .lock()
            .expect("alias")
            .get(&requested)
            .cloned()
            .unwrap_or(requested);
        Ok(PathIdentity {
            authority: self.authority.clone(),
            namespace: self.authority.clone(),
            logical_path: logical.clone(),
            verified: logical.to_string_lossy().into_owned(),
        })
    }

    async fn read_text(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> Result<TextSnapshot, BackendError> {
        let hold = self.hold.lock().expect("hold").clone();
        if let Some(hold) = hold {
            tokio::select! {
                biased;
                _ = op.cancel.cancelled() => return Err(BackendError::cancelled()),
                _ = hold.notified() => {}
            }
        }
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled());
        }
        if let Some(message) = self.read_error.lock().expect("read error").clone() {
            return Err(BackendError::io(message));
        }
        self.reads
            .lock()
            .expect("reads")
            .push(path.logical_path.clone());
        match self.text(&path.logical_path) {
            Some(text) => Ok(TextSnapshot::Present {
                text,
                revision: TextRevision {
                    token: self.token(&path.logical_path),
                },
            }),
            None => Ok(TextSnapshot::Missing),
        }
    }

    async fn read_binary(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> Result<Vec<u8>, BackendError> {
        match self.read_text(path, op).await? {
            TextSnapshot::Present { text, .. } => Ok(text.into_bytes()),
            TextSnapshot::Missing => Err(BackendError::not_found("not found")),
        }
    }

    async fn list_dir(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> Result<Vec<DirectoryEntry>, BackendError> {
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled());
        }
        let gate = self.list_gate.lock().expect("list gate").clone();
        if let Some(gate) = gate {
            gate.entered.store(true, Ordering::SeqCst);
            let mut rx = gate.tx.subscribe();
            loop {
                if *rx.borrow_and_update() {
                    break;
                }
                if op.cancel.is_cancelled() {
                    return Err(BackendError::cancelled());
                }
                tokio::select! {
                    biased;
                    _ = op.cancel.cancelled() => return Err(BackendError::cancelled()),
                    changed = rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                }
            }
        }
        let dir = normalize(&path.logical_path);
        let mut names: BTreeMap<String, DirectoryEntryKind> = BTreeMap::new();
        for stored in self.files.lock().expect("files").keys() {
            let Ok(rest) = stored.strip_prefix(&dir) else {
                continue;
            };
            let mut parts = rest.components();
            let Some(std::path::Component::Normal(name)) = parts.next() else {
                continue;
            };
            let kind = if parts.next().is_some() {
                DirectoryEntryKind::Directory
            } else {
                DirectoryEntryKind::File
            };
            names
                .entry(name.to_string_lossy().into_owned())
                .or_insert(kind);
        }
        let mut entries: Vec<DirectoryEntry> = names
            .into_iter()
            .map(|(name, kind)| DirectoryEntry {
                path: dir.join(name),
                kind,
            })
            .collect();
        for outside in self.outside.lock().expect("outside").iter() {
            entries.push(DirectoryEntry {
                path: outside.clone(),
                kind: DirectoryEntryKind::File,
            });
        }
        Ok(entries)
    }

    async fn write_text(
        &self,
        path: &PathIdentity,
        text: &str,
        precondition: WritePrecondition,
        op: &BackendOperationContext,
    ) -> Result<WriteReceipt, BackendError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        let gate = self.write_gate.lock().expect("write gate").clone();
        if let Some(gate) = gate {
            *self.write_gate.lock().expect("write gate") = None;
            gate.entered.store(true, Ordering::SeqCst);
            let mut rx = gate.tx.subscribe();
            loop {
                if *rx.borrow_and_update() {
                    break;
                }
                if rx.changed().await.is_err() {
                    break;
                }
            }
            match gate.outcome {
                StartedWrite::Receipt => {}
                StartedWrite::Cancelled => return Err(BackendError::cancelled()),
                StartedWrite::ProvedUnstarted => {
                    return Err(BackendError::cancelled_before_start());
                }
            }
        }
        self.preconditions
            .lock()
            .expect("preconditions")
            .push(precondition.clone());
        if let Some(operation_id) = self.unknown_id.lock().expect("unknown").take() {
            return Err(BackendError::commit_unknown(
                operation_id,
                op.owner.clone(),
                "commit was not acknowledged",
            ));
        }
        if let WritePrecondition::CheckRevision(expected) = &precondition {
            if expected.token != self.token(&path.logical_path) {
                return Err(BackendError::conflict(
                    "revision changed; preview and authorize again before writing",
                ));
            }
        }
        if matches!(precondition, WritePrecondition::AtomicRevision(_)) {
            return Err(BackendError::unsupported("no atomic compare-and-swap"));
        }
        let key = normalize(&path.logical_path);
        self.files
            .lock()
            .expect("files")
            .insert(key.clone(), text.into());
        let revision = {
            let mut revisions = self.revisions.lock().expect("revisions");
            let entry = revisions.entry(key).or_insert(1);
            *entry += 1;
            *entry
        };
        Ok(WriteReceipt {
            operation_id: format!("wrote-{revision}"),
            after: Some(TextSnapshot::Present {
                text: text.into(),
                revision: TextRevision {
                    token: format!("rev-{revision}"),
                },
            }),
            guarantee: WriteGuarantee::BestEffort,
        })
    }
}

fn deleted_line(preview: &PermissionPreview) -> String {
    let Some(ToolDisplayData::Edit(edit)) = &preview.display else {
        return preview.summary.clone();
    };
    edit.hunks
        .iter()
        .flat_map(|hunk| &hunk.lines)
        .find(|line| line.kind == DiffLineKind::Delete)
        .map(|line| line.text.clone())
        .unwrap_or_else(|| preview.summary.clone())
}

fn sampler_config() -> sampler::SamplerConfig {
    sampler::SamplerConfig {
        base_url: "https://example.invalid/v1".into(),
        api_key: Some("k".into()),
        model: "grok-4".into(),
        api_backend: protocol::ApiBackend::ChatCompletions,
        auth_scheme: protocol::AuthScheme::Bearer,
        headers: Vec::new(),
        query_params: Vec::new(),
        context_window: 256_000,
        context_window_overridden: true,
        max_completion_tokens: 8_192,
        max_completion_tokens_overridden: true,
        auto_compact_threshold_percent: 85,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        include_stream_options: true,
        accepts_images: true,
        generation: 0,
        provider_scope: protocol::ProviderScope::new(
            protocol::ApiBackend::ChatCompletions,
            "test",
            "grok-4",
        ),
    }
}

fn wiring() -> SessionWiring {
    SessionWiring::new(protocol::ProviderScope::new(
        protocol::ApiBackend::ChatCompletions,
        "test",
        "grok-4",
    ))
    .with_policy(SessionPolicy::default())
}

#[tokio::test]
async fn preview_commit_and_ledger_share_authority() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    let file = cwd.join("note.txt");
    std::fs::write(&file, NATIVE_TEXT).unwrap();
    let editor = MemFile::new("editor").insert(file.clone(), EDITOR_TEXT);
    let discovery = MemFile::new("remote-discovery");
    let agents = cwd.join("AGENTS.md");
    discovery.insert(agents.clone(), "REMOTE-AGENTS-MARKER\n");
    let skill = cwd
        .join(".nanobuild")
        .join("skills")
        .join("remote-skill")
        .join("SKILL.md");
    discovery.insert(
        skill.clone(),
        "---\nname: remote-skill\ndescription: remote skill\n---\nREMOTE-BODY\n",
    );
    discovery.push_outside(PathBuf::from("/tmp/escape-skill/SKILL.md"));
    std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
    std::fs::write(&agents, "DISK-AGENTS-MARKER\n").unwrap();
    std::fs::write(
        &skill,
        "---\nname: remote-skill\ndescription: disk skill\n---\nDISK-BODY\n",
    )
    .unwrap();
    let disk_only = cwd
        .join(".agents")
        .join("skills")
        .join("disk-only")
        .join("SKILL.md");
    std::fs::create_dir_all(disk_only.parent().unwrap()).unwrap();
    std::fs::write(
        &disk_only,
        "---\nname: disk-only\ndescription: only on disk\n---\nDISK-ONLY\n",
    )
    .unwrap();

    let workspace = WorkspaceIdentity::new("editor-ns".into(), cwd.clone(), vec![]).unwrap();
    let backends = ToolBackends {
        files: editor.clone(),
        commands: Arc::new(NativeCommandBackend::new()),
        discovery_files: discovery.clone(),
    };
    let budget = protocol::ContentBudget::new(32, 1024 * 1024);
    let handle = AgentHost::new_session_in_workspace(
        workspace,
        agent::AgentDefinition::builtin(),
        sampler_config(),
        Arc::new(tools::AtomicPermission::allow_all()),
        None,
        None,
        wiring()
            .with_backends(workspace_of(&cwd), backends)
            .with_delivery_policy(EventDeliveryPolicy::Reliable(budget.clone())),
    )
    .await
    .expect("session");

    let files = handle.tool_bridge().unwrap().files().unwrap();
    let mut ctx = ToolContext::new(handle.cwd(), CancellationToken::new())
        .with_files(files)
        .with_changes(handle.changes_ledger().expect("ledger"))
        .with_change_call(FileChangeCall {
            executor_session_id: handle.session_id(),
            turn_id: "turn-1".into(),
            call_id: "edit-1".into(),
        });
    let args = serde_json::json!({
        "file_path": "note.txt",
        "old_string": EDITOR_TEXT,
        "new_string": COMMITTED_TEXT,
    });
    let permission = tools::permission_preview(&ctx, "edit-1", "search_replace", &args).await;
    let preview = PreviewText {
        before: deleted_line(&permission),
    };
    assert_eq!(preview.before, EDITOR_TEXT);
    let stale = editor.token(&file);
    editor.bump(&file);
    assert_ne!(editor.token(&file), stale);

    tools::implementations::search_replace::SearchReplaceTool
        .run(
            &ctx,
            tools::implementations::search_replace::SearchReplaceArgs {
                file_path: "note.txt".into(),
                old_string: EDITOR_TEXT.into(),
                new_string: COMMITTED_TEXT.into(),
                replace_all: false,
            },
        )
        .await;
    let pair = handle
        .changes_ledger()
        .unwrap()
        .file_text("note.txt")
        .expect("ledger text");
    let ledger = LedgerText {
        before: pair.0,
        after: pair.1,
    };
    assert_eq!(ledger.before, preview.before);
    assert_eq!(ledger.after, COMMITTED_TEXT);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), NATIVE_TEXT);
    assert_eq!(editor.text(&file).as_deref(), Some(COMMITTED_TEXT));
    let precondition = editor
        .preconditions
        .lock()
        .expect("preconditions")
        .last()
        .cloned()
        .expect("precondition");
    match precondition {
        WritePrecondition::CheckRevision(revision) => assert_ne!(revision.token, stale),
        other => panic!("commit must recheck the revision, got {other:?}"),
    }
    assert!(matches!(
        FileBackend::write_text(
            editor.as_ref(),
                &PathIdentity {
                    authority: "editor".into(),
                    namespace: "editor".into(),
                    logical_path: file.clone(),
                    verified: file.display().to_string(),
                },
                "stale",
                WritePrecondition::CheckRevision(TextRevision { token: stale }),
                &BackendOperationContext {
                    owner: ExecutionOwner {
                        session_id: "s".into(),
                        executor_id: None,
                        turn_id: None,
                    },
                    cancel: CancellationToken::new(),
                    phase: tools::ReadGuardPhase::Preview,
                },
            )
            .await,
        Err(error) if error.kind() == BackendErrorKind::Conflict
    ));

    let child = child_of(&handle, &cwd).await;
    let parent_shell_state_owner = handle.shell_state_owner().unwrap();
    let child_shell_state_owner = child.shell_state_owner().unwrap();
    assert_ne!(parent_shell_state_owner, child_shell_state_owner);
    assert!(tools::FileOpLock::ptr_eq(
        &handle.file_op_lock().unwrap(),
        &child.file_op_lock().unwrap()
    ));
    assert_eq!(handle.files_addr(), child.files_addr());
    assert_eq!(handle.commands_addr(), child.commands_addr());
    assert_eq!(handle.budget_addr(), child.budget_addr());
    assert_eq!(handle.budget_addr(), Some(Arc::as_ptr(&budget) as usize));
    assert_ne!(handle.turn_gate_id(), child.turn_gate_id());
    assert_ne!(handle.registry_addr(), child.registry_addr());

    let items = handle.items().await.unwrap();
    let prompt = items
        .iter()
        .map(|item| format!("{item:?}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(prompt.contains("REMOTE-AGENTS-MARKER"), "{prompt}");
    assert!(!prompt.contains("DISK-AGENTS-MARKER"), "{prompt}");
    assert!(discovery.saw_read(&agents));
    assert!(discovery.saw_read(&skill));
    assert!(!discovery.saw_read(Path::new("/tmp/escape-skill/SKILL.md")));
    let skills = handle.skills_status();
    assert!(skills.iter().any(|skill| {
        skill.name == "remote-skill" && skill.user_invocable && skill.description == "remote skill"
    }));
    assert!(skills.iter().all(|skill| skill.name != "disk-only"));
    ctx = ctx.with_discovery(handle.extensions().discovery_source().unwrap());
    let loaded = handle
        .tool_bridge()
        .unwrap()
        .call(
            ctx,
            "load_skill",
            serde_json::json!({"name": "remote-skill"}),
            "load-1",
        )
        .await;
    assert!(
        loaded.prompt_text.contains("REMOTE-BODY"),
        "{}",
        loaded.prompt_text
    );
    assert!(!loaded.prompt_text.contains("DISK-BODY"));
    let files_before = handle.files_addr();
    let reloaded = handle.submit_skills_reload();
    tokio::time::timeout(std::time::Duration::from_secs(2), reloaded.completion)
        .await
        .expect("reload")
        .expect("reload oneshot")
        .expect("reload");
    assert_eq!(handle.files_addr(), files_before);
    assert!(handle
        .skills_status()
        .iter()
        .any(|skill| skill.description == "remote skill"));

    shell::RewindState::new(handle.session_path()).capture_before(&cwd, "note.txt");
    assert_eq!(editor.text(&file).as_deref(), Some(COMMITTED_TEXT));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), NATIVE_TEXT);

    child.shutdown().await.unwrap();
    handle.shutdown().await.unwrap();
}

struct PreviewText {
    before: String,
}

struct LedgerText {
    before: String,
    after: String,
}

fn workspace_of(cwd: &Path) -> WorkspaceIdentity {
    WorkspaceIdentity::new("editor-ns".into(), cwd.to_path_buf(), vec![]).unwrap()
}

async fn child_of(parent: &shell::SessionHandle, cwd: &Path) -> shell::SessionHandle {
    let inherited: SessionInheritance = parent.inheritance().expect("inheritance");
    let factory = ChildSessionFactory::new(
        parent.permission(),
        parent.file_op_lock().unwrap(),
        cwd.join("children"),
    )
    .with_inherited(inherited)
    .with_delivery(EventDeliveryPolicy::Reliable(protocol::ContentBudget::new(
        8, 1024,
    )))
    .with_sampler_factory(|_| scripted_handle(vec![]).0);
    factory
        .create(child_config(cwd.to_path_buf()))
        .await
        .expect("child")
}

fn child_config(cwd: PathBuf) -> ChildSessionConfig {
    let endpoint = EndpointUpdate {
        base_url: "https://child.example/v1".into(),
        api_key: None,
        api_backend: protocol::ApiBackend::ChatCompletions,
        auth_scheme: protocol::AuthScheme::None,
        headers: Vec::new(),
        query_params: Vec::new(),
        model: "child-model".into(),
        context_window: 50_000,
        max_completion_tokens: 512,
        context_window_overridden: true,
        max_completion_tokens_overridden: true,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        include_stream_options: true,
        accepts_images: false,
    };
    let route = RouteSnapshot {
        route_name: "child".into(),
        model_id: "child-model".into(),
        endpoint,
        reasoning: false,
        startup_thinking: None,
        thinking_map: BTreeMap::new(),
    };
    let definition = agent::AgentDefinition::builtin();
    let policy = SessionPolicy::default();
    let skills = SkillsConfig::default();
    let discovery_roots = DiscoveryRoots {
        cwd: cwd.clone(),
        ..DiscoveryRoots::default()
    };
    let reload_spec = PersistedChildConfig {
        version: 1,
        cwd: cwd.clone(),
        definition: PersistedAgentDefinition::from_definition(&definition),
        policy: PersistedSessionPolicy::from_policy(&policy),
        skills: skills.clone(),
        discovery_roots: discovery_roots.clone(),
        auto_compact_threshold_percent: 85,
        max_turns: 4,
        route: PersistedRouteSettings::from_route(&route, None),
        provider: ConfigRef {
            source: ConfigSourceRef::Ephemeral,
            selector: "child-model".into(),
            revision: definition_fingerprint("child"),
        },
        mcp: BTreeMap::new(),
        credential_refs: Vec::new(),
    };
    ChildSessionConfig {
        cwd,
        definition,
        route,
        thinking_level: None,
        policy,
        mcp_servers: BTreeMap::new(),
        skills,
        discovery_roots,
        auto_compact_threshold_percent: 85,
        max_turns: 4,
        reload_spec,
    }
}

#[tokio::test]
async fn overlapping_roots_share_one_authority_lock() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let shared = root.join("shared");
    let left = root.join("left");
    let right = root.join("right");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::create_dir_all(&left).unwrap();
    std::fs::create_dir_all(&right).unwrap();
    let left_ws = WorkspaceIdentity::new("left".into(), left, vec![shared.clone()]).unwrap();
    let right_ws = WorkspaceIdentity::new("right".into(), right, vec![shared]).unwrap();
    let first = AgentHost::new_session_in_workspace(
        left_ws,
        agent::AgentDefinition::builtin(),
        sampler_config(),
        Arc::new(tools::AtomicPermission::allow_all()),
        None,
        None,
        wiring(),
    )
    .await
    .unwrap();
    let second = AgentHost::new_session_in_workspace(
        right_ws,
        agent::AgentDefinition::builtin(),
        sampler_config(),
        Arc::new(tools::AtomicPermission::allow_all()),
        None,
        None,
        wiring(),
    )
    .await
    .unwrap();
    assert!(tools::FileOpLock::ptr_eq(
        &first.file_op_lock().unwrap(),
        &second.file_op_lock().unwrap()
    ));
    assert_ne!(first.shell_state_owner(), second.shell_state_owner());
    first.shutdown().await.unwrap();
    second.shutdown().await.unwrap();
}

#[tokio::test]
async fn unconfirmed_write_stays_quarantined_until_receipt_or_proved_stop() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    let file = cwd.join("note.txt");
    std::fs::write(&file, "disk").unwrap();
    let editor = MemFile::new("quarantine-editor").insert(file.clone(), "before");
    editor.arm_unknown("op-1");
    let ctx = ToolContext::new(cwd.clone(), CancellationToken::new()).with_files(editor.clone());
    let result = tools::implementations::write_file::WriteFileTool
        .run(
            &ctx,
            tools::implementations::write_file::WriteFileArgs {
                path: file.display().to_string(),
                content: "after".into(),
            },
        )
        .await;
    assert!(!result.ok, "{}", result.prompt_text);
    let authority = editor.authority();
    let coordinator = workspace_mutations();
    assert!(coordinator.is_quarantined(&authority, &normalize(&file)));
    coordinator.note_reread(&authority, &normalize(&file));
    coordinator.note_timeout(&authority, &normalize(&file));
    assert!(coordinator.is_quarantined(&authority, &normalize(&file)));
    assert_eq!(editor.text(&file).as_deref(), Some("before"));
    let receipt = WriteReceipt {
        operation_id: "op-1".into(),
        after: None,
        guarantee: WriteGuarantee::BestEffort,
    };
    assert!(coordinator.clear_receipt(&authority, &normalize(&file), &receipt));
    assert!(!coordinator.is_quarantined(&authority, &normalize(&file)));

    editor.arm_unknown("op-2");
    let again = tools::implementations::write_file::WriteFileTool
        .run(
            &ctx,
            tools::implementations::write_file::WriteFileArgs {
                path: file.display().to_string(),
                content: "later".into(),
            },
        )
        .await;
    assert!(!again.ok);
    assert!(coordinator.is_quarantined(&authority, &normalize(&file)));
    let idle = CancellationToken::new();
    assert!(!coordinator.clear_proved_stop(&authority, &normalize(&file), "op-2", &idle));
    coordinator.note_timeout(&authority, &normalize(&file));
    assert!(coordinator.is_quarantined(&authority, &normalize(&file)));
    idle.cancel();
    assert!(coordinator.clear_proved_stop(&authority, &normalize(&file), "op-2", &idle));
    assert!(!coordinator.is_quarantined(&authority, &normalize(&file)));
}

#[tokio::test]
async fn preview_read_selects_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    let file = cwd.join("note.txt");
    std::fs::write(&file, NATIVE_TEXT).unwrap();
    let editor = MemFile::new("slow-editor").insert(file, EDITOR_TEXT);
    let _hold = editor.hold_reads();
    let cancel = CancellationToken::new();
    let ctx = ToolContext::new(cwd, cancel.clone()).with_files(editor);
    let args = serde_json::json!({
        "file_path": "note.txt",
        "old_string": EDITOR_TEXT,
        "new_string": COMMITTED_TEXT,
    });
    let pending = tools::permission_preview(&ctx, "edit-1", "search_replace", &args);
    cancel.cancel();
    let preview = tokio::time::timeout(std::time::Duration::from_secs(1), pending)
        .await
        .expect("preview read must select cancel");
    assert!(
        preview.summary.contains("cancelled"),
        "summary was {}",
        preview.summary
    );
}

async fn wait_flag(flag: impl Fn() -> bool) {
    let start = std::time::Instant::now();
    while !flag() {
        if start.elapsed() > std::time::Duration::from_secs(3) {
            panic!("timed out waiting for discovery");
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

async fn remote_discovery_session() -> (
    tempfile::TempDir,
    PathBuf,
    Arc<MemFile>,
    shell::SessionHandle,
) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    let discovery = MemFile::new("remote-discovery");
    let skill = cwd
        .join(".nanobuild")
        .join("skills")
        .join("remote-skill")
        .join("SKILL.md");
    discovery.insert(
        skill.clone(),
        "---\nname: remote-skill\ndescription: remote skill\n---\nREMOTE-BODY\n",
    );
    std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
    std::fs::write(
        &skill,
        "---\nname: remote-skill\ndescription: disk skill\n---\nDISK-BODY\n",
    )
    .unwrap();
    let disk_only = cwd
        .join(".agents")
        .join("skills")
        .join("disk-only")
        .join("SKILL.md");
    std::fs::create_dir_all(disk_only.parent().unwrap()).unwrap();
    std::fs::write(
        &disk_only,
        "---\nname: disk-only\ndescription: only on disk\n---\nDISK-ONLY\n",
    )
    .unwrap();
    let workspace = WorkspaceIdentity::new("editor-ns".into(), cwd.clone(), vec![]).unwrap();
    let backends = ToolBackends {
        files: MemFile::new("editor"),
        commands: Arc::new(NativeCommandBackend::new()),
        discovery_files: discovery.clone(),
    };
    let handle = AgentHost::new_session_in_workspace(
        workspace,
        agent::AgentDefinition::builtin(),
        sampler_config(),
        Arc::new(tools::AtomicPermission::allow_all()),
        None,
        None,
        wiring().with_backends(workspace_of(&cwd), backends),
    )
    .await
    .expect("session");
    (dir, cwd, discovery, handle)
}

#[tokio::test]
async fn pending_discovery_reload_completes_when_woken() {
    let (_dir, _cwd, discovery, handle) = remote_discovery_session().await;
    let gate = discovery.arm_list_gate();
    let mut submitted = handle.submit_skills_reload();
    wait_flag(|| gate.entered()).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        matches!(
            submitted.completion.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ),
        "a pending discovery future must stay parked until it is woken"
    );
    gate.release();
    let reloaded = tokio::time::timeout(std::time::Duration::from_secs(2), submitted.completion)
        .await
        .expect("woken discovery must finish the reload")
        .expect("reload oneshot");
    assert!(reloaded.is_ok(), "{reloaded:?}");
    assert!(handle
        .skills_status()
        .iter()
        .any(|skill| skill.name == "remote-skill" && skill.description == "remote skill"));

    let gate = discovery.arm_list_gate();
    let mut submitted = handle.submit_skills_reload();
    wait_flag(|| gate.entered()).await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        matches!(
            submitted.completion.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ),
        "cancel must observe a reload that is still waiting"
    );
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Cancel {
        drop_queue: false,
        quiet_drop: false,
        respond_to: tx,
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), rx)
        .await
        .expect("cancel ack")
        .expect("cancel ack dropped");
    let cancelled = tokio::time::timeout(std::time::Duration::from_secs(2), submitted.completion)
        .await
        .expect("cancel must stop the reload")
        .expect("reload oneshot");
    assert!(
        matches!(cancelled, Err(ref message) if message.contains("cancelled")),
        "{cancelled:?}"
    );
    assert!(handle
        .skills_status()
        .iter()
        .any(|skill| skill.description == "remote skill"));
    assert!(handle
        .skills_status()
        .iter()
        .all(|skill| skill.name != "disk-only"));
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn child_explicit_discovery_does_not_keep_disk_skills() {
    let (dir, cwd, discovery, parent) = remote_discovery_session().await;
    let gate = discovery.arm_list_gate();
    let inherited = parent.inheritance().expect("inheritance");
    let factory = ChildSessionFactory::new(
        parent.permission(),
        parent.file_op_lock().unwrap(),
        cwd.join("children"),
    )
    .with_inherited(inherited)
    .with_sampler_factory(|_| scripted_handle(vec![]).0);
    let finished = Arc::new(AtomicBool::new(false));
    let finished_flag = Arc::clone(&finished);
    let child_cwd = cwd.clone();
    let create = tokio::spawn(async move {
        let result = factory.create(child_config(child_cwd)).await;
        finished_flag.store(true, Ordering::SeqCst);
        result
    });
    wait_flag(|| gate.entered()).await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        !finished.load(Ordering::SeqCst),
        "disk skills must not be published before discovery finishes"
    );
    gate.release();
    let child = tokio::time::timeout(std::time::Duration::from_secs(2), create)
        .await
        .expect("woken child discovery")
        .expect("child task")
        .expect("child");
    let skills = child.skills_status();
    let names: Vec<_> = skills.iter().map(|skill| skill.name.as_str()).collect();
    assert!(
        !names.contains(&"disk-only"),
        "disk-only skills stayed in the child: {names:?}"
    );
    assert!(
        child
            .skills_status()
            .iter()
            .any(|skill| { skill.name == "remote-skill" && skill.description == "remote skill" }),
        "{names:?}"
    );

    let mut failing = child_config(cwd.clone());
    failing.skills.paths = vec!["~".into()];
    failing.reload_spec.skills = failing.skills.clone();
    let failed = ChildSessionFactory::new(
        parent.permission(),
        parent.file_op_lock().unwrap(),
        dir.path().join("failed-children"),
    )
    .with_inherited(parent.inheritance().expect("inheritance"))
    .with_sampler_factory(|_| scripted_handle(vec![]).0)
    .create(failing)
    .await;
    if let Ok(handle) = failed {
        let names: Vec<_> = handle
            .skills_status()
            .iter()
            .map(|skill| skill.name.clone())
            .collect();
        handle.shutdown().await.ok();
        panic!("failed explicit discovery returned a child with {names:?}");
    }
    child.shutdown().await.unwrap();
    parent.shutdown().await.unwrap();
}

#[tokio::test]
async fn quarantine_uses_resolved_logical_path() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    let file = cwd.join("note.txt");
    std::fs::create_dir_all(cwd.join("nested")).unwrap();
    let editor = MemFile::new("alias-editor").insert(file.clone(), "before");
    editor.arm_unknown("op-alias");
    let ctx = ToolContext::new(cwd.clone(), CancellationToken::new()).with_files(editor.clone());
    let first = tools::implementations::write_file::WriteFileTool
        .run(
            &ctx,
            tools::implementations::write_file::WriteFileArgs {
                path: file.display().to_string(),
                content: "after".into(),
            },
        )
        .await;
    assert!(!first.ok, "{}", first.prompt_text);
    let authority = editor.authority();
    let coordinator = workspace_mutations();
    assert!(coordinator.is_quarantined(&authority, &normalize(&file)));
    let dotted = cwd.join("nested").join("..").join("note.txt");
    assert_ne!(dotted, file);
    assert_eq!(normalize(&dotted), normalize(&file));
    let second = tools::implementations::write_file::WriteFileTool
        .run(
            &ctx,
            tools::implementations::write_file::WriteFileArgs {
                path: dotted.display().to_string(),
                content: "smuggled".into(),
            },
        )
        .await;
    assert!(
        !second.ok,
        "dotted path must still see the quarantine: {}",
        second.prompt_text
    );
    assert_eq!(editor.text(&file).as_deref(), Some("before"));
    assert!(coordinator.is_quarantined(&authority, &normalize(&dotted)));
    let dot = cwd.join(".").join("note.txt");
    let third = tools::implementations::write_file::WriteFileTool
        .run(
            &ctx,
            tools::implementations::write_file::WriteFileArgs {
                path: dot.display().to_string(),
                content: "smuggled-dot".into(),
            },
        )
        .await;
    assert!(!third.ok, "{}", third.prompt_text);
    assert_eq!(editor.text(&file).as_deref(), Some("before"));
    let receipt = WriteReceipt {
        operation_id: "op-alias".into(),
        after: None,
        guarantee: WriteGuarantee::BestEffort,
    };
    assert!(coordinator.clear_receipt(&authority, &normalize(&file), &receipt));
    assert!(!coordinator.is_quarantined(&authority, &normalize(&dot)));
}

#[tokio::test]
async fn write_file_read_error_is_not_a_create() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    let binary = cwd.join("binary.txt");
    let original = [0xff, 0xfe, b'a'];
    std::fs::write(&binary, original).unwrap();
    let ctx = ToolContext::new(cwd.clone(), CancellationToken::new());
    let result = tools::implementations::write_file::WriteFileTool
        .run(
            &ctx,
            tools::implementations::write_file::WriteFileArgs {
                path: "binary.txt".into(),
                content: "replaced".into(),
            },
        )
        .await;
    assert!(!result.ok, "{}", result.prompt_text);
    assert_eq!(std::fs::read(&binary).unwrap(), original);
    assert!(
        !matches!(
            result.display,
            Some(ToolDisplayData::Edit(ref display)) if display.kind == EditKind::Create
        ),
        "non-utf8 before must not be shown as Create"
    );

    let io_file = cwd.join("kept.txt");
    let editor = MemFile::new("io-editor").insert(io_file.clone(), "keep");
    editor.fail_reads("backend io failed");
    let io_result = tools::implementations::write_file::WriteFileTool
        .run(
            &ToolContext::new(cwd.clone(), CancellationToken::new()).with_files(editor.clone()),
            tools::implementations::write_file::WriteFileArgs {
                path: io_file.display().to_string(),
                content: "overwritten".into(),
            },
        )
        .await;
    assert!(!io_result.ok, "{}", io_result.prompt_text);
    assert_eq!(editor.text(&io_file).as_deref(), Some("keep"));
    assert!(
        !matches!(
            io_result.display,
            Some(ToolDisplayData::Edit(ref display)) if display.kind == EditKind::Create
        ),
        "an io error must not be shown as Create"
    );

    let secret = cwd.join("secret.txt");
    std::fs::write(&secret, "hidden").unwrap();
    let session = SessionPolicy {
        policy: PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Read,
            pattern: Some("**/secret.txt".into()),
        }])
        .unwrap(),
        writable_roots: vec![],
        enforce_workspace_boundary: false,
        bash_enforcement: tools::BashEnforcement::Unrestricted,
        sandbox_available: false,
    };
    let guarded = ToolContext::new(cwd, CancellationToken::new())
        .with_read_phase(ReadGuardPhase::Preview)
        .with_guards(
            Some(ReadPathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
            Some(WritePathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
        );
    let denied = tools::implementations::write_file::WriteFileTool
        .run(
            &guarded,
            tools::implementations::write_file::WriteFileArgs {
                path: "secret.txt".into(),
                content: "still written".into(),
            },
        )
        .await;
    assert!(
        denied.ok,
        "a denied read must not block a write the write guard allows: {}",
        denied.prompt_text
    );
    assert_eq!(std::fs::read_to_string(&secret).unwrap(), "still written");
    match denied.display {
        Some(ToolDisplayData::Edit(display)) => {
            assert_ne!(
                display.kind,
                EditKind::Create,
                "an unreadable existing file must not be shown as Create"
            );
        }
        other => panic!("expected an edit display, got {other:?}"),
    }
}

#[tokio::test]
async fn agents_outside_workspace_do_not_enter_the_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let parent = root.join("parent");
    let project = parent.join("project");
    let extra = project.join("extra");
    let user_dir = root.join("user-dir");
    let home_dir = root.join("home-dir");
    let outside = root.join("outside");
    std::fs::create_dir_all(&extra).unwrap();
    std::fs::create_dir_all(&user_dir).unwrap();
    std::fs::create_dir_all(&home_dir).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    let parent_agents = parent.join("AGENTS.md");
    let project_agents = project.join("AGENTS.md");
    let extra_agents = extra.join("AGENTS.md");
    let user_agents = user_dir.join("AGENTS.md");
    let home_agents = home_dir.join("AGENTS.md");
    let outside_agents = outside.join("AGENTS.md");
    let discovery = MemFile::new("boundary-discovery")
        .insert(parent_agents.clone(), "PARENT-OUTSIDE-MARKER\n")
        .insert(extra_agents.clone(), "EXTRA-INSIDE-MARKER\n")
        .insert(user_agents.clone(), "USER-AGENTS-MARKER\n")
        .insert(home_agents.clone(), "HOME-NOT-AUTHORIZED-MARKER\n")
        .insert(outside_agents.clone(), "SMUGGLED-OUTSIDE-MARKER\n");
    discovery.alias_resolve(project_agents.clone(), outside_agents.clone());

    let workspace =
        WorkspaceIdentity::new("editor-ns".into(), project.clone(), vec![extra.clone()]).unwrap();
    let backends = ToolBackends {
        files: MemFile::new("editor"),
        commands: Arc::new(NativeCommandBackend::new()),
        discovery_files: discovery.clone(),
    };
    let handle = AgentHost::new_session_in_workspace(
        workspace.clone(),
        agent::AgentDefinition::builtin(),
        sampler_config(),
        Arc::new(tools::AtomicPermission::allow_all()),
        None,
        None,
        wiring()
            .with_backends(workspace, backends)
            .with_skill_roots(Some(user_dir), Some(home_dir), None),
    )
    .await
    .expect("session");
    let prompt = handle
        .items()
        .await
        .unwrap()
        .iter()
        .map(|item| format!("{item:?}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !prompt.contains("PARENT-OUTSIDE-MARKER") && !prompt.contains("SMUGGLED-OUTSIDE-MARKER"),
        "outside discovery text entered the system prompt:\n{prompt}"
    );
    assert!(
        prompt.contains("USER-AGENTS-MARKER"),
        "authorized user dir was dropped:\n{prompt}"
    );
    assert!(
        prompt.contains("EXTRA-INSIDE-MARKER"),
        "workspace root AGENTS.md was dropped:\n{prompt}"
    );
    assert!(
        !prompt.contains("HOME-NOT-AUTHORIZED-MARKER"),
        "unauthorized home instructions entered the prompt:\n{prompt}"
    );
    assert!(!discovery.saw_read(&parent_agents));
    assert!(!discovery.saw_read(&outside_agents));
    assert!(discovery.saw_read(&user_agents));
    assert!(discovery.saw_read(&extra_agents));
    assert!(!discovery.saw_read(&home_agents));
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn inflight_write_keeps_receipt_when_cancel_is_ready() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    let file = cwd.join("note.txt");
    let editor = MemFile::new("receipt-editor").insert(file.clone(), "before");
    let gate = editor.arm_write_gate(StartedWrite::Receipt);
    let cancel = CancellationToken::new();
    let ctx = ToolContext::new(cwd.clone(), cancel.clone()).with_files(editor.clone());
    let write = tokio::spawn(async move {
        tools::implementations::write_file::WriteFileTool
            .run(
                &ctx,
                tools::implementations::write_file::WriteFileArgs {
                    path: file.display().to_string(),
                    content: "after-body".into(),
                },
            )
            .await
    });
    wait_flag(|| gate.entered()).await;
    cancel.cancel();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    gate.release();
    let result = tokio::time::timeout(std::time::Duration::from_secs(2), write)
        .await
        .expect("in-flight write_text must finish with its own result")
        .expect("write task");
    assert!(
        result.ok,
        "in-flight write_text result was dropped: {}",
        result.prompt_text
    );
    assert_eq!(
        editor.text(&cwd.join("note.txt")).as_deref(),
        Some("after-body")
    );
    assert!(!workspace_mutations()
        .is_quarantined(&editor.authority(), &normalize(&cwd.join("note.txt"))));
}

#[tokio::test]
async fn inflight_cancel_without_receipt_stays_quarantined() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::create_dir_all(cwd.join("nested")).unwrap();
    let file = cwd.join("note.txt");
    let editor = MemFile::new("noreceipt-editor").insert(file.clone(), "before");
    let gate = editor.arm_write_gate(StartedWrite::Cancelled);
    let cancel = CancellationToken::new();
    let ctx = ToolContext::new(cwd.clone(), cancel.clone()).with_files(editor.clone());
    let write_path = file.display().to_string();
    let write = tokio::spawn(async move {
        tools::implementations::write_file::WriteFileTool
            .run(
                &ctx,
                tools::implementations::write_file::WriteFileArgs {
                    path: write_path,
                    content: "after".into(),
                },
            )
            .await
    });
    wait_flag(|| gate.entered()).await;
    cancel.cancel();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    gate.release();
    let result = tokio::time::timeout(std::time::Duration::from_secs(2), write)
        .await
        .expect("in-flight write must not be dropped")
        .expect("write task");
    assert!(!result.ok, "{}", result.prompt_text);
    assert_eq!(editor.text(&file).as_deref(), Some("before"));
    let authority = editor.authority();
    let coordinator = workspace_mutations();
    assert!(coordinator.is_quarantined(&authority, &normalize(&file)));
    let dotted = cwd.join("nested").join("..").join("note.txt");
    let second = tools::implementations::write_file::WriteFileTool
        .run(
            &ToolContext::new(cwd, CancellationToken::new()).with_files(editor.clone()),
            tools::implementations::write_file::WriteFileArgs {
                path: dotted.display().to_string(),
                content: "smuggled".into(),
            },
        )
        .await;
    assert!(
        !second.ok,
        "a later spelling stayed writable after an in-flight write with no receipt: {}",
        second.prompt_text
    );
    assert_eq!(editor.text(&file).as_deref(), Some("before"));
    assert!(coordinator.is_quarantined(&authority, &normalize(&dotted)));
}

#[tokio::test]
async fn cancel_before_start_lets_the_backend_prove_it() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::create_dir_all(cwd.join("nested")).unwrap();
    let file = cwd.join("note.txt");
    let editor = MemFile::new("unstarted-editor").insert(file.clone(), "before");
    let gate = editor.arm_write_gate(StartedWrite::ProvedUnstarted);
    let cancel = CancellationToken::new();
    let ctx = ToolContext::new(cwd.clone(), cancel.clone()).with_files(editor.clone());
    let target = file.clone();
    let write = tokio::spawn(async move {
        ctx.commit_text(&target, "after", WritePrecondition::None)
            .await
    });
    wait_flag(|| gate.entered()).await;
    cancel.cancel();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    gate.release();
    let error = tokio::time::timeout(std::time::Duration::from_secs(2), write)
        .await
        .expect("backend proof must be kept")
        .expect("write task")
        .expect_err("proved unstarted write is not a receipt");
    assert!(
        editor.writes() >= 1 && error.proved_unstarted(),
        "in-flight write_text was dropped; synthetic cancel proved_unstarted={} writes={}: {error}",
        error.proved_unstarted(),
        editor.writes()
    );
    let authority = editor.authority();
    let coordinator = workspace_mutations();
    assert!(!coordinator.is_quarantined(&authority, &normalize(&file)));
    assert_eq!(editor.text(&file).as_deref(), Some("before"));
    let dotted = cwd.join("nested").join("..").join("note.txt");
    let later = ToolContext::new(cwd, CancellationToken::new())
        .with_files(editor.clone())
        .commit_text(&dotted, "later", WritePrecondition::None)
        .await
        .expect("a proved stop must leave the path writable");
    assert!(!later.operation_id.is_empty());
    assert_eq!(editor.text(&file).as_deref(), Some("later"));
    assert!(!coordinator.is_quarantined(&authority, &normalize(&dotted)));
}

#[tokio::test]
async fn disk_edit_preview_commit_and_ledger_share_the_native_file() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    let file = cwd.join("note.txt");
    std::fs::write(&file, "disk original").unwrap();
    let lock = workspace_mutations().lock_for(&"native".into());
    let files = Arc::new(
        tools::NativeFileBackend::new(
            WorkspaceIdentity::new("editor-ns".into(), cwd.clone(), vec![]).unwrap(),
            SessionPolicy::default(),
            lock.clone(),
        )
        .with_disk_edit(),
    );
    assert!(tools::FileOpLock::ptr_eq(
        &lock,
        &workspace_mutations().lock_for(&"native".into())
    ));
    let ledger = shell::ChangesLedger::new("disk-session".into(), cwd.clone());
    let ctx = ToolContext::new(cwd.clone(), CancellationToken::new())
        .with_files(files)
        .with_changes(Arc::clone(&ledger) as Arc<dyn tools::FileChangeObserver>)
        .with_change_call(FileChangeCall {
            executor_session_id: "disk-session".into(),
            turn_id: "turn-1".into(),
            call_id: "edit-1".into(),
        });
    let args = serde_json::json!({
        "file_path": "note.txt",
        "old_string": "disk original",
        "new_string": "disk changed",
    });
    let permission = tools::permission_preview(&ctx, "edit-1", "search_replace", &args).await;
    assert!(
        permission.summary.contains("disk edit"),
        "native fallback must be marked as a disk edit: {}",
        permission.summary
    );
    let permission_before = deleted_line(&permission);
    let edited = tools::implementations::search_replace::SearchReplaceTool
        .run(
            &ctx,
            tools::implementations::search_replace::SearchReplaceArgs {
                file_path: "note.txt".into(),
                old_string: "disk original".into(),
                new_string: "disk changed".into(),
                replace_all: false,
            },
        )
        .await;
    assert!(edited.ok, "{}", edited.prompt_text);
    let (ledger_before, ledger_after) = ledger.file_text("note.txt").expect("ledger text");
    assert_eq!(permission_before, ledger_before);
    assert_eq!(ledger_after, "disk changed");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "disk changed");
}
