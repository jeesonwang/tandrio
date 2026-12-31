use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use protocol::{ExecutionOwner, WorkspaceIdentity};
use sampler::{scripted_handle, EndpointUpdate};
use shell::{
    default_child_role, definition_fingerprint, AgentHost, ChildSessionConfig, ChildSessionFactory,
    ConfigRef, ConfigSourceRef, EventDeliveryPolicy, PersistedAgentDefinition,
    PersistedChildConfig, PersistedRouteSettings, PersistedSessionPolicy, ReloadRequest,
    RouteSnapshot, SessionCommand, SessionInheritance, SessionWiring, SpawnRequest, ToolBackends,
    DEFAULT_MAX_RESIDENT_SUBAGENTS,
};
use skills::{DiscoveryRoots, SkillsConfig};
use tokio::sync::{oneshot, watch, Notify};
use tokio_util::sync::CancellationToken;
use tools::{
    workspace_mutations, BackendError, BackendErrorKind, BackendOperationContext, DiffLineKind,
    DirectoryEntry, DirectoryEntryKind, EditKind, FileBackend, FileChangeCall, FileIntent,
    ForkTurns, NativeCommandBackend, PathIdentity, PermissionPolicy, PermissionPreview,
    PermissionRule, ReadGuardPhase, ReadPathGuard, RuleAction, RuleTool, SessionPolicy,
    TextRevision, TextSnapshot, Tool, ToolContext, ToolDisplayData, ToolScope, WaitBounds,
    WriteGuarantee, WritePathGuard, WritePrecondition, WriteReceipt,
};

const EDITOR_TEXT: &str = "editor-body";
const COMMITTED_TEXT: &str = "committed-body";
const NATIVE_TEXT: &str = "native-disk";

struct MemFile {
    authority: String,
    namespace: String,
    files: Mutex<BTreeMap<PathBuf, String>>,
    revisions: Mutex<BTreeMap<PathBuf, u64>>,
    reads: Mutex<Vec<PathBuf>>,
    read_attempts: AtomicUsize,
    listed: Mutex<Vec<PathBuf>>,
    listed_raw: Mutex<Vec<PathBuf>>,
    cancel_reads: AtomicBool,
    preconditions: Mutex<Vec<WritePrecondition>>,
    hold: Mutex<Option<Arc<Notify>>>,
    unknown_id: Mutex<Option<String>>,
    outside: Mutex<Vec<PathBuf>>,
    list_gate: Mutex<Option<Arc<ListGate>>>,
    read_error: Mutex<Option<String>>,
    transient_read_error_path: Mutex<Option<PathBuf>>,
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
        Self::in_namespace(authority, authority)
    }

    fn in_namespace(authority: &str, namespace: &str) -> Arc<Self> {
        Arc::new(Self {
            namespace: namespace.into(),
            authority: authority.into(),
            files: Mutex::new(BTreeMap::new()),
            revisions: Mutex::new(BTreeMap::new()),
            reads: Mutex::new(Vec::new()),
            read_attempts: AtomicUsize::new(0),
            listed: Mutex::new(Vec::new()),
            listed_raw: Mutex::new(Vec::new()),
            cancel_reads: AtomicBool::new(false),
            preconditions: Mutex::new(Vec::new()),
            hold: Mutex::new(None),
            unknown_id: Mutex::new(None),
            outside: Mutex::new(Vec::new()),
            list_gate: Mutex::new(None),
            read_error: Mutex::new(None),
            transient_read_error_path: Mutex::new(None),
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

    fn alias_resolve_raw(self: &Arc<Self>, from: PathBuf, to: PathBuf) -> Arc<Self> {
        self.resolve_alias
            .lock()
            .expect("alias")
            .insert(normalize(&from), to);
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
            namespace: self.namespace.clone(),
            logical_path: logical.clone(),
            verified: logical.to_string_lossy().into_owned(),
        })
    }

    async fn read_text(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> Result<TextSnapshot, BackendError> {
        self.read_attempts.fetch_add(1, Ordering::SeqCst);
        if self.cancel_reads.load(Ordering::SeqCst) {
            return Err(BackendError::cancelled());
        }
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
        if self
            .transient_read_error_path
            .lock()
            .expect("transient read error path")
            .as_deref()
            == Some(path.logical_path.as_path())
        {
            return Err(BackendError::io("transient AGENTS.md read error"));
        }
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
        self.listed_raw
            .lock()
            .expect("raw listed")
            .push(path.logical_path.clone());
        let dir = normalize(&path.logical_path);
        self.listed.lock().expect("listed").push(dir.clone());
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
                    "revision changed on disk; re-read with read_file and revise the change before retrying",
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
            after_invalid: false,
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
        model: "gpt-5".into(),
        api_backend: protocol::ApiBackend::ChatCompletions,
        auth_scheme: protocol::AuthScheme::Bearer,
        headers: Vec::new(),
        header_values: Default::default(),
        command_cwd: None,
        query_params: Vec::new(),
        context_window: 256_000,
        context_window_overridden: true,
        max_completion_tokens: 8_192,
        max_completion_tokens_overridden: true,
        auto_compact_threshold_percent: 85,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: true,
        accepts_images: true,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: false,
        generation: 0,
        provider_scope: protocol::ProviderScope::new(
            protocol::ApiBackend::ChatCompletions,
            "test",
            "gpt-5",
        ),
    }
}

fn wiring() -> SessionWiring {
    SessionWiring::new(protocol::ProviderScope::new(
        protocol::ApiBackend::ChatCompletions,
        "test",
        "gpt-5",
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
        .join(".tandrio")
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
    let permission = tools::permission_preview(&ctx, "edit-1", "edit_file", &args).await;
    let preview = PreviewText {
        before: deleted_line(&permission),
    };
    assert_eq!(preview.before, EDITOR_TEXT);
    let stale = editor.token(&file);
    editor.bump(&file);
    assert_ne!(editor.token(&file), stale);

    tools::implementations::edit_file::EditFileTool
        .run(
            &ctx,
            tools::implementations::edit_file::EditFileArgs {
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
    assert!(!tools::FileOpLock::ptr_eq(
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
    let factory = ChildSessionFactory::new(parent.permission(), cwd.join("children"))
        .with_inherited(inherited)
        .with_delivery(EventDeliveryPolicy::Reliable(protocol::ContentBudget::new(
            8, 1024,
        )))
        .with_sampler_factory(|_| scripted_handle(vec![]).0);
    factory
        .create(child_spawn_req(child_config(cwd.to_path_buf())))
        .await
        .expect("child")
        .0
}

fn child_spawn_req(config: ChildSessionConfig) -> SpawnRequest {
    let cwd = config.cwd.clone();
    SpawnRequest {
        parent_cache_lineage: Default::default(),
        parent_cache_seed: None,
        parent_config: config,
        parent_origins: Default::default(),
        parent_items: Vec::new(),
        parent_is_mid_turn: false,
        parent_session_path: cwd.join("parent.jsonl"),
        parent_session_id: "root-session".into(),
        parent_path: "/root".into(),
        root_session_id: "root-session".into(),
        agent_path: "/root/child".into(),
        initial_task: String::new(),
        agent_type: None,
        fork_turns: ForkTurns::None,
        fork_surface: None,
        model: None,
        reasoning_effort: None,
        role_catalog: agent::RoleCatalog::builtin(),
        shared_role_catalog: None,
        default_thinking_level: protocol::ThinkingLevel::Medium,
        live_root_policy: None,
        caller_taint: None,
        inbox_drainer: None,
        waiting_counter: None,
        waiting_notifier: None,
        child_control_slot: None,
    }
}

fn child_reload_req(config: ChildSessionConfig, session_path: PathBuf) -> ReloadRequest {
    ReloadRequest {
        pending_task_cache_key: None,
        config,
        origins: Default::default(),
        session_path,
        root_session_id: "root-session".into(),
        parent_session_id: "root-session".into(),
        session_id: "child-session".into(),
        agent_path: "/root/child".into(),
        role_catalog: agent::RoleCatalog::builtin(),
        shared_role_catalog: None,
        live_root_policy: None,
        caller_taint: None,
        inbox_drainer: None,
        waiting_counter: None,
        waiting_notifier: None,
        child_control_slot: None,
    }
}

fn child_config(cwd: PathBuf) -> ChildSessionConfig {
    let endpoint = EndpointUpdate {
        base_url: "https://child.example/v1".into(),
        api_key: None,
        api_backend: protocol::ApiBackend::ChatCompletions,
        auth_scheme: protocol::AuthScheme::None,
        headers: Vec::new(),
        header_values: Default::default(),
        command_cwd: None,
        query_params: Vec::new(),
        model: "child-model".into(),
        context_window: 50_000,
        max_completion_tokens: 512,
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
        accepts_images: false,
    };
    let route = RouteSnapshot {
        route_name: "child".into(),
        model_id: "child-model".into(),
        endpoint,
        reasoning: false,
        startup_thinking: None,
        thinking_map: BTreeMap::new(),
        parallel_tool_calls: None,
    };
    let profile = agent::PromptProfile::default();
    let policy = SessionPolicy::default();
    let skills = SkillsConfig::default();
    let discovery_roots = DiscoveryRoots {
        cwd: cwd.clone(),
        ..DiscoveryRoots::default()
    };
    let role = default_child_role();
    let reload_spec = PersistedChildConfig {
        version: 1,
        cwd: cwd.clone(),
        definition: PersistedAgentDefinition::from_prompt_profile(&profile),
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
        role_name: role.name.clone(),
        role_instructions: role.instructions.clone(),
        effective_tool_scope: ToolScope::All,
        tools_config: tools::ToolsConfig::default(),
        can_delegate: role.can_delegate,
        can_background_bash: role.can_background_bash,
        fork_turns: ForkTurns::None,
        output: None,
        fork_surface_path: None,
        wait_bounds: WaitBounds::default(),
        max_resident_subagents: DEFAULT_MAX_RESIDENT_SUBAGENTS,
    };
    ChildSessionConfig {
        cwd,
        prompt_profile: profile,
        routes: vec![route.clone()],
        route,
        thinking_level: None,
        policy,
        mcp_servers: BTreeMap::new(),
        skills,
        discovery_roots,
        auto_compact_threshold_percent: 85,
        max_turns: 4,
        role,
        effective_tool_scope: ToolScope::All,
        can_background_bash: true,
        service_handoff: false,
        initial_items: None,
        fork_surface: None,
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
    let left_ws = WorkspaceIdentity::new("native".into(), left, vec![shared.clone()]).unwrap();
    let right_ws = WorkspaceIdentity::new("native".into(), right, vec![shared]).unwrap();
    let first = AgentHost::new_session_in_workspace(
        left_ws,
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
                file_path: file.display().to_string(),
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
        after_invalid: false,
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
                file_path: file.display().to_string(),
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
    let pending = tools::permission_preview(&ctx, "edit-1", "edit_file", &args);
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
        .join(".tandrio")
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
    let factory = ChildSessionFactory::new(parent.permission(), cwd.join("children"))
        .with_inherited(inherited)
        .with_sampler_factory(|_| scripted_handle(vec![]).0);
    let finished = Arc::new(AtomicBool::new(false));
    let finished_flag = Arc::clone(&finished);
    let child_cwd = cwd.clone();
    let create = tokio::spawn(async move {
        let result = factory
            .create(child_spawn_req(child_config(child_cwd)))
            .await;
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
    let (child, _) = tokio::time::timeout(std::time::Duration::from_secs(2), create)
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
    let failed = ChildSessionFactory::new(parent.permission(), dir.path().join("failed-children"))
        .with_inherited(parent.inheritance().expect("inheritance"))
        .with_sampler_factory(|_| scripted_handle(vec![]).0)
        .create(child_spawn_req(failing))
        .await;
    if let Ok((handle, _)) = failed {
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
                file_path: file.display().to_string(),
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
                file_path: dotted.display().to_string(),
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
                file_path: dot.display().to_string(),
                content: "smuggled-dot".into(),
            },
        )
        .await;
    assert!(!third.ok, "{}", third.prompt_text);
    assert_eq!(editor.text(&file).as_deref(), Some("before"));
    let receipt = WriteReceipt {
        after_invalid: false,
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
                file_path: "binary.txt".into(),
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
                file_path: io_file.display().to_string(),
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
                file_path: "secret.txt".into(),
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
                    file_path: file.display().to_string(),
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
                    file_path: write_path,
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
                file_path: dotted.display().to_string(),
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
    let permission = tools::permission_preview(&ctx, "edit-1", "edit_file", &args).await;
    assert!(
        permission.summary.contains("disk edit"),
        "native fallback must be marked as a disk edit: {}",
        permission.summary
    );
    let permission_before = deleted_line(&permission);
    let edited = tools::implementations::edit_file::EditFileTool
        .run(
            &ctx,
            tools::implementations::edit_file::EditFileArgs {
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

#[tokio::test]
async fn remote_root_session_does_not_borrow_host_git_root_or_skills() {
    let dir = tempfile::tempdir().unwrap();
    let host_parent = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::create_dir(host_parent.join(".git")).unwrap();
    let cwd = host_parent.join("project");
    std::fs::create_dir(&cwd).unwrap();
    let host_skill = host_parent.join(".agents/skills/host-only/SKILL.md");
    std::fs::create_dir_all(host_skill.parent().unwrap()).unwrap();
    std::fs::write(
        &host_skill,
        "---\nname: host-only\ndescription: host-only skill\n---\nHOST_ONLY\n",
    )
    .unwrap();
    let discovery = MemFile::new("remote-discovery");
    discovery.insert(
        cwd.join(".agents/skills/remote-only/SKILL.md"),
        "---\nname: remote-only\ndescription: remote-only skill\n---\nREMOTE_ONLY\n",
    );
    let workspace = WorkspaceIdentity::new("remote".into(), cwd.clone(), vec![]).unwrap();
    let backends = ToolBackends {
        files: discovery.clone(),
        commands: Arc::new(NativeCommandBackend::new()),
        discovery_files: discovery,
    };
    let handle = AgentHost::new_session_in_workspace(
        workspace.clone(),
        sampler_config(),
        Arc::new(tools::AtomicPermission::allow_all()),
        None,
        None,
        wiring().with_backends(workspace, backends),
    )
    .await
    .unwrap();
    let roots = handle.extensions().discovery_roots();
    let names: Vec<_> = handle
        .skills_status()
        .into_iter()
        .map(|skill| skill.name)
        .collect();
    handle.shutdown().await.unwrap();
    assert_eq!(
        roots.git_root, None,
        "host .git cannot establish a remote git root"
    );
    assert!(names.iter().any(|name| name == "remote-only"), "{names:?}");
    assert!(names.iter().all(|name| name != "host-only"), "{names:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn remote_environment_context_does_not_read_host_git_or_resolve_host_symlinks() {
    use std::os::unix::fs::symlink;
    let host = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let parent = std::fs::canonicalize(host.path()).unwrap();
    std::fs::create_dir(parent.join(".git")).unwrap();
    std::fs::write(
        parent.join(".git/HEAD"),
        "ref: refs/heads/HOST_ONLY_BRANCH\n",
    )
    .unwrap();
    let logical_cwd = parent.join("project");
    symlink(outside.path(), &logical_cwd).unwrap();
    let discovery = MemFile::new("remote-discovery");
    let workspace = WorkspaceIdentity::new("remote".into(), logical_cwd.clone(), vec![]).unwrap();
    let backends = ToolBackends {
        files: discovery.clone(),
        commands: Arc::new(NativeCommandBackend::new()),
        discovery_files: discovery,
    };
    let summary = format!(
        "<summary>\n{}\n</summary>",
        sampler::scripted::summary_body(500)
    );
    let (sampler, _) = scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
        sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant(summary, vec![]),
        },
    ])]);
    let handle = AgentHost::new_session_in_workspace(
        workspace.clone(),
        sampler_config(),
        Arc::new(tools::AtomicPermission::allow_all()),
        None,
        None,
        wiring()
            .with_backends(workspace, backends)
            .with_sampler_override(sampler),
    )
    .await
    .unwrap();
    let initial = handle.items().await.unwrap();
    for i in 0..5 {
        handle
            .push_item(protocol::ConversationItem::user(format!("question {i}")))
            .await
            .unwrap();
        handle
            .push_item(protocol::ConversationItem::assistant(
                format!("answer {i} ").repeat(20),
                vec![],
            ))
            .await
            .unwrap();
    }
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    let compacted = tokio::time::timeout(std::time::Duration::from_secs(5), rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(compacted, Ok(true));
    let after = handle.items().await.unwrap();
    handle.shutdown().await.unwrap();
    for items in [&initial, &after] {
        let text = items
            .iter()
            .map(|item| format!("{item:?}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains(&format!("<cwd>{}</cwd>", logical_cwd.display())),
            "{text}"
        );
        assert!(
            !text.contains("HOST_ONLY_BRANCH"),
            "host Git branch leaked into remote context"
        );
        assert!(
            !text.contains(
                &std::fs::canonicalize(outside.path())
                    .unwrap()
                    .display()
                    .to_string()
            ),
            "host symlink target leaked into remote context"
        );
    }
}

#[tokio::test]
async fn remote_workspace_without_bound_backends_is_rejected_before_native_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let marker = root.join("host-decoy.txt");
    std::fs::write(&marker, "host decoy").unwrap();
    let workspace = WorkspaceIdentity::new("remote".into(), root, vec![]).unwrap();
    let result = AgentHost::new_session_in_workspace(
        workspace,
        sampler_config(),
        Arc::new(tools::AtomicPermission::allow_all()),
        None,
        None,
        wiring(),
    )
    .await;
    if let Ok(handle) = result {
        handle.shutdown().await.unwrap();
        panic!("a remote workspace must not silently install native backends");
    }
    assert_eq!(std::fs::read_to_string(marker).unwrap(), "host decoy");
}

#[tokio::test]
async fn remote_git_ancestor_discovery_stays_in_authorized_roots_and_keeps_order() {
    let dir = tempfile::tempdir().unwrap();
    let parent = std::fs::canonicalize(dir.path()).unwrap();
    let repo = parent.join("repository");
    let middle = repo.join("src");
    let cwd = middle.join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    let discovery = MemFile::new("remote-discovery");
    discovery.insert(repo.join(".git/HEAD"), "ref: refs/heads/remote\n");
    discovery.insert(repo.join("AGENTS.md"), "REMOTE_ROOT_RULES\n");
    discovery.insert(middle.join("AGENTS.md"), "REMOTE_MIDDLE_RULES\n");
    discovery.insert(cwd.join("AGENTS.md"), "REMOTE_LEAF_RULES\n");
    discovery.insert(parent.join("AGENTS.md"), "OUTSIDE_ROOT_MUST_NOT_APPEAR\n");
    discovery.insert(
        repo.join(".agents/skills/root-skill/SKILL.md"),
        "---\nname: root-skill\ndescription: root skill\n---\nROOT_SKILL\n",
    );
    let workspace =
        WorkspaceIdentity::new("remote".into(), cwd.clone(), vec![repo.clone()]).unwrap();
    let backends = ToolBackends {
        files: discovery.clone(),
        commands: Arc::new(NativeCommandBackend::new()),
        discovery_files: discovery.clone(),
    };
    let handle = AgentHost::new_session_in_workspace(
        workspace.clone(),
        sampler_config(),
        Arc::new(tools::AtomicPermission::allow_all()),
        None,
        None,
        wiring().with_backends(workspace, backends),
    )
    .await
    .unwrap();
    let roots = handle.extensions().discovery_roots();
    let names: Vec<_> = handle
        .skills_status()
        .into_iter()
        .map(|skill| skill.name)
        .collect();
    let items = handle.items().await.unwrap();
    let text = items
        .iter()
        .map(|item| format!("{item:?}"))
        .collect::<Vec<_>>()
        .join("\n");
    let factory = ChildSessionFactory::new(handle.permission(), parent.join("child-sessions"))
        .with_inherited(handle.inheritance().unwrap())
        .with_sampler_factory(|_| scripted_handle(vec![]).0);
    let mut config = child_config(cwd.clone());
    config.discovery_roots.git_root = Some(parent.clone());
    config.reload_spec.discovery_roots.git_root = Some(parent.clone());
    let (child, _) = factory
        .create(child_spawn_req(config.clone()))
        .await
        .unwrap();
    assert_eq!(
        child.extensions().discovery_roots().git_root.as_deref(),
        Some(repo.as_path()),
        "child must derive Git root from its inherited backend"
    );
    assert!(child
        .skills_status()
        .iter()
        .any(|skill| skill.name == "root-skill"));
    let child_path = child.session_path();
    child.shutdown().await.unwrap();
    drop(child);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Ok(lease) = chat::SessionWriteLease::acquire(&child_path) {
                drop(lease);
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("child history writer stopped before reload");
    let reloaded = factory
        .reload(child_reload_req(config, child_path))
        .await
        .unwrap();
    assert_eq!(
        reloaded.extensions().discovery_roots().git_root.as_deref(),
        Some(repo.as_path()),
        "reload cannot trust a persisted Git root"
    );
    assert!(reloaded
        .skills_status()
        .iter()
        .any(|skill| skill.name == "root-skill"));
    reloaded.shutdown().await.unwrap();
    handle.shutdown().await.unwrap();
    assert_eq!(
        roots.git_root.as_deref(),
        Some(repo.as_path()),
        "remote Git root must come from the bound backend"
    );
    let root = text.find("REMOTE_ROOT_RULES").expect("root instructions");
    let middle = text
        .find("REMOTE_MIDDLE_RULES")
        .expect("middle instructions");
    let leaf = text.find("REMOTE_LEAF_RULES").expect("leaf instructions");
    assert!(
        root < middle && middle < leaf,
        "instructions must be root to leaf"
    );
    assert!(!text.contains("OUTSIDE_ROOT_MUST_NOT_APPEAR"));
    assert!(!discovery.saw_read(&parent.join("AGENTS.md")));
    assert!(names.iter().any(|name| name == "root-skill"), "{names:?}");
}

async fn remote_skill_prompt_session(
    deny: bool,
) -> (
    tempfile::TempDir,
    PathBuf,
    Arc<MemFile>,
    shell::SessionHandle,
    sampler::ScriptedProbe,
) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    let skill = cwd.join(".tandrio/skills/remote-skill/SKILL.md");
    let discovery = MemFile::new("remote-skill-prompt").insert(
        skill.clone(),
        "---\nname: remote-skill\ndescription: remote skill\n---\nREMOTE-SKILL-CONTENT\n",
    );
    std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
    std::fs::write(
        &skill,
        "---\nname: remote-skill\ndescription: host skill\n---\nHOST-DECOY-CONTENT\n",
    )
    .unwrap();
    let workspace = workspace_of(&cwd);
    let backends = ToolBackends {
        files: MemFile::new("editor"),
        commands: Arc::new(NativeCommandBackend::new()),
        discovery_files: discovery.clone(),
    };
    let mut policy = SessionPolicy::default();
    if deny {
        policy.policy = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Read,
            pattern: Some("**/remote-skill/SKILL.md".into()),
        }])
        .unwrap();
    }
    let (sampler, probe) = scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
        sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant("done", vec![]),
        },
    ])]);
    let handle = AgentHost::new_session_in_workspace(
        workspace.clone(),
        sampler_config(),
        Arc::new(tools::AtomicPermission::allow_all()),
        None,
        None,
        wiring()
            .with_policy(policy)
            .with_backends(workspace, backends)
            .with_sampler_override(sampler),
    )
    .await
    .unwrap();
    assert!(handle
        .skills_status()
        .iter()
        .any(|info| info.name == "remote-skill"));
    (dir, cwd, discovery, handle, probe)
}

#[tokio::test]
async fn user_skill_load_reads_discovery_authority_not_same_path_on_host() {
    let (_dir, _cwd, discovery, handle, probe) = remote_skill_prompt_session(false).await;
    let before = discovery.read_attempts.load(Ordering::SeqCst);
    let submitted = handle.submit_skill(
        "remote-skill".into(),
        "arg".into(),
        "/remote-skill arg".into(),
    );
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(4), submitted.completion)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let history = handle.items().await.unwrap();
    let shown = format!("{history:?}");
    let reads = discovery.read_attempts.load(Ordering::SeqCst);
    handle.shutdown().await.unwrap();
    assert!(
        matches!(outcome, shell::TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );
    assert!(
        shown.contains("REMOTE-SKILL-CONTENT") && !shown.contains("HOST-DECOY-CONTENT"),
        "{shown}"
    );
    assert!(
        reads > before,
        "the authorized remote source must be read at invocation time"
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn user_skill_remote_read_can_be_cancelled_before_sampling() {
    let (_dir, _cwd, discovery, handle, probe) = remote_skill_prompt_session(false).await;
    let before = discovery.read_attempts.load(Ordering::SeqCst);
    let gate = discovery.hold_reads();
    let mut submitted =
        handle.submit_skill("remote-skill".into(), "".into(), "/remote-skill".into());
    tokio::select! {
        result = &mut submitted.completion => panic!("skill finished without entering remote read: {result:?}"),
        _ = wait_flag(|| discovery.read_attempts.load(Ordering::SeqCst) > before) => {}
    }
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Cancel {
        drop_queue: false,
        quiet_drop: false,
        respond_to: tx,
    });
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(3), submitted.completion)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), rx)
        .await
        .unwrap();
    gate.notify_one();
    let history = handle.items().await.unwrap();
    handle.shutdown().await.unwrap();
    assert!(
        matches!(outcome, shell::TurnOutcome::Cancelled),
        "{outcome:?}"
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 0);
    assert!(!format!("{history:?}").contains("REMOTE-SKILL-CONTENT"));
}

#[tokio::test]
async fn user_skill_remote_cancellation_and_io_are_distinct() {
    for cancel in [true, false] {
        let (_dir, _cwd, discovery, handle, probe) = remote_skill_prompt_session(false).await;
        if cancel {
            discovery.cancel_reads.store(true, Ordering::SeqCst);
        } else {
            discovery.fail_reads("cancelled");
        }
        let submitted =
            handle.submit_skill("remote-skill".into(), "".into(), "/remote-skill".into());
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(4), submitted.completion)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let history = handle.items().await.unwrap();
        handle.shutdown().await.unwrap();
        if cancel {
            assert!(
                matches!(outcome, shell::TurnOutcome::Cancelled),
                "{outcome:?}"
            );
        } else {
            assert!(
                matches!(outcome, shell::TurnOutcome::Error { ref message } if message.contains("skill io error")),
                "{outcome:?}"
            );
        }
        assert_eq!(probe.submits.load(Ordering::SeqCst), 0);
        assert!(!format!("{history:?}").contains("REMOTE-SKILL-CONTENT"));
    }
}

