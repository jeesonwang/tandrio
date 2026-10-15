use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use protocol::{ExecutionOwner, WorkspaceIdentity};
use sampler::{scripted_handle, EndpointUpdate};
use shell::{
    definition_fingerprint, AgentHost, ChildSessionConfig, ChildSessionFactory, ConfigRef,
    ConfigSourceRef, EventDeliveryPolicy, PersistedAgentDefinition, PersistedChildConfig,
    PersistedRouteSettings, PersistedSessionPolicy, RouteSnapshot, SessionInheritance,
    SessionWiring, ToolBackends,
};
use skills::{DiscoveryRoots, SkillsConfig};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tools::{
    workspace_mutations, BackendError, BackendErrorKind, BackendOperationContext, DiffLineKind,
    DirectoryEntry, DirectoryEntryKind, FileBackend, FileChangeCall, FileIntent,
    NativeCommandBackend, PathIdentity, PermissionPreview, SessionPolicy, TextRevision,
    TextSnapshot, Tool, ToolContext, ToolDisplayData, WriteGuarantee, WritePrecondition,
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
        })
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
        let logical = normalize(path);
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
    handle.extensions().reload_skills().expect("reload");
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