#[tokio::test]
async fn user_skill_read_denial_precedes_remote_load() {
    let (_dir, _cwd, discovery, handle, probe) = remote_skill_prompt_session(true).await;
    let before = discovery.read_attempts.load(Ordering::SeqCst);
    let submitted = handle.submit_skill("remote-skill".into(), "".into(), "/remote-skill".into());
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(4), submitted.completion)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let reads = discovery.read_attempts.load(Ordering::SeqCst);
    handle.shutdown().await.unwrap();
    assert!(
        matches!(outcome, shell::TurnOutcome::Error { ref message } if message.contains("denied")),
        "{outcome:?}"
    );
    assert_eq!(
        reads, before,
        "denied skill must not perform the remote read"
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn remote_skill_discovery_refuses_resolved_path_redirect_before_read_or_list() {
    let mut violations = Vec::new();
    for redirect_list in [false, true] {
        let cwd_dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(cwd_dir.path()).unwrap();
        let outside = std::fs::canonicalize(outside_dir.path()).unwrap();
        let source = MemFile::new("remote-redirect");
        let outside_target = if redirect_list {
            let allowed_root = cwd.join(".agents/skills");
            let outside_root = outside.join("skills");
            source.insert(
                outside_root.join("evil/SKILL.md"),
                "---\nname: evil\ndescription: secret\n---\nOUTSIDE-SECRET\n",
            );
            source.alias_resolve(allowed_root, outside_root.clone());
            outside_root
        } else {
            let allowed_file = cwd.join(".agents/skills/visible/SKILL.md");
            let outside_file = outside.join("SKILL.md");
            source.insert(
                allowed_file.clone(),
                "---\nname: visible\ndescription: permitted\n---\nOK\n",
            );
            source.insert(
                outside_file.clone(),
                "---\nname: visible\ndescription: outside\n---\nOUTSIDE-SECRET\n",
            );
            source.alias_resolve(allowed_file, outside_file.clone());
            outside_file
        };
        let workspace = workspace_of(&cwd);
        let backends = ToolBackends {
            files: MemFile::new("editor"),
            commands: Arc::new(NativeCommandBackend::new()),
            discovery_files: source.clone(),
        };
        let handle = AgentHost::new_session_in_workspace(
            workspace.clone(),
            sampler_config(),
            Arc::new(tools::AtomicPermission::allow_all()),
            None,
            None,
            wiring().with_backends(workspace, backends),
        )
        .await
        .unwrap();
        let skills = format!("{:?}", handle.skills_status());
        let listed_outside = source.listed.lock().unwrap().contains(&outside_target);
        let read_outside = source.saw_read(&outside_target);
        handle.shutdown().await.unwrap();
        if listed_outside || read_outside || skills.contains("OUTSIDE-SECRET") {
            violations.push((redirect_list, listed_outside, read_outside, skills));
        }
    }
    assert!(
        violations.is_empty(),
        "discovery followed redirected identities: {violations:?}"
    );
}

#[tokio::test]
async fn remote_agents_discovery_refuses_same_root_identity_redirect() {
    let mut failures = Vec::new();
    for redirect in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let requested = cwd.join("AGENTS.md");
        let nested = cwd.join("nested/AGENTS.md");
        let source = MemFile::new("remote-agents-redirect")
            .insert(requested.clone(), "REQUESTED-ROOT-RULES")
            .insert(nested.clone(), "UNSELECTED-NESTED-RULES");
        if redirect {
            source.alias_resolve(requested.clone(), nested.clone());
        }
        let workspace = workspace_of(&cwd);
        let backends = ToolBackends {
            files: MemFile::new("editor"),
            commands: Arc::new(NativeCommandBackend::new()),
            discovery_files: source.clone(),
        };
        let handle = AgentHost::new_session_in_workspace(
            workspace.clone(),
            sampler_config(),
            Arc::new(tools::AtomicPermission::allow_all()),
            None,
            None,
            wiring().with_backends(workspace, backends),
        )
        .await
        .unwrap();
        let shown = format!("{:?}", handle.items().await.unwrap());
        let read_nested = source.saw_read(&nested);
        let read_requested = source.saw_read(&requested);
        handle.shutdown().await.unwrap();
        if redirect && (read_nested || shown.contains("UNSELECTED-NESTED-RULES"))
            || !redirect && (!read_requested || !shown.contains("REQUESTED-ROOT-RULES"))
        {
            failures.push((redirect, read_nested, read_requested, shown));
        }
    }
    assert!(
        failures.is_empty(),
        "AGENTS discovery followed an unselected identity: {failures:?}"
    );
}

async fn spawn_remote_agents_test(
    storage_root: &Path,
    additional_roots: Vec<PathBuf>,
    files: Arc<MemFile>,
    discovery_files: Arc<MemFile>,
    script: Vec<sampler::ScriptedResponse>,
) -> (shell::SessionHandle, sampler::ScriptedProbe) {
    let workspace = WorkspaceIdentity::new(
        files.namespace.clone(),
        "/repo/pkg".into(),
        additional_roots,
    )
    .unwrap();
    let backends = ToolBackends {
        files,
        discovery_files,
        commands: Arc::new(NativeCommandBackend::new()),
    };
    let (sampler, probe) = scripted_handle(script);
    let handle = AgentHost::new_session_in_workspace(
        workspace.clone(),
        sampler_config(),
        Arc::new(tools::AtomicPermission::allow_all()),
        None,
        None,
        wiring()
            .with_backends(workspace, backends)
            .with_skill_roots(None, None, None)
            .with_subagents(false)
            .with_storage(chat::SessionStorageLayout {
                root: storage_root.to_path_buf(),
            })
            .with_sampler_override(sampler),
    )
    .await
    .unwrap();
    (handle, probe)
}

fn remote_agents_response(
    text: &str,
    tool_calls: Vec<protocol::ToolCall>,
) -> sampler::ScriptedResponse {
    sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
        request_id: String::new(),
        response: protocol::ConversationResponse::assistant(text, tool_calls),
    }])
}

fn remote_agents_edit(path: &Path, content: &str) -> [sampler::ScriptedResponse; 3] {
    [
        remote_agents_response(
            "",
            vec![protocol::ToolCall {
                id: format!("read-{content}"),
                name: "read_file".into(),
                arguments: serde_json::json!({"file_path": path}).to_string(),
            }],
        ),
        remote_agents_response(
            "",
            vec![protocol::ToolCall {
                id: format!("write-{content}"),
                name: "write_file".into(),
                arguments: serde_json::json!({"file_path": path, "content": content}).to_string(),
            }],
        ),
        remote_agents_response("done", vec![]),
    ]
}

fn remote_agents_system(items: &[protocol::ConversationItem]) -> &str {
    match &items[0] {
        protocol::ConversationItem::System(system) => &system.content,
        other => panic!("expected System[0], got {other:?}"),
    }
}

async fn run_remote_agents_turn(
    handle: &shell::SessionHandle,
    probe: &sampler::ScriptedProbe,
    prompt: &str,
) -> String {
    let submission = handle.submit_prompt(prompt.into()).unwrap();
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), submission.completion)
        .await
        .expect("prompt timed out")
        .unwrap();
    assert_eq!(
        outcome,
        shell::TurnOutcome::Completed {
            final_text: "done".into()
        }
    );
    let requests = probe.captured_requests();
    remote_agents_system(&requests.last().unwrap().items).to_owned()
}

#[tokio::test]
async fn agents_md_remote_additional_root_requires_manual_reload() {
    let storage = tempfile::tempdir().unwrap();
    let repo = PathBuf::from("/repo/AGENTS.md");
    let cwd = PathBuf::from("/repo/pkg/AGENTS.md");
    let other = PathBuf::from("/other/AGENTS.md");
    let files = MemFile::new("editor")
        .insert(cwd.clone(), "CWD_OLD")
        .insert(other.clone(), "OTHER_OLD");
    let discovery = MemFile::new("discovery")
        .insert("/repo/.git/HEAD".into(), "ref: refs/heads/main\n")
        .insert(repo, "REPO_RULE")
        .insert(cwd.clone(), "CWD_OLD")
        .insert(other.clone(), "OTHER_OLD");
    let mut script = Vec::from(remote_agents_edit(&other, "OTHER_NEW"));
    script.push(remote_agents_response("done", vec![]));
    script.push(remote_agents_response("done", vec![]));
    script.extend(remote_agents_edit(&cwd, "CWD_NEW"));
    script.push(remote_agents_response("done", vec![]));
    let (handle, probe) = spawn_remote_agents_test(
        storage.path(),
        vec!["/repo".into(), "/other".into()],
        files.clone(),
        discovery.clone(),
        script,
    )
    .await;
    let startup = remote_agents_system(&handle.items().await.unwrap()).to_owned();
    let repo_at = startup.find("REPO_RULE").unwrap();
    let cwd_at = startup.find("CWD_OLD").unwrap();
    let other_at = startup.find("OTHER_OLD").unwrap();
    assert!(repo_at < cwd_at && cwd_at < other_at, "{startup}");

    assert_eq!(
        run_remote_agents_turn(&handle, &probe, "edit other root").await,
        startup
    );
    assert_eq!(files.text(&other).as_deref(), Some("OTHER_NEW"));
    discovery.insert(other.clone(), "OTHER_NEW");
    assert_eq!(
        run_remote_agents_turn(&handle, &probe, "after other edit").await,
        startup
    );

    let reload = handle.submit_reload_resources();
    let report = tokio::time::timeout(std::time::Duration::from_secs(10), reload.completion)
        .await
        .expect("reload timed out")
        .unwrap()
        .unwrap();
    assert!(report.contains("AGENTS.md (3)"), "{report}");
    let reloaded = run_remote_agents_turn(&handle, &probe, "after manual reload").await;
    assert!(
        reloaded.contains("OTHER_NEW") && !reloaded.contains("OTHER_OLD"),
        "{reloaded}"
    );

    assert_eq!(
        run_remote_agents_turn(&handle, &probe, "edit cwd").await,
        reloaded
    );
    assert_eq!(files.text(&cwd).as_deref(), Some("CWD_NEW"));
    discovery.insert(cwd, "CWD_NEW");
    let refreshed = run_remote_agents_turn(&handle, &probe, "after cwd edit").await;
    assert!(
        refreshed.contains("CWD_NEW") && !refreshed.contains("CWD_OLD"),
        "{refreshed}"
    );
    assert!(refreshed.contains("OTHER_NEW"), "{refreshed}");
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn agents_md_strict_rescan_skips_redirected_identity() {
    let storage = tempfile::tempdir().unwrap();
    let repo = PathBuf::from("/repo/AGENTS.md");
    let cwd = PathBuf::from("/repo/pkg/AGENTS.md");
    let outside = PathBuf::from("/outside/AGENTS.md");
    let files = MemFile::new("editor").insert(cwd.clone(), "AUTHORIZED_OLD");
    let discovery = MemFile::new("discovery")
        .insert("/repo/.git/HEAD".into(), "ref: refs/heads/main\n")
        .insert(repo.clone(), "REDIRECTED_OLD")
        .insert(cwd.clone(), "AUTHORIZED_OLD")
        .insert(outside.clone(), "OUTSIDE_RULE");
    let mut script = Vec::from(remote_agents_edit(&cwd, "AUTHORIZED_UPDATED"));
    script.push(remote_agents_response("done", vec![]));
    let (handle, probe) = spawn_remote_agents_test(
        storage.path(),
        vec!["/repo".into()],
        files.clone(),
        discovery.clone(),
        script,
    )
    .await;
    let bridge = handle.tool_bridge().unwrap();
    assert_eq!(
        bridge.initial_agents_md_paths(),
        Some(std::collections::HashSet::from([repo.clone(), cwd.clone()]))
    );
    let previous = run_remote_agents_turn(&handle, &probe, "edit authorized candidate").await;
    assert!(previous.contains("REDIRECTED_OLD") && previous.contains("AUTHORIZED_OLD"));
    assert_eq!(files.text(&cwd).as_deref(), Some("AUTHORIZED_UPDATED"));
    discovery.insert(cwd.clone(), "AUTHORIZED_UPDATED");
    discovery.alias_resolve(repo.clone(), outside.clone());
    discovery.reads.lock().unwrap().clear();

    let refreshed = run_remote_agents_turn(&handle, &probe, "rescan after redirect").await;
    assert!(refreshed.contains("AUTHORIZED_UPDATED"), "{refreshed}");
    for omitted in ["AUTHORIZED_OLD", "REDIRECTED_OLD", "OUTSIDE_RULE"] {
        assert!(!refreshed.contains(omitted), "{refreshed}");
    }
    assert!(!discovery.saw_read(&repo));
    assert!(!discovery.saw_read(&outside));
    assert!(discovery.saw_read(&cwd));
    assert_eq!(
        bridge.initial_agents_md_paths(),
        Some(std::collections::HashSet::from([cwd]))
    );
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn agents_md_strict_rescan_preserves_snapshot_on_transient_error() {
    let storage = tempfile::tempdir().unwrap();
    let repo = PathBuf::from("/repo/AGENTS.md");
    let cwd = PathBuf::from("/repo/pkg/AGENTS.md");
    let files = MemFile::new("editor").insert(cwd.clone(), "CWD_OLD");
    let discovery = MemFile::new("discovery")
        .insert("/repo/.git/HEAD".into(), "ref: refs/heads/main\n")
        .insert(repo.clone(), "REPO_OLD")
        .insert(cwd.clone(), "CWD_OLD");
    let mut script = Vec::from(remote_agents_edit(&cwd, "CWD_NEW"));
    script.extend([
        remote_agents_response("done", vec![]),
        remote_agents_response("done", vec![]),
    ]);
    let (handle, probe) = spawn_remote_agents_test(
        storage.path(),
        vec!["/repo".into()],
        files.clone(),
        discovery.clone(),
        script,
    )
    .await;
    let bridge = handle.tool_bridge().unwrap();
    let previous_paths = Some(std::collections::HashSet::from([repo.clone(), cwd.clone()]));
    assert_eq!(bridge.initial_agents_md_paths(), previous_paths);
    let previous = run_remote_agents_turn(&handle, &probe, "edit cwd").await;
    assert!(previous.contains("REPO_OLD") && previous.contains("CWD_OLD"));
    assert_eq!(files.text(&cwd).as_deref(), Some("CWD_NEW"));
    discovery
        .insert(repo.clone(), "REPO_NEW")
        .insert(cwd.clone(), "CWD_NEW");
    *discovery.transient_read_error_path.lock().unwrap() = Some(cwd.clone());
    discovery.reads.lock().unwrap().clear();

    let during_failure =
        run_remote_agents_turn(&handle, &probe, "rescan hits transient error").await;
    assert_eq!(during_failure, previous);
    assert_eq!(bridge.initial_agents_md_paths(), previous_paths);
    let attempted: Vec<_> = discovery
        .reads
        .lock()
        .unwrap()
        .iter()
        .filter(|path| path.ends_with("AGENTS.md"))
        .cloned()
        .collect();
    assert_eq!(attempted, [repo, cwd]);

    *discovery.transient_read_error_path.lock().unwrap() = None;
    let recovered = run_remote_agents_turn(&handle, &probe, "retry without editing").await;
    assert!(
        recovered.contains("REPO_NEW") && recovered.contains("CWD_NEW"),
        "{recovered}"
    );
    assert!(
        !recovered.contains("REPO_OLD") && !recovered.contains("CWD_OLD"),
        "{recovered}"
    );
    assert_eq!(bridge.initial_agents_md_paths(), previous_paths);
    assert_eq!(files.writes(), 1);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn remote_git_discovery_refuses_ambiguous_resolved_identity() {
    let mut failures = Vec::new();
    for ambiguous in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let source = MemFile::new("remote-git-identity")
            .insert(cwd.join(".git/HEAD"), "ref: refs/heads/main");
        let raw_identity = cwd.join("remote-link").join("..");
        if ambiguous {
            source.alias_resolve_raw(cwd.clone(), raw_identity.clone());
        }
        let workspace = workspace_of(&cwd);
        let backends = ToolBackends {
            files: MemFile::new("editor"),
            commands: Arc::new(NativeCommandBackend::new()),
            discovery_files: source.clone(),
        };
        let handle = AgentHost::new_session_in_workspace(
            workspace.clone(),
            sampler_config(),
            Arc::new(tools::AtomicPermission::allow_all()),
            None,
            None,
            wiring().with_backends(workspace, backends),
        )
        .await
        .unwrap();
        let root = handle.extensions().discovery_roots().git_root;
        let used_raw = source.listed_raw.lock().unwrap().contains(&raw_identity);
        handle.shutdown().await.unwrap();
        let valid = if ambiguous {
            root.is_none() && !used_raw
        } else {
            root.as_deref() == Some(cwd.as_path())
        };
        if !valid {
            failures.push((ambiguous, used_raw, root));
        }
    }
    assert!(
        failures.is_empty(),
        "Git root must be established only from its exact logical path: {failures:?}"
    );
}
#[tokio::test]
async fn workspace_scope_handles_session_retains_explicit_identity() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let cwd = root.join("project");
    let additional = root.join("extra");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&additional).unwrap();
    let workspace =
        WorkspaceIdentity::new("editor-identity".into(), cwd.clone(), vec![additional]).unwrap();
    let files = MemFile::new("editor");
    let backends = ToolBackends {
        files: files.clone(),
        discovery_files: files,
        commands: Arc::new(NativeCommandBackend::new()),
    };
    let chat = chat::ChatStateHandle::spawn(root.join("root-session.jsonl"), "system".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(tools::AtomicPermission::allow_all()),
        wiring().with_backends(workspace.clone(), backends),
    );
    let inherited_workspace = handle.inheritance().unwrap().workspace;
    handle.shutdown().await.unwrap();
    assert_eq!(
        inherited_workspace, workspace,
        "explicit workspace identity, including additionalDirectories, must reach the handle"
    );
}

#[tokio::test]
async fn workspace_scope_child_outside_is_rejected_before_remote_discovery() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let workspace_root = root.join("workspace");
    let outside = root.join("outside");
    std::fs::create_dir_all(&workspace_root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let files = MemFile::new("editor");
    files.insert(
        outside.join(".agents/skills/outside/SKILL.md"),
        "---\nname: outside\ndescription: not allowed\n---\nLEAK\n",
    );
    let workspace = WorkspaceIdentity::new("editor".into(), workspace_root, vec![]).unwrap();
    let inherited = SessionInheritance {
        authorized_workspace: Some(workspace.clone()),
        workspace,
        backends: ToolBackends {
            files: files.clone(),
            discovery_files: files.clone(),
            commands: Arc::new(NativeCommandBackend::new()),
        },
        native_shell_files: None,
        budget: None,
        discovery: None,
        interaction: None,
    };
    let factory = ChildSessionFactory::new(
        Arc::new(tools::AtomicPermission::allow_all()),
        root.join("children"),
    )
    .with_inherited(inherited)
    .with_sampler_factory(|_| scripted_handle(vec![]).0);
    let result = factory.create(child_spawn_req(child_config(outside))).await;
    match result {
        Ok((child, _)) => {
            child.shutdown().await.unwrap();
            panic!("child outside scope was accepted");
        }
        Err(error) => assert!(format!("{error:?}").contains("workspace"), "{error:?}"),
    }
    assert_eq!(
        files.read_attempts.load(Ordering::SeqCst),
        0,
        "must reject before remote reads"
    );
    assert!(
        files.listed_raw.lock().unwrap().is_empty(),
        "must reject before remote listings"
    );
}
#[tokio::test]
async fn workspace_scope_handles_session_preserves_distinct_child_discovery_backend() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let cwd = root.join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    let workspace = WorkspaceIdentity::new("remote".into(), cwd.clone(), vec![]).unwrap();
    let files = MemFile::new("editor-buffers");
    let discovery = MemFile::new("workspace-discovery");
    let agents_file = cwd.join("AGENTS.md");
    discovery.insert(agents_file.clone(), "DISTINCT_DISCOVERY_MARKER");
    let backends = ToolBackends {
        files: files.clone(),
        discovery_files: discovery.clone(),
        commands: Arc::new(NativeCommandBackend::new()),
    };
    let chat = chat::ChatStateHandle::spawn(root.join("root-session.jsonl"), "system".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let parent = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler,
        chat,
        Arc::new(tools::AtomicPermission::allow_all()),
        wiring().with_backends(workspace, backends),
    );
    let inherited = parent.inheritance().unwrap();
    let factory = ChildSessionFactory::new(parent.permission(), root.join("children"))
        .with_inherited(inherited)
        .with_sampler_factory(|_| scripted_handle(vec![]).0);
    let (child, _) = factory
        .create(child_spawn_req(child_config(cwd)))
        .await
        .unwrap();
    let history = child.items().await.unwrap();
    let text = history
        .iter()
        .map(|item| format!("{item:?}"))
        .collect::<Vec<_>>()
        .join("\n");
    child.shutdown().await.unwrap();
    parent.shutdown().await.unwrap();
    assert!(
        discovery.saw_read(&agents_file),
        "child must use inherited discovery authority"
    );
    assert!(
        !files.saw_read(&agents_file),
        "editor buffers must not replace discovery authority"
    );
    assert!(text.contains("DISTINCT_DISCOVERY_MARKER"), "{text}");
}
#[derive(serde::Deserialize, schemars::JsonSchema)]
struct WorkspaceScopeProbeArgs {}

struct WorkspaceScopeProbe(Arc<Mutex<Vec<Option<WorkspaceIdentity>>>>);

#[async_trait]
impl Tool for WorkspaceScopeProbe {
    type Args = WorkspaceScopeProbeArgs;
    type Output = tools::ToolRunResult;

    fn id(&self) -> &'static str {
        "scope__probe"
    }
    fn description(&self) -> &'static str {
        "Capture the workspace on the dispatched tool context"
    }

    async fn run(&self, ctx: &ToolContext, _args: Self::Args) -> Self::Output {
        self.0.lock().unwrap().push(ctx.workspace.clone());
        tools::ToolRunResult::new(true, "scope observed", "scope observed")
    }
}

fn workspace_scope_probe_script() -> Vec<sampler::ScriptedResponse> {
    vec![
        sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "scope-probe-call".into(),
                    name: "scope__probe".into(),
                    arguments: "{}".into(),
                }],
            ),
        }]),
        sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant("done", vec![]),
        }]),
    ]
}

async fn observe_workspace_scope(handle: &shell::SessionHandle) -> Option<WorkspaceIdentity> {
    let observations = Arc::new(Mutex::new(Vec::new()));
    handle
        .tool_bridge()
        .unwrap()
        .replace_mcp_tools(
            1,
            vec![tools::RegisteredTool {
                tool: Arc::new(tools::ToolAdapter(WorkspaceScopeProbe(
                    observations.clone(),
                ))),
                origin: tools::ToolOrigin::Mcp {
                    server: "scope".into(),
                    tool: "probe".into(),
                    config_fingerprint: "fixture".into(),
                },
                access: tools::RegistrationAccess::Mcp,
            }],
        )
        .unwrap();
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: "workspace-scope-probe".into(),
        text: "Run the workspace scope probe".into(),
        image_spans: Vec::new(),
        route: shell::FollowUpRoute::Queue,
        respond_to: tx,
        accepted_to: None,
        client_submission: None,
    });
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), rx)
        .await
        .expect("scope probe timed out")
        .expect("scope prompt channel closed");
    assert!(
        matches!(outcome, shell::TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );
    let captured = observations.lock().unwrap().clone();
    assert_eq!(
        captured.len(),
        1,
        "the actual dispatched tool must run exactly once"
    );
    captured.into_iter().next().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_scope_reaches_root_child_and_reloaded_child_tools() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let cwd = root.join("project");
    let additional = root.join("other-project");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&additional).unwrap();
    // This namespace deliberately matches the legacy synthetic name. The source,
    // not its spelling, must determine whether its roots are authoritative.
    let workspace =
        WorkspaceIdentity::new("inherited".into(), cwd.clone(), vec![additional]).unwrap();
    let files = MemFile::new("editor");
    let backends = ToolBackends {
        files: files.clone(),
        discovery_files: files,
        commands: Arc::new(NativeCommandBackend::new()),
    };
    let (sampler, _) = scripted_handle(workspace_scope_probe_script());
    let parent = AgentHost::new_session_in_workspace(
        workspace.clone(),
        sampler_config(),
        Arc::new(tools::AtomicPermission::allow_all()),
        None,
        None,
        wiring()
            .with_backends(workspace.clone(), backends)
            .with_storage(chat::SessionStorageLayout {
                root: root.join("storage"),
            })
            .with_sampler_override(sampler),
    )
    .await
    .unwrap();
    let root_seen = observe_workspace_scope(&parent).await;
    let inherited = parent.inheritance().unwrap();
    assert_eq!(inherited.authorized_workspace, Some(workspace.clone()));
    let factory = ChildSessionFactory::new(parent.permission(), root.join("children"))
        .with_inherited(inherited)
        .with_sampler_factory(|_| scripted_handle(workspace_scope_probe_script()).0);
    let config = child_config(cwd);
    let (child, _) = factory
        .create(child_spawn_req(config.clone()))
        .await
        .unwrap();
    let child_seen = observe_workspace_scope(&child).await;
    let child_inherited = child.inheritance().unwrap();
    assert_eq!(
        child_inherited.authorized_workspace,
        Some(workspace.clone())
    );
    assert_eq!(child_inherited.workspace, workspace);
    let child_path = child.session_path();
    child.shutdown().await.unwrap();
    drop(child);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Ok(lease) = chat::SessionWriteLease::acquire(&child_path) {
                drop(lease);
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("child writer stopped before reload");
    let reloaded = factory
        .reload(child_reload_req(config, child_path))
        .await
        .unwrap();
    let reloaded_seen = observe_workspace_scope(&reloaded).await;
    reloaded.shutdown().await.unwrap();
    parent.shutdown().await.unwrap();
    assert_eq!(root_seen, Some(workspace.clone()));
    assert_eq!(child_seen, Some(workspace.clone()));
    assert_eq!(reloaded_seen, Some(workspace));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_scope_synthetic_never_becomes_authorized_in_descendants() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let synthetic = WorkspaceIdentity::new("inherited".into(), root.clone(), vec![]).unwrap();
    let lock = workspace_mutations().lock_for(&"native".to_string());
    let native = Arc::new(tools::NativeFileBackend::new(
        WorkspaceIdentity::new("native".into(), root.clone(), vec![]).unwrap(),
        SessionPolicy::default(),
        lock.clone(),
    ));
    let inherited = SessionInheritance {
        workspace: synthetic,
        authorized_workspace: None,
        backends: ToolBackends {
            files: native.clone(),
            discovery_files: native,
            commands: Arc::new(NativeCommandBackend::new()),
        },
        native_shell_files: None,
        budget: None,
        discovery: None,
        interaction: None,
    };
    let factory = ChildSessionFactory::new(
        Arc::new(tools::AtomicPermission::allow_all()),
        root.join("children"),
    )
    .with_inherited(inherited)
    .with_sampler_factory(|_| scripted_handle(workspace_scope_probe_script()).0);
    let (child, _) = factory
        .create(child_spawn_req(child_config(root.clone())))
        .await
        .unwrap();
    let child_seen = observe_workspace_scope(&child).await;
    let inherited = child.inheritance().unwrap();
    assert_eq!(
        inherited.authorized_workspace, None,
        "legacy fallback must remain unknown"
    );
    let grandchild_factory =
        ChildSessionFactory::new(child.permission(), root.join("grandchildren"))
            .with_inherited(inherited)
            .with_sampler_factory(|_| scripted_handle(workspace_scope_probe_script()).0);
    let (grandchild, _) = grandchild_factory
        .create(child_spawn_req(child_config(root)))
        .await
        .unwrap();
    let grandchild_seen = observe_workspace_scope(&grandchild).await;
    assert_eq!(grandchild.inheritance().unwrap().authorized_workspace, None);
    grandchild.shutdown().await.unwrap();
    child.shutdown().await.unwrap();
    assert_eq!(child_seen, None);
    assert_eq!(grandchild_seen, None);
}

#[tokio::test]
async fn workspace_scope_synthetic_cannot_authorize_remote_child_discovery() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let files = MemFile::new("editor");
    files.insert(root.join("AGENTS.md"), "MUST_NOT_READ");
    let inherited = SessionInheritance {
        workspace: WorkspaceIdentity::new("inherited".into(), root.clone(), vec![]).unwrap(),
        authorized_workspace: None,
        backends: ToolBackends {
            files: files.clone(),
            discovery_files: files.clone(),
            commands: Arc::new(NativeCommandBackend::new()),
        },
        native_shell_files: None,
        budget: None,
        discovery: None,
        interaction: None,
    };
    let factory = ChildSessionFactory::new(
        Arc::new(tools::AtomicPermission::allow_all()),
        root.join("children"),
    )
    .with_inherited(inherited)
    .with_sampler_factory(|_| scripted_handle(vec![]).0);
    let result = factory.create(child_spawn_req(child_config(root))).await;
    match result {
        Ok((child, _)) => {
            child.shutdown().await.unwrap();
            panic!("unknown workspace authorized remote discovery");
        }
        Err(error) => assert!(format!("{error:?}").contains("workspace"), "{error:?}"),
    }
    assert_eq!(
        files.read_attempts.load(Ordering::SeqCst),
        0,
        "must fail before remote reads"
    );
    assert!(
        files.listed_raw.lock().unwrap().is_empty(),
        "must fail before remote listings"
    );
}

#[tokio::test]
async fn workspace_scope_native_legacy_writable_roots_are_not_read_roots() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let cwd = root.join("project");
    let writable = root.join("write-only-in-policy");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&writable).unwrap();
    let policy = SessionPolicy {
        writable_roots: vec![writable.clone()],
        ..SessionPolicy::default()
    };
    let (sampler, _) = scripted_handle(workspace_scope_probe_script());
    let handle = AgentHost::new_session(
        cwd.clone(),
        sampler_config(),
        Arc::new(tools::AtomicPermission::allow_all()),
        None,
        wiring()
            .with_policy(policy)
            .with_storage(chat::SessionStorageLayout {
                root: root.join("storage"),
            })
            .with_sampler_override(sampler),
    )
    .await
    .unwrap();
    let scope_seen = observe_workspace_scope(&handle).await;
    let inherited = handle.inheritance().unwrap();
    assert_eq!(
        inherited.workspace.roots(),
        &[cwd.clone(), writable.clone()],
        "legacy workspace retained"
    );
    assert_eq!(
        inherited.authorized_workspace.as_ref().unwrap().roots(),
        std::slice::from_ref(&cwd),
        "write permission alone must not prove an additional declared read root"
    );
    let bridge = handle.tool_bridge().unwrap();
    let backend = bridge.files().unwrap();
    let op = BackendOperationContext {
        owner: ExecutionOwner {
            session_id: "native-scope-test".into(),
            executor_id: None,
            turn_id: None,
        },
        cancel: CancellationToken::new(),
        phase: ReadGuardPhase::Preview,
    };
    let destination = writable.join("allowed.txt");
    let identity = backend
        .resolve(&destination, FileIntent::Write, &op)
        .await
        .unwrap();
    backend
        .write_text(&identity, "still writable", WritePrecondition::None, &op)
        .await
        .unwrap();

    std::fs::write(cwd.join("local.txt"), "workspace file").unwrap();
    let environment = tools::ShellEnvironmentEvidence::for_analysis_test(
        tools::ReadonlyEnvPolicy::CleanIsolated,
        None,
    );
    let shell = tools::BackendShell::Bash {
        program: "bash".into(),
    };
    let analyze = |command: &str| {
        tools::analyze_shell_command(
            command,
            &tools::ShellAnalysisContext {
                cwd: &cwd,
                exports: &[],
                shell: &shell,
                environment: &environment,
            },
        )
    };
    let resolve = |analysis: &tools::ShellAnalysis, workspace, native_command| {
        ToolContext::new(cwd.clone(), CancellationToken::new())
            .with_workspace(workspace)
            .with_files(backend.clone())
            .resolve_shell_accesses(
                analysis,
                handle.policy(),
                bridge.native_shell_files(),
                native_command,
            )
    };
    let authorized = inherited.authorized_workspace.unwrap();
    for (command, proven) in [
        ("cat local.txt", true),
        ("tee ../write-only-in-policy/allowed.txt", true),
        ("cat ../write-only-in-policy/allowed.txt", false),
    ] {
        let resolution = resolve(&analyze(command), authorized.clone(), true);
        assert_eq!(resolution.resolved.len(), 1, "{command}");
        assert_eq!(
            resolution.resolved[0].local_evidence.is_some(),
            proven,
            "{command}"
        );
        assert!(!resolution.outside_write_boundary, "{command}");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&destination, cwd.join("outside-link")).unwrap();
        let resolution = resolve(&analyze("cat outside-link"), authorized.clone(), true);
        assert_eq!(resolution.resolved.len(), 1);
        assert!(resolution.resolved[0].local_evidence.is_none());
    }
    let remote = WorkspaceIdentity::new("remote".into(), cwd.clone(), vec![]).unwrap();
    let local_read = analyze("cat local.txt");
    for (scope, native_command) in [
        (inherited.workspace, true),
        (remote, true),
        (authorized, false),
    ] {
        let resolution = resolve(&local_read, scope, native_command);
        assert_eq!(resolution.resolved.len(), 1);
        assert!(resolution.resolved[0].local_evidence.is_none());
        assert!(resolution.resolved[0].known_paths.is_empty());
    }
    handle.shutdown().await.unwrap();
    assert_eq!(scope_seen.unwrap().roots(), &[cwd]);
    assert_eq!(
        std::fs::read_to_string(destination).unwrap(),
        "still writable"
    );
}

#[tokio::test]
async fn workspace_scope_handles_reject_outside_cwd_without_backend_io() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let workspace_root = root.join("workspace");
    let outside = root.join("workspace-other");
    std::fs::create_dir_all(&workspace_root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let files = MemFile::new("editor");
    files.insert(outside.join("secret.txt"), "OUTSIDE_SECRET");
    let workspace = WorkspaceIdentity::new("remote".into(), workspace_root, vec![]).unwrap();
    let backends = ToolBackends {
        files: files.clone(),
        discovery_files: files.clone(),
        commands: Arc::new(NativeCommandBackend::new()),
    };
    let script = vec![
        sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "outside-read".into(),
                    name: "read_file".into(),
                    arguments: r#"{"file_path":"secret.txt"}"#.into(),
                }],
            ),
        }]),
        sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant("done", vec![]),
        }]),
    ];
    let (sampler, _) = scripted_handle(script);
    let chat = chat::ChatStateHandle::spawn(root.join("root-session.jsonl"), "system".into())
        .await
        .unwrap();
    let handle = AgentHost::new_session_with_handles(
        outside,
        sampler,
        chat,
        Arc::new(tools::AtomicPermission::allow_all()),
        wiring().with_backends(workspace, backends),
    );
    let bridge_attached = handle.tool_bridge().is_some();
    let mut events = handle.subscribe().unwrap();
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: "outside-scope".into(),
        text: "read".into(),
        image_spans: vec![],
        route: shell::FollowUpRoute::Queue,
        respond_to: tx,
        accepted_to: None,
        client_submission: None,
    });
    let completion = tokio::time::timeout(std::time::Duration::from_secs(5), rx).await;
    if bridge_attached {
        handle.shutdown().await.unwrap();
    }
    let first_event = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv()).await;
    let reads = files.read_attempts.load(Ordering::SeqCst);
    eprintln!("outside-cwd witness: backend_attached={bridge_attached}, read_operations={reads}, completion={completion:?}");
    assert!(
        !bridge_attached,
        "rejected session must not expose its untrusted backend"
    );
    assert!(
        matches!(
            completion,
            Ok(Err(_))
                | Ok(Ok(shell::TurnOutcome::Error { .. }))
                | Ok(Ok(shell::TurnOutcome::RejectedInteraction { .. }))
        ),
        "mismatched cwd must reject prompts: {completion:?}"
    );
    assert_eq!(
        reads, 0,
        "outside cwd must be rejected before all file operations"
    );
    assert!(
        matches!(first_event, Ok(Some(shell::SessionEvent::Notice { text })) if text.contains("workspace")),
        "rejection must report why the session is closed"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn workspace_scope_remote_cwd_uses_logical_not_host_symlink_membership() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let workspace_root = root.join("workspace");
    std::fs::create_dir_all(&workspace_root).unwrap();
    let logical_cwd = workspace_root.join("link");
    symlink(outside.path(), &logical_cwd).unwrap();
    let workspace = WorkspaceIdentity::new("remote".into(), workspace_root, vec![]).unwrap();
    let files = MemFile::new("editor");
    let backends = ToolBackends {
        files: files.clone(),
        discovery_files: files,
        commands: Arc::new(NativeCommandBackend::new()),
    };
    let (sampler, _) = scripted_handle(vec![]);
    let chat = chat::ChatStateHandle::spawn(root.join("root-session.jsonl"), "system".into())
        .await
        .unwrap();
    let handle = AgentHost::new_session_with_handles(
        logical_cwd,
        sampler,
        chat,
        Arc::new(tools::AtomicPermission::allow_all()),
        wiring().with_backends(workspace.clone(), backends),
    );
    let retained = handle
        .inheritance()
        .map(|inherited| inherited.authorized_workspace);
    let attached = handle.tool_bridge().is_some();
    if attached {
        handle.shutdown().await.unwrap();
    }
    assert!(
        attached,
        "remote logical path must not be rejected using local symlinks"
    );
    assert_eq!(retained, Some(Some(workspace)));
}

#[cfg(unix)]
#[tokio::test]
async fn workspace_scope_native_cwd_accepts_canonical_symlink_inside_root() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let workspace_root = root.join("workspace");
    let target = workspace_root.join("project");
    std::fs::create_dir_all(&target).unwrap();
    let alias = root.join("alias");
    symlink(&target, &alias).unwrap();
    let workspace = WorkspaceIdentity::new("native".into(), workspace_root, vec![]).unwrap();
    let files = MemFile::new("editor");
    let backends = ToolBackends {
        files: files.clone(),
        discovery_files: files,
        commands: Arc::new(NativeCommandBackend::new()),
    };
    let (sampler, _) = scripted_handle(vec![]);
    let chat = chat::ChatStateHandle::spawn(root.join("root-session.jsonl"), "system".into())
        .await
        .unwrap();
    let handle = AgentHost::new_session_with_handles(
        alias,
        sampler,
        chat,
        Arc::new(tools::AtomicPermission::allow_all()),
        wiring().with_backends(workspace.clone(), backends),
    );
    let retained = handle
        .inheritance()
        .map(|inherited| inherited.authorized_workspace);
    let attached = handle.tool_bridge().is_some();
    if attached {
        handle.shutdown().await.unwrap();
    }
    assert!(
        attached,
        "native symlink pointing into workspace must remain allowed"
    );
    assert_eq!(retained, Some(Some(workspace)));
}

#[tokio::test]
async fn workspace_scope_handles_accept_cwd_in_additional_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let primary = root.join("primary");
    let additional = root.join("additional");
    std::fs::create_dir_all(&primary).unwrap();
    std::fs::create_dir_all(&additional).unwrap();
    let workspace =
        WorkspaceIdentity::new("remote".into(), primary, vec![additional.clone()]).unwrap();
    let files = MemFile::new("editor");
    let backends = ToolBackends {
        files: files.clone(),
        discovery_files: files,
        commands: Arc::new(NativeCommandBackend::new()),
    };
    let (sampler, _) = scripted_handle(vec![]);
    let chat = chat::ChatStateHandle::spawn(root.join("root-session.jsonl"), "system".into())
        .await
        .unwrap();
    let handle = AgentHost::new_session_with_handles(
        additional,
        sampler,
        chat,
        Arc::new(tools::AtomicPermission::allow_all()),
        wiring().with_backends(workspace.clone(), backends),
    );
    let retained = handle
        .inheritance()
        .map(|inherited| inherited.authorized_workspace);
    let attached = handle.tool_bridge().is_some();
    if attached {
        handle.shutdown().await.unwrap();
    }
    assert!(
        attached,
        "an explicitly added workspace root must remain usable"
    );
    assert_eq!(retained, Some(Some(workspace)));
}

#[tokio::test]
async fn workspace_scope_handles_use_declared_path_mode_for_permission_policy() {
    for (namespace, remote) in [("remote", true), ("native", false)] {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let workspace = WorkspaceIdentity::new(namespace.into(), cwd.clone(), vec![]).unwrap();
        let files = MemFile::new("editor");
        let backends = ToolBackends {
            files: files.clone(),
            discovery_files: files,
            commands: Arc::new(NativeCommandBackend::new()),
        };
        let mut policy = SessionPolicy::default();
        policy.policy = policy.policy.with_workspace_path_mode(!remote);
        let (sampler, _) = scripted_handle(vec![]);
        let chat = chat::ChatStateHandle::spawn(cwd.join("root-session.jsonl"), "system".into())
            .await
            .unwrap();
        let handle = AgentHost::new_session_with_handles(
            cwd,
            sampler,
            chat,
            Arc::new(tools::AtomicPermission::allow_all()),
            wiring()
                .with_policy(policy)
                .with_backends(workspace, backends),
        );
        let actual = handle.policy().policy.uses_remote_paths();
        handle.shutdown().await.unwrap();
        assert_eq!(
            actual, remote,
            "declared workspace selects permission path mode: {namespace}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn workspace_scope_remote_policy_checks_logical_path_before_backend_read() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let workspace_root = root.join("workspace");
    std::fs::create_dir_all(&workspace_root).unwrap();
    let logical_cwd = workspace_root.join("link");
    symlink(outside.path(), &logical_cwd).unwrap();
    let secret = logical_cwd.join("secret.txt");
    let files = MemFile::new("editor");
    files.insert(secret.clone(), "REMOTE_POLICY_MUST_DENY");
    let workspace = WorkspaceIdentity::new("remote".into(), workspace_root, vec![]).unwrap();
    let backends = ToolBackends {
        files: files.clone(),
        discovery_files: files.clone(),
        commands: Arc::new(NativeCommandBackend::new()),
    };
    let policy = SessionPolicy {
        policy: PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Read,
            pattern: Some(secret.to_string_lossy().into_owned()),
        }])
        .unwrap(),
        ..SessionPolicy::default()
    };
    let script = vec![
        sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "remote-deny".into(),
                    name: "read_file".into(),
                    arguments: r#"{"file_path":"secret.txt"}"#.into(),
                }],
            ),
        }]),
        sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant("done", vec![]),
        }]),
    ];
    let (sampler, probe) = scripted_handle(script);
    let chat = chat::ChatStateHandle::spawn(root.join("root-session.jsonl"), "system".into())
        .await
        .unwrap();
    let handle = AgentHost::new_session_with_handles(
        logical_cwd,
        sampler,
        chat,
        Arc::new(tools::AtomicPermission::allow_all()),
        wiring()
            .with_policy(policy)
            .with_backends(workspace, backends),
    );
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: "remote-denied".into(),
        text: "read".into(),
        image_spans: vec![],
        route: shell::FollowUpRoute::Queue,
        respond_to: tx,
        accepted_to: None,
        client_submission: None,
    });
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), rx)
        .await
        .expect("remote policy probe timed out")
        .expect("remote policy prompt channel closed");
    let history = handle.items().await.unwrap();
    let attempted = history
        .iter()
        .any(|item| format!("{item:?}").contains("remote-deny"));
    let submits = probe.submits.load(Ordering::SeqCst);
    let reads = files.read_attempts.load(Ordering::SeqCst);
    handle.shutdown().await.unwrap();
    assert!(
        matches!(
            result,
            shell::TurnOutcome::Completed { .. } | shell::TurnOutcome::PermissionDenied
        ),
        "remote policy probe did not reach a terminal decision: {result:?}"
    );
    assert!(
        submits > 0 && attempted,
        "model must actually request the denied tool"
    );
    assert_eq!(
        reads, 0,
        "logical denied path must not be read, even if the local symlink points elsewhere"
    );
}

#[tokio::test]
async fn workspace_scope_rejection_respects_reliable_event_budget() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let workspace_root = root.join("workspace");
    let outside = root.join("outside");
    std::fs::create_dir_all(&workspace_root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let workspace = WorkspaceIdentity::new("remote".into(), workspace_root, vec![]).unwrap();
    let files = MemFile::new("editor");
    let backends = ToolBackends {
        files: files.clone(),
        discovery_files: files.clone(),
        commands: Arc::new(NativeCommandBackend::new()),
    };
    let budget = protocol::ContentBudget::new(0, 0);
    let before = budget.snapshot();
    let (sampler, _) = scripted_handle(vec![]);
    let chat = chat::ChatStateHandle::spawn(root.join("root-session.jsonl"), "system".into())
        .await
        .unwrap();
    let handle = AgentHost::new_session_with_handles(
        outside,
        sampler,
        chat,
        Arc::new(tools::AtomicPermission::allow_all()),
        wiring()
            .with_backends(workspace, backends)
            .with_delivery_policy(EventDeliveryPolicy::Reliable(budget.clone())),
    );
    let bridge_attached = handle.tool_bridge().is_some();
    let mut events = handle.subscribe().unwrap();
    if bridge_attached {
        handle.shutdown().await.unwrap();
    }
    let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await;
    let after = budget.snapshot();
    assert!(
        !bridge_attached,
        "mismatched session must not construct a bridge"
    );
    assert!(
        matches!(event, Ok(None)),
        "zero reliable budget must not send an uncharged notice: {event:?}"
    );
    assert_eq!(
        after, before,
        "rejected notice must not consume or exceed an unavailable budget"
    );
    assert_eq!(files.read_attempts.load(Ordering::SeqCst), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn remote_file_operations_do_not_use_host_paths() {
    use protocol::{ConversationItem, ConversationResponse, ToolCall};
    use sampler::{SamplingEvent, ScriptedResponse};
    for remote in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(cwd.join("mention"), "HOST-SECRET").unwrap();
        std::fs::write(outside.path().join("target"), "HOST-SECRET").unwrap();
        std::os::unix::fs::symlink(outside.path().join("target"), cwd.join("edit")).unwrap();
        let namespace = if remote { "remote" } else { "native" };
        let editor = MemFile::in_namespace("editor", namespace)
            .insert(cwd.join("mention"), "EDITOR-MENTION")
            .insert(cwd.join("edit"), "EDITOR-ORIGINAL");
        let workspace = WorkspaceIdentity::new(namespace.into(), cwd.clone(), vec![]).unwrap();
        let policy = SessionPolicy {
            enforce_workspace_boundary: true,
            ..Default::default()
        };
        let wiring = wiring().with_policy(policy).with_backends(
            workspace,
            ToolBackends {
                files: editor.clone(),
                commands: Arc::new(NativeCommandBackend::new()),
                discovery_files: editor.clone(),
            },
        );
        let write = ToolCall {
            id: "edit".into(),
            name: "write_file".into(),
            arguments: r#"{"file_path":"edit","content":"edited"}"#.into(),
        };
        let events = |calls| {
            vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("done", calls),
            }]
        };
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let mut steps = vec![
            ScriptedResponse::Gated {
                started: started.clone(),
                release: release.clone(),
                events: events(vec![]),
            },
            ScriptedResponse::Events(events(vec![])),
        ];
        if remote {
            steps.push(ScriptedResponse::Events(events(vec![ToolCall {
                id: "read".into(),
                name: "read_file".into(),
                arguments: r#"{"file_path":"edit"}"#.into(),
            }])));
        }
        steps.push(ScriptedResponse::Events(events(vec![write])));
        steps.push(ScriptedResponse::Events(events(vec![])));
        let (sampler, probe) = scripted_handle(steps);
        let chat = chat::ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
            .await
            .unwrap();
        let handle = AgentHost::new_session_with_handles(
            cwd.clone(),
            sampler,
            chat.clone(),
            Arc::new(tools::AtomicPermission::allow_all()),
            wiring,
        );
        let mut notices = handle.subscribe().unwrap();
        let first = handle.submit_prompt("read @mention".into()).unwrap();
        let _ = first.accepted.await.unwrap().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "steer".into(),
            text: "inspect @edit".into(),
            image_spans: vec![],
            respond_to: tx,
            route: shell::FollowUpRoute::SteerCurrent {
                expected_target: handle.running_turn().unwrap(),
            },
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(event) = notices.recv().await {
                if matches!(event, shell::SessionEvent::PromptQueueState { queued, .. } if queued.iter().any(|row| row.prompt_id == "steer" && row.inject)) { return; }
            }
        }).await.unwrap();
        release.notify_one();
        assert!(matches!(
            rx.await.unwrap(),
            shell::TurnOutcome::Steered { .. }
        ));
        assert!(matches!(
            first.completion.await.unwrap(),
            shell::TurnOutcome::Completed { .. }
        ));
        let second = handle
            .submit_prompt("edit the file described by the steer".into())
            .unwrap();
        assert!(matches!(
            second.completion.await.unwrap(),
            shell::TurnOutcome::Completed { .. }
        ));
        let requests = probe.captured_requests();
        assert!(requests[2].items.iter().any(|item| matches!(item, ConversationItem::User(row) if row.interjection && row.content.contains("inspect @edit"))));
        let users: Vec<_> = requests[1]
            .items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::User(user) => Some(&user.content),
                _ => None,
            })
            .collect();
        assert!(users.iter().all(|content| !content.contains("HOST-SECRET")));
        assert_eq!(
            users
                .iter()
                .any(|content| content.contains("EDITOR-MENTION")),
            !remote
        );
        assert_eq!(
            users
                .iter()
                .any(|content| content.contains("EDITOR-ORIGINAL")),
            !remote
        );
        assert_eq!(
            editor.text(&cwd.join("edit")).as_deref(),
            Some("edited"),
            "{:?}",
            chat.items().await.unwrap()
        );
        assert_eq!(
            std::fs::read_to_string(outside.path().join("target")).unwrap(),
            "HOST-SECRET"
        );
        handle.shutdown().await.unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn logical_edit_ledger_is_stable_when_a_host_parent_becomes_a_symlink() {
    use protocol::{ConversationResponse, ToolCall};
    use sampler::{SamplingEvent, ScriptedResponse};
    for namespace in ["remote", "native"] {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let host_parent = cwd.join("nested");
        let logical_target = host_parent.join("file");
        let host_target = outside.path().join("file");
        std::fs::create_dir(&host_parent).unwrap();
        std::fs::write(&host_target, "untouched on host").unwrap();
        let editor =
            MemFile::in_namespace("editor", namespace).insert(logical_target.clone(), "original");
        let workspace = WorkspaceIdentity::new(namespace.into(), cwd.clone(), vec![]).unwrap();
        let wiring = wiring().with_backends(
            workspace,
            ToolBackends {
                files: editor.clone(),
                commands: Arc::new(NativeCommandBackend::new()),
                discovery_files: editor.clone(),
            },
        );
        let sample = |calls| {
            ScriptedResponse::Events(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("done", calls),
            }])
        };
        let write = |id: &str, content| ToolCall {
            id: id.into(),
            name: "write_file".into(),
            arguments: serde_json::json!({"file_path":"nested/file","content":content}).to_string(),
        };
        let (sampler, _) = scripted_handle(vec![
            sample(vec![ToolCall {
                id: "initial-read".into(),
                name: "read_file".into(),
                arguments: r#"{"file_path":"nested/file"}"#.into(),
            }]),
            sample(vec![write("first-edit", "first")]),
            sample(vec![]),
            sample(vec![write("second-edit", "second")]),
            sample(vec![]),
        ]);
        let chat = chat::ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
            .await
            .unwrap();
        let handle = AgentHost::new_session_with_handles(
            cwd,
            sampler,
            chat,
            Arc::new(tools::AtomicPermission::allow_all()),
            wiring,
        );
        let ledger = handle.changes_ledger().expect("session changes ledger");
        let prompt = |text: &str| {
            let submitted = handle.submit_prompt(text.into()).unwrap();
            async move {
                submitted.accepted.await.unwrap().unwrap();
                let outcome =
                    tokio::time::timeout(std::time::Duration::from_secs(5), submitted.completion)
                        .await
                        .unwrap()
                        .unwrap();
                assert!(
                    matches!(outcome, shell::TurnOutcome::Completed { .. }),
                    "{outcome:?}"
                );
            }
        };

        prompt("perform the first edit").await;
        assert_eq!(
            ledger.file_text("nested/file"),
            Some(("original".into(), "first".into()))
        );
        std::fs::remove_dir(&host_parent).unwrap();
        std::os::unix::fs::symlink(outside.path(), &host_parent).unwrap();

        prompt("perform the second edit").await;
        assert_eq!(editor.text(&logical_target).as_deref(), Some("second"));
        assert_eq!(
            std::fs::read_to_string(host_target).unwrap(),
            "untouched on host"
        );
        assert_eq!(
            ledger.file_text("nested/file"),
            Some(("original".into(), "second".into())),
            "{namespace}"
        );
        handle.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn cancelled_read_history_restore_is_retryable() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let files = MemFile::new("editor").insert(cwd.join("history.txt"), "complete");
    let session = cwd.join("session.jsonl");
    let chat = chat::ChatStateHandle::spawn(session.clone(), "sys".into())
        .await
        .unwrap();
    let write = |id: &str, text: &str| protocol::ToolCall {
        id: id.into(),
        name: "write_file".into(),
        arguments: serde_json::json!({"file_path":"history.txt","content":text}).to_string(),
    };
    chat.push_item(protocol::ConversationItem::assistant(
        "",
        vec![write("historic", "complete")],
    ))
    .await
    .unwrap();
    let mut result =
        protocol::ConversationItem::tool_result("historic", "wrote 1 lines to history.txt");
    if let protocol::ConversationItem::ToolResult(r) = &mut result {
        r.ok = Some(true);
    }
    chat.push_item(result).await.unwrap();
    chat.shutdown_history().await.unwrap();
    let chat = chat::ChatStateHandle::load(session, "sys".into())
        .await
        .unwrap();
    let script = |calls| {
        sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant("", calls),
        }])
    };
    let (sampler, probe) =
        sampler::scripted_handle(vec![script(vec![write("retry", "after")]), script(vec![])]);
    let ws = WorkspaceIdentity::new("editor".into(), cwd.clone(), vec![]).unwrap();
    let handle = AgentHost::new_session_with_handles_and_max_turns(
        cwd,
        sampler,
        chat,
        Arc::new(tools::AtomicPermission::allow_all()),
        wiring().with_backends(
            ws,
            ToolBackends {
                files: files.clone(),
                discovery_files: MemFile::new("discovery"),
                commands: Arc::new(NativeCommandBackend::new()),
            },
        ),
        None,
    );
    let bridge = handle.tool_bridge().unwrap();
    let gate = files.hold_reads();
    let first = handle.submit_prompt("update".into()).unwrap();
    wait_flag(|| files.read_attempts.load(Ordering::SeqCst) > 0).await;
    assert!(probe.captured_requests().is_empty());
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Cancel {
        drop_queue: false,
        quiet_drop: false,
        respond_to: tx,
    });
    assert!(matches!(
        first.completion.await.unwrap(),
        shell::TurnOutcome::Cancelled
    ));
    rx.await.unwrap();
    assert_eq!(
        *bridge.file_read_initialization().lock().await,
        tools::FileReadInitialization::Pending
    );
    assert!(bridge.file_reads().snapshot().is_empty());
    *files.hold.lock().unwrap() = None;
    gate.notify_one();
    let retry = handle.submit_prompt("retry update".into()).unwrap();
    assert!(matches!(
        retry.completion.await.unwrap(),
        shell::TurnOutcome::Completed { .. }
    ));
    assert_eq!(
        files
            .text(&dir.path().canonicalize().unwrap().join("history.txt"))
            .as_deref(),
        Some("after")
    );
    assert_eq!(
        *bridge.file_read_initialization().lock().await,
        tools::FileReadInitialization::Ready
    );
}

#[tokio::test]
async fn cancelling_rewind_stops_a_stalled_read_reconciliation() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let files = MemFile::new("editor")
        .insert(cwd.join("kept"), "kept")
        .insert(cwd.join("future"), "future");
    let script = |calls| {
        sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant("done", calls),
        }])
    };
    let read = |name: &str| protocol::ToolCall {
        id: name.into(),
        name: "read_file".into(),
        arguments: serde_json::json!({"file_path":name}).to_string(),
    };
    let (sampler, _) = sampler::scripted_handle(vec![
        script(vec![read("kept")]),
        script(vec![]),
        script(vec![read("future")]),
        script(vec![]),
        script(vec![]),
    ]);
    let chat = chat::ChatStateHandle::spawn(cwd.join("s.jsonl"), "sys".into())
        .await
        .unwrap();
    let ws = WorkspaceIdentity::new("editor".into(), cwd.clone(), vec![]).unwrap();
    let h = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat.clone(),
        Arc::new(tools::AtomicPermission::allow_all()),
        wiring().with_backends(
            ws,
            ToolBackends {
                files: files.clone(),
                discovery_files: MemFile::new("discovery"),
                commands: Arc::new(NativeCommandBackend::new()),
            },
        ),
    );
    for msg in ["first", "second"] {
        let p = h.submit_prompt(msg.into()).unwrap();
        assert!(matches!(
            p.completion.await.unwrap(),
            shell::TurnOutcome::Completed { .. }
        ));
    }
    let reads = files.read_attempts.load(Ordering::SeqCst);
    let gate = files.hold_reads();
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Rewind {
        target: Some(2),
        respond_to: tx,
    });
    wait_flag(|| files.read_attempts.load(Ordering::SeqCst) > reads).await;
    let (tx, ack) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: false,
        quiet_drop: false,
        respond_to: tx,
    });
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), rx).await;
    *files.hold.lock().unwrap() = None;
    gate.notify_one();
    assert_eq!(
        outcome
            .expect("rewind waited for file backend after cancel")
            .unwrap()
            .message,
        "rewound"
    );
    ack.await.unwrap();
    let bridge = h.tool_bridge().unwrap();
    assert_eq!(
        *bridge.file_read_initialization().lock().await,
        tools::FileReadInitialization::Pending
    );
    assert!(bridge.file_reads().snapshot().is_empty());
    let p = h.submit_prompt("continue".into()).unwrap();
    assert!(matches!(
        p.completion.await.unwrap(),
        shell::TurnOutcome::Completed { .. }
    ));
    let surviving = bridge.file_reads().snapshot();
    assert_eq!(surviving.len(), 1);
    assert!(surviving.keys().any(|k| k.path().ends_with("kept")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_git_section_follows_remote_workspace_git_root_not_host_fs() {
    // Case A: Host dir HAS `.git`, remote MemFile discovery does NOT -> omit `## Git` on root and subagent.
    {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(cwd.join(".git")).unwrap();
        std::fs::write(cwd.join(".git/HEAD"), "ref: refs/heads/host-branch\n").unwrap();

        let discovery = MemFile::new("remote-no-git");
        let files = MemFile::new("editor");
        let workspace = WorkspaceIdentity::new("container".into(), cwd.clone(), vec![]).unwrap();
        let backends = ToolBackends {
            files,
            discovery_files: discovery,
            commands: Arc::new(NativeCommandBackend::new()),
        };
        let (root_sampler, root_probe) =
            scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
                sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("root-ok", vec![]),
                },
            ])]);
        let root = AgentHost::new_session_in_workspace(
            workspace.clone(),
            sampler_config(),
            Arc::new(tools::AtomicPermission::allow_all()),
            None,
            None,
            wiring()
                .with_interaction_mode(agent::InteractionMode::Acp)
                .with_backends(workspace, backends)
                .with_storage(chat::SessionStorageLayout {
                    root: cwd.join("storage-a"),
                })
                .with_sampler_override(root_sampler),
        )
        .await
        .unwrap();
        let p = root.submit_prompt("hi".into()).unwrap();
        assert!(matches!(
            p.completion.await.unwrap(),
            shell::TurnOutcome::Completed { .. }
        ));
        let child_probe_slot: Arc<Mutex<Option<sampler::ScriptedProbe>>> =
            Arc::new(Mutex::new(None));
        let slot_cb = Arc::clone(&child_probe_slot);
        let factory = ChildSessionFactory::new(root.permission(), cwd.join("children-a"))
            .with_inherited(root.inheritance().unwrap())
            .with_host_interaction_mode(agent::InteractionMode::Acp)
            .with_sampler_factory(move |_| {
                let (s, p) = scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
                    sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("child-ok", vec![]),
                    },
                ])]);
                *slot_cb.lock().unwrap() = Some(p);
                s
            });
        let (child, _) = factory
            .create(child_spawn_req(child_config(cwd.clone())))
            .await
            .unwrap();
        let cp = child.submit_prompt("hi child".into()).unwrap();
        assert!(matches!(
            cp.completion.await.unwrap(),
            shell::TurnOutcome::Completed { .. }
        ));

        for (label, probe) in [
            ("root", root_probe),
            ("child", child_probe_slot.lock().unwrap().take().unwrap()),
        ] {
            let reqs = probe.captured_requests();
            let sys = match reqs[0].items.first() {
                Some(protocol::ConversationItem::System(s)) => s.content.as_str(),
                other => panic!("{label} missing system: {other:?}"),
            };
            assert!(
                !sys.contains("## Git") && !sys.contains("Never run destructive commands"),
                "{label} must omit Git section when remote workspace is non-git even if host has .git: {sys}"
            );
        }
        child.shutdown().await.unwrap();
        root.shutdown().await.unwrap();
    }

    // Case B: Host dir has NO `.git`, remote MemFile discovery HAS `.git/HEAD` -> include `## Git` on root and subagent.
    {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();

        let discovery = MemFile::new("remote-with-git")
            .insert(cwd.join(".git/HEAD"), "ref: refs/heads/remote-main\n");
        let files = MemFile::new("editor");
        let workspace = WorkspaceIdentity::new("container".into(), cwd.clone(), vec![]).unwrap();
        let backends = ToolBackends {
            files,
            discovery_files: discovery,
            commands: Arc::new(NativeCommandBackend::new()),
        };
        let (root_sampler, root_probe) =
            scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
                sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("root-ok", vec![]),
                },
            ])]);
        let root = AgentHost::new_session_in_workspace(
            workspace.clone(),
            sampler_config(),
            Arc::new(tools::AtomicPermission::allow_all()),
            None,
            None,
            wiring()
                .with_interaction_mode(agent::InteractionMode::Acp)
                .with_backends(workspace, backends)
                .with_storage(chat::SessionStorageLayout {
                    root: cwd.join("storage-b"),
                })
                .with_sampler_override(root_sampler),
        )
        .await
        .unwrap();
        let p = root.submit_prompt("hi".into()).unwrap();
        assert!(matches!(
            p.completion.await.unwrap(),
            shell::TurnOutcome::Completed { .. }
        ));
        let child_probe_slot: Arc<Mutex<Option<sampler::ScriptedProbe>>> =
            Arc::new(Mutex::new(None));
        let slot_cb = Arc::clone(&child_probe_slot);
        let factory = ChildSessionFactory::new(root.permission(), cwd.join("children-b"))
            .with_inherited(root.inheritance().unwrap())
            .with_host_interaction_mode(agent::InteractionMode::Acp)
            .with_sampler_factory(move |_| {
                let (s, p) = scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
                    sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("child-ok", vec![]),
                    },
                ])]);
                *slot_cb.lock().unwrap() = Some(p);
                s
            });
        let (child, _) = factory
            .create(child_spawn_req(child_config(cwd.clone())))
            .await
            .unwrap();
        let cp = child.submit_prompt("hi child".into()).unwrap();
        assert!(matches!(
            cp.completion.await.unwrap(),
            shell::TurnOutcome::Completed { .. }
        ));

        for (label, probe) in [
            ("root", root_probe),
            ("child", child_probe_slot.lock().unwrap().take().unwrap()),
        ] {
            let reqs = probe.captured_requests();
            let sys = match reqs[0].items.first() {
                Some(protocol::ConversationItem::System(s)) => s.content.as_str(),
                other => panic!("{label} missing system: {other:?}"),
            };
            assert!(
                sys.contains("## Git") && sys.contains("Never run destructive commands"),
                "{label} must include Git section when remote workspace has .git even if host does not: {sys}"
            );
        }
        child.shutdown().await.unwrap();
        root.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn acp_logical_workspace_rediscovers_trimmed_directory_via_discovery_files() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = PathBuf::from("/remote/workspace");
    // Empty local tempdir ensures nothing comes from host disk.
    let _empty_host = std::fs::canonicalize(dir.path()).unwrap();

    let discovery = MemFile::new("container")
        .insert(cwd.join(".git/HEAD"), "ref: refs/heads/main\n")
        .insert(cwd.join("AGENTS.md"), "REMOTE-STARTUP-RULE\n")
        .insert(cwd.join("pkg/AGENTS.md"), "REMOTE-PKG-RULE\n")
        .insert(cwd.join("pkg/lib.rs"), "pub fn lib() {}\n")
        .insert(cwd.join("other/AGENTS.md"), "REMOTE-OTHER-RULE\n");
    let files = MemFile::new("container").insert(cwd.join("pkg/lib.rs"), "pub fn lib() {}\n");
    let workspace = WorkspaceIdentity::new("container".into(), cwd.clone(), vec![]).unwrap();
    let backends = ToolBackends {
        files: Arc::clone(&files) as Arc<dyn FileBackend>,
        discovery_files: Arc::clone(&discovery) as Arc<dyn FileBackend>,
        commands: Arc::new(NativeCommandBackend::new()),
    };

    let (sampler, _) = scripted_handle(vec![
        // Turn 1: list/read remote `pkg/lib.rs` while `discovery` has transient IO error -> must NOT lock checked_dirs!
        sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({
                        "file_path": cwd.join("pkg/lib.rs").to_string_lossy()
                    })
                    .to_string(),
                }],
            ),
        }]),
        sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant("ok1", vec![]),
        }]),
        // Turn 2: access same directory again once transient error clears -> must rediscover `pkg/AGENTS.md`!
        sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c2".into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({
                        "file_path": cwd.join("pkg/lib.rs").to_string_lossy()
                    })
                    .to_string(),
                }],
            ),
        }]),
        sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant("ok2", vec![]),
        }]),
        // Compact: summary response.
        sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant(
                format!("remote summary {}", sampler::scripted::summary_body(585)),
                vec![],
            ),
        }]),
    ]);

    let session = AgentHost::new_session_in_workspace(
        workspace.clone(),
        sampler_config(),
        Arc::new(tools::AtomicPermission::allow_all()),
        None,
        None,
        wiring()
            .with_interaction_mode(agent::InteractionMode::Acp)
            .with_backends(workspace, backends)
            .with_storage(chat::SessionStorageLayout {
                root: _empty_host.join("storage-remote"),
            })
            .with_sampler_override(sampler),
    )
    .await
    .unwrap();

    // 1) Inject transient error on `discovery_files` for first read_file -> must NOT emit or mark `pkg` checked.
    *discovery.read_error.lock().unwrap() = Some("transient timeout".into());
    let p1 = session.submit_prompt("read first".into()).unwrap();
    assert!(matches!(
        p1.completion.await.unwrap(),
        shell::TurnOutcome::Completed { .. }
    ));
    let history1 = session.items().await.unwrap();
    assert!(
        !history1.iter().any(|item| matches!(
            item,
            protocol::ConversationItem::SystemReminder(r)
                if r.content.starts_with(tools::AGENTS_MD_DISCOVERY_PREFIX)
        )),
        "transient discovery failure must not emit reminder: {history1:?}"
    );

    // 2) Clear transient error -> second access retries and discovers `pkg/AGENTS.md` via `discovery_files`!
    *discovery.read_error.lock().unwrap() = None;
    let p2 = session.submit_prompt("read retry".into()).unwrap();
    assert!(matches!(
        p2.completion.await.unwrap(),
        shell::TurnOutcome::Completed { .. }
    ));
    let history2 = session.items().await.unwrap();
    assert!(
        history2.iter().any(|item| matches!(
            item,
            protocol::ConversationItem::SystemReminder(r)
                if r.content.starts_with(tools::AGENTS_MD_DISCOVERY_PREFIX)
                    && r.content.contains("pkg/AGENTS.md")
        )),
        "second access after transient failure must rediscover pkg/AGENTS.md: {history2:?}"
    );

    // 3) Re-arm transient IO error during `/compact` -> `<agents_md_manifest>` preserves `pkg/AGENTS.md` as `status="path_only"`!
    *discovery.read_error.lock().unwrap() = Some("compact transient io".into());
    let (ctx, crx) = oneshot::channel();
    session.send(SessionCommand::Compact {
        focus: None,
        respond_to: ctx,
    });
    assert_eq!(crx.await.unwrap(), Ok(true));
    *discovery.read_error.lock().unwrap() = None;

    let history3 = session.items().await.unwrap();
    let compact_rem = history3
        .iter()
        .find_map(|item| match item {
            protocol::ConversationItem::SystemReminder(r)
                if r.content
                    .starts_with("The following project instruction files still apply:") =>
            {
                Some(r.content.as_str())
            }
            _ => None,
        })
        .expect("remote compaction must retain path_only entry on transient read error");
    assert!(
        compact_rem.contains("<entry path=\"pkg/AGENTS.md\" status=\"path_only\" />"),
        "{compact_rem}"
    );
    assert!(
        !compact_rem.contains("REMOTE-STARTUP-RULE"),
        "remote compaction must not duplicate startup AGENTS.md: {compact_rem}"
    );

    // Verify remote child also retains remote git_root in AgentCapabilities/system prompt.
    let child_probe_slot: Arc<Mutex<Option<sampler::ScriptedProbe>>> = Arc::new(Mutex::new(None));
    let slot_cb = Arc::clone(&child_probe_slot);
    let factory = ChildSessionFactory::new(session.permission(), _empty_host.join("children-r"))
        .with_inherited(session.inheritance().unwrap())
        .with_host_interaction_mode(agent::InteractionMode::Acp)
        .with_sampler_factory(move |_| {
            let (s, p) = scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
                sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("child-ok", vec![]),
                },
            ])]);
            *slot_cb.lock().unwrap() = Some(p);
            s
        });
    let (child, _) = factory
        .create(child_spawn_req(child_config(cwd.clone())))
        .await
        .unwrap();
    let cp = child.submit_prompt("hi child".into()).unwrap();
    assert!(matches!(
        cp.completion.await.unwrap(),
        shell::TurnOutcome::Completed { .. }
    ));
    let reqs = child_probe_slot
        .lock()
        .unwrap()
        .take()
        .unwrap()
        .captured_requests();
    let sys = match reqs[0].items.first() {
        Some(protocol::ConversationItem::System(s)) => s.content.as_str(),
        other => panic!("missing child system: {other:?}"),
    };
    assert!(sys.contains("REMOTE-STARTUP-RULE"), "{sys}");

    child.shutdown().await.unwrap();
    session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_agents_md_empty_disabled_overflow_and_shell_capability_across_root_child_and_reload(
) {
    struct RemoteBashBackend(tools::BackendShell);
    #[async_trait]
    impl tools::CommandBackend for RemoteBashBackend {
        fn shell_capability(&self) -> tools::BackendShell {
            self.0.clone()
        }
        async fn spawn(
            &self,
            _spec: tools::CommandSpec,
            _cancel: CancellationToken,
        ) -> tools::BackendResult<Arc<dyn tools::CommandHandle>> {
            Ok(Arc::new(tools::IdleCommandHandle))
        }
    }

    fn tool_call_item(id: &str, name: &str, file_path: &Path) -> sampler::ScriptedResponse {
        sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant(
                "",
                vec![protocol::ToolCall {
                    id: id.into(),
                    name: name.into(),
                    arguments: serde_json::json!({
                        "file_path": file_path.to_string_lossy(),
                    })
                    .to_string(),
                }],
            ),
        }])
    }

    fn text_resp(text: &str) -> sampler::ScriptedResponse {
        sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant(text, vec![]),
        }])
    }

    fn count_discovery_reminders(
        items: &[protocol::ConversationItem],
        needle: &Path,
        forbidden: &[&str],
    ) -> usize {
        let mut count = 0usize;
        let needle_norm = normalize(needle);
        for item in items {
            if let protocol::ConversationItem::SystemReminder(r) = item {
                for bad in forbidden {
                    assert!(!r.content.contains(bad), "leaked {bad}: {}", r.content);
                }
                if let Some(paths) = tools::parse_agents_md_discovery_reminder(&r.content) {
                    for p in paths {
                        if normalize(&p) == needle_norm {
                            count += 1;
                        }
                    }
                }
            }
        }
        count
    }

    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();

    // Case 1: Remote explicit empty startup scan + host decoy + native command backend (<shell>unknown</shell>)
    // across root, live child, and cold-recovered child.
    {
        let ws = base.join("remote_empty");
        std::fs::create_dir_all(ws.join(".git")).unwrap();
        std::fs::create_dir_all(ws.join("nested")).unwrap();
        std::fs::write(ws.join(".git/HEAD"), "ref: refs/heads/host-decoy-branch\n").unwrap();
        std::fs::write(ws.join("AGENTS.md"), "HOST-EMPTY-DECOY\n").unwrap();
        std::fs::write(ws.join("nested/AGENTS.md"), "HOST-NESTED-DECOY\n").unwrap();
        std::fs::write(ws.join("nested/code.rs"), "pub fn host_code() {}\n").unwrap();

        let nested_agents = ws.join("nested/AGENTS.md");
        let code_file = ws.join("nested/code.rs");
        let discovery = MemFile::new("container")
            .insert(ws.join(".git/HEAD"), "ref: refs/heads/remote-main\n")
            .insert(nested_agents.clone(), "REMOTE-NESTED-RULE\n")
            .insert(code_file.clone(), "pub fn remote_code() {}\n");
        let files =
            MemFile::new("container").insert(code_file.clone(), "pub fn remote_code() {}\n");

        let workspace = WorkspaceIdentity::new("container".into(), ws.clone(), vec![]).unwrap();
        let backends = ToolBackends {
            files,
            discovery_files: discovery,
            commands: Arc::new(NativeCommandBackend::new()),
        };
        let (root_sampler, root_probe) = scripted_handle(vec![
            tool_call_item("r1", "read_file", &code_file),
            tool_call_item("r2", "read_file", &code_file),
            text_resp("root ok"),
        ]);
        let root = AgentHost::new_session_in_workspace(
            workspace.clone(),
            sampler_config(),
            Arc::new(tools::AtomicPermission::allow_all()),
            None,
            None,
            wiring()
                .with_backends(workspace, backends)
                .with_skill_roots(None, None, None)
                .with_storage(chat::SessionStorageLayout {
                    root: base.join("storage-empty"),
                })
                .with_sampler_override(root_sampler),
        )
        .await
        .unwrap();

        assert_eq!(
            root.tool_bridge().unwrap().initial_agents_md_paths(),
            Some(std::collections::HashSet::new())
        );
        let rp = root.submit_prompt("read nested twice".into()).unwrap();
        assert!(matches!(
            rp.completion.await.unwrap(),
            shell::TurnOutcome::Completed { .. }
        ));
        let root_reqs = root_probe.captured_requests();
        let root_sys = match root_reqs[0].items.first() {
            Some(protocol::ConversationItem::System(s)) => s.content.as_str(),
            other => panic!("missing root system: {other:?}"),
        };
        assert!(!root_sys.contains("# Instruction files"), "{root_sys}");
        assert!(!root_sys.contains("HOST-EMPTY-DECOY"), "{root_sys}");
        let root_env = root_reqs[0]
            .items
            .iter()
            .find_map(|i| match i {
                protocol::ConversationItem::User(u) if i.is_environment_context() => {
                    Some(u.content.as_str())
                }
                _ => None,
            })
            .unwrap();
        assert!(root_env.contains("<shell>unknown</shell>"), "{root_env}");
        assert!(!root_env.contains("host-decoy-branch"), "{root_env}");
        assert_eq!(
            count_discovery_reminders(
                &root.items().await.unwrap(),
                &nested_agents,
                &[
                    "HOST-EMPTY-DECOY",
                    "HOST-NESTED-DECOY",
                    "REMOTE-NESTED-RULE"
                ]
            ),
            1
        );

        let child_probes: Arc<Mutex<Vec<sampler::ScriptedProbe>>> =
            Arc::new(Mutex::new(Vec::new()));
        let child_probes_cb = Arc::clone(&child_probes);
        let child_batches = Arc::new(Mutex::new(std::collections::VecDeque::from([
            vec![
                tool_call_item("c1", "read_file", &code_file),
                tool_call_item("c2", "read_file", &code_file),
                text_resp("child ok"),
            ],
            vec![
                tool_call_item("c3", "read_file", &code_file),
                text_resp("reloaded ok"),
            ],
        ])));
        let child_batches_cb = Arc::clone(&child_batches);
        let factory = ChildSessionFactory::new(root.permission(), base.join("children-empty"))
            .with_inherited(root.inheritance().unwrap())
            .with_sampler_factory(move |_| {
                let batch = child_batches_cb.lock().unwrap().pop_front().unwrap();
                let (s, p) = scripted_handle(batch);
                child_probes_cb.lock().unwrap().push(p);
                s
            });

        let cfg = child_config(ws.clone());
        let (child, spawned) = factory.create(child_spawn_req(cfg)).await.unwrap();
        assert_eq!(
            child.tool_bridge().unwrap().initial_agents_md_paths(),
            Some(std::collections::HashSet::new())
        );
        let cp = child.submit_prompt("child nested read".into()).unwrap();
        assert!(matches!(
            cp.completion.await.unwrap(),
            shell::TurnOutcome::Completed { .. }
        ));
        assert_eq!(
            count_discovery_reminders(
                &child.items().await.unwrap(),
                &nested_agents,
                &[
                    "HOST-EMPTY-DECOY",
                    "HOST-NESTED-DECOY",
                    "REMOTE-NESTED-RULE"
                ]
            ),
            1
        );
        let child_path = child.session_path();
        child.shutdown().await.unwrap();
        drop(child);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(lease) = chat::SessionWriteLease::acquire(&child_path) {
                    drop(lease);
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let reloaded = factory
            .reload(child_reload_req(spawned.config, child_path))
            .await
            .unwrap();
        assert_eq!(
            reloaded.tool_bridge().unwrap().initial_agents_md_paths(),
            Some(std::collections::HashSet::new())
        );
        let rcp = reloaded
            .submit_prompt("reloaded nested read".into())
            .unwrap();
        assert!(matches!(
            rcp.completion.await.unwrap(),
            shell::TurnOutcome::Completed { .. }
        ));
        assert_eq!(
            count_discovery_reminders(
                &reloaded.items().await.unwrap(),
                &nested_agents,
                &[
                    "HOST-EMPTY-DECOY",
                    "HOST-NESTED-DECOY",
                    "REMOTE-NESTED-RULE"
                ]
            ),
            1,
            "cold-recovered child must restore reminded paths and not re-remind"
        );
        reloaded.shutdown().await.unwrap();
        root.shutdown().await.unwrap();
    }

    // Case 2: Remote non-native CommandBackend uses backend shell capability + disabled rules (`agents_md = false`).
    {
        let ws = PathBuf::from("/remote/custom_shell");
        let code_file = ws.join("nested/code.rs");
        let discovery = MemFile::new("container")
            .insert(ws.join(".git/HEAD"), "ref: refs/heads/main\n")
            .insert(ws.join("AGENTS.md"), "REMOTE-DISABLED-STARTUP\n")
            .insert(ws.join("nested/AGENTS.md"), "REMOTE-DISABLED-NESTED\n")
            .insert(code_file.clone(), "pub fn x() {}\n");
        let files = MemFile::new("container").insert(code_file.clone(), "pub fn x() {}\n");

        let workspace = WorkspaceIdentity::new("container".into(), ws.clone(), vec![]).unwrap();
        let backends = ToolBackends {
            files,
            discovery_files: discovery,
            commands: Arc::new(RemoteBashBackend(tools::BackendShell::Bash {
                program: "/remote/bin/bash".into(),
            })),
        };
        let (root_sampler, root_probe) = scripted_handle(vec![
            tool_call_item("r1", "read_file", &code_file),
            tool_call_item("r2", "read_file", &code_file),
            text_resp("root ok"),
        ]);
        let root = AgentHost::new_session_in_workspace(
            workspace.clone(),
            sampler_config(),
            Arc::new(tools::AtomicPermission::allow_all()),
            None,
            None,
            wiring()
                .with_backends(workspace, backends)
                .with_skill_roots(None, None, None)
                .with_storage(chat::SessionStorageLayout {
                    root: base.join("storage-disabled"),
                })
                .with_agents_md(false)
                .with_sampler_override(root_sampler),
        )
        .await
        .unwrap();

        assert_eq!(root.tool_bridge().unwrap().initial_agents_md_paths(), None);
        let rp = root.submit_prompt("read disabled remote".into()).unwrap();
        assert!(matches!(
            rp.completion.await.unwrap(),
            shell::TurnOutcome::Completed { .. }
        ));

        let child_probe_slot: Arc<Mutex<Option<sampler::ScriptedProbe>>> =
            Arc::new(Mutex::new(None));
        let slot_cb = Arc::clone(&child_probe_slot);
        let factory = ChildSessionFactory::new(root.permission(), base.join("children-disabled"))
            .with_inherited(root.inheritance().unwrap())
            .with_sampler_factory(move |_| {
                let (s, p) = scripted_handle(vec![
                    tool_call_item("c1", "read_file", &code_file),
                    tool_call_item("c2", "read_file", &code_file),
                    text_resp("child ok"),
                ]);
                *slot_cb.lock().unwrap() = Some(p);
                s
            });
        let mut ccfg = child_config(ws.clone());
        ccfg.prompt_profile.include_agents_md = false;
        ccfg.reload_spec.definition =
            PersistedAgentDefinition::from_prompt_profile(&ccfg.prompt_profile);
        let (child, _) = factory.create(child_spawn_req(ccfg)).await.unwrap();
        assert_eq!(child.tool_bridge().unwrap().initial_agents_md_paths(), None);
        let cp = child
            .submit_prompt("child read disabled remote".into())
            .unwrap();
        assert!(matches!(
            cp.completion.await.unwrap(),
            shell::TurnOutcome::Completed { .. }
        ));

        let root_reqs = root_probe.captured_requests();
        let root_items = root.items().await.unwrap();
        let child_reqs = child_probe_slot
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .captured_requests();
        let child_items = child.items().await.unwrap();
        for (label, reqs, items) in [
            ("root", root_reqs, root_items),
            ("child", child_reqs, child_items),
        ] {
            let sys = match reqs[0].items.first() {
                Some(protocol::ConversationItem::System(s)) => s.content.as_str(),
                other => panic!("{label} missing system: {other:?}"),
            };
            assert!(!sys.contains("# Instruction files"), "{label}: {sys}");
            assert!(!sys.contains("REMOTE-DISABLED-STARTUP"), "{label}: {sys}");
            let env = reqs[0]
                .items
                .iter()
                .find_map(|i| match i {
                    protocol::ConversationItem::User(u) if i.is_environment_context() => {
                        Some(u.content.as_str())
                    }
                    _ => None,
                })
                .unwrap();
            assert!(
                env.contains("<shell>/remote/bin/bash</shell>"),
                "{label}: {env}"
            );
            assert!(env.contains("<os>unknown</os>"), "{label}: {env}");
            assert_eq!(
                count_discovery_reminders(&items, &ws.join("nested/AGENTS.md"), &[]),
                0,
                "{label}"
            );
        }

        child.shutdown().await.unwrap();
        root.shutdown().await.unwrap();
    }

    // Case 3: Remote overflow AGENTS.md paths are seeded in bridge and never re-reminded.
    {
        let repo = PathBuf::from("/remote/overflow_repo");
        let sub = repo.join("sub");
        let leaf = sub.join("leaf");
        let root_agents = repo.join("AGENTS.md");
        let sub_agents = sub.join("AGENTS.md");
        let leaf_agents = leaf.join("AGENTS.md");
        let sub_main = sub.join("main.rs");
        let leaf_mod = leaf.join("mod.rs");

        let discovery = MemFile::new("container")
            .insert(repo.join(".git/HEAD"), "ref: refs/heads/main\n")
            .insert(root_agents.clone(), "REMOTE-ROOT-SMALL\n")
            .insert(
                sub_agents.clone(),
                &format!("{}REMOTE-OVERFLOW-TAIL\n", "Z".repeat(40 * 1024)),
            )
            .insert(leaf_agents.clone(), "REMOTE-LEAF-RULE\n")
            .insert(sub_main.clone(), "pub fn main() {}\n")
            .insert(leaf_mod.clone(), "pub fn leaf() {}\n");
        let files = MemFile::new("container")
            .insert(sub_main.clone(), "pub fn main() {}\n")
            .insert(leaf_mod.clone(), "pub fn leaf() {}\n");

        let workspace =
            WorkspaceIdentity::new("container".into(), sub.clone(), vec![repo.clone()]).unwrap();
        let backends = ToolBackends {
            files,
            discovery_files: discovery,
            commands: Arc::new(NativeCommandBackend::new()),
        };
        let (root_sampler, root_probe) = scripted_handle(vec![
            tool_call_item("r1", "read_file", &sub_main),
            tool_call_item("r2", "read_file", &leaf_mod),
            tool_call_item("r3", "read_file", &leaf_mod),
            text_resp("done"),
        ]);
        let root = AgentHost::new_session_in_workspace(
            workspace.clone(),
            sampler_config(),
            Arc::new(tools::AtomicPermission::allow_all()),
            None,
            None,
            wiring()
                .with_backends(workspace, backends)
                .with_skill_roots(None, None, None)
                .with_storage(chat::SessionStorageLayout {
                    root: base.join("storage-overflow"),
                })
                .with_sampler_override(root_sampler),
        )
        .await
        .unwrap();

        assert_eq!(
            root.tool_bridge().unwrap().initial_agents_md_paths(),
            Some(std::collections::HashSet::from([
                root_agents.clone(),
                sub_agents.clone(),
            ]))
        );
        let rp = root.submit_prompt("read sub and leaf".into()).unwrap();
        assert!(matches!(
            rp.completion.await.unwrap(),
            shell::TurnOutcome::Completed { .. }
        ));

        let root_reqs = root_probe.captured_requests();
        let root_sys = match root_reqs[0].items.first() {
            Some(protocol::ConversationItem::System(s)) => s.content.as_str(),
            other => panic!("missing overflow root system: {other:?}"),
        };
        assert!(root_sys.contains("REMOTE-ROOT-SMALL"), "{root_sys}");
        assert!(!root_sys.contains("REMOTE-OVERFLOW-TAIL"), "{root_sys}");
        assert!(
            root_sys.contains("exceeded the startup inline budget"),
            "{root_sys}"
        );

        let items = root.items().await.unwrap();
        assert_eq!(
            count_discovery_reminders(&items, &leaf_agents, &["REMOTE-LEAF-RULE"]),
            1
        );
        assert_eq!(count_discovery_reminders(&items, &sub_agents, &[]), 0);
        assert_eq!(count_discovery_reminders(&items, &root_agents, &[]), 0);

        root.shutdown().await.unwrap();
    }
}
