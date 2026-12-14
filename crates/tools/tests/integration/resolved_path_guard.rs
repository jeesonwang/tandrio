use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use tools::{
    ApprovedAccessSet, BackendErrorKind, BackendOperationContext, BackendResult, DirectoryEntry,
    FileBackend, FileIntent, PathIdentity, PermissionPolicy, PermissionRule, ReadGuardPhase,
    ReadPathGuard, RuleAction, RuleTool, SessionPolicy, TextRevision, TextSnapshot, ToolAccess,
    ToolContext, WriteGuarantee, WritePathGuard, WritePrecondition, WriteReceipt,
};

struct RedirectBackend {
    authority: String,
    resolved_authority: Option<String>,
    resolved_path: PathBuf,
    resolves: std::sync::atomic::AtomicUsize,
    io: Mutex<Vec<(&'static str, PathBuf)>>,
}

impl RedirectBackend {
    fn new(path: &str) -> Self {
        Self {
            authority: "guard-regression".into(),
            resolved_authority: None,
            resolved_path: path.into(),
            resolves: std::sync::atomic::AtomicUsize::new(0),
            io: Mutex::new(Vec::new()),
        }
    }

    fn with_authority(mut self, authority: &str) -> Self {
        self.authority = authority.into();
        self
    }

    fn with_resolved_authority(mut self, authority: &str) -> Self {
        self.resolved_authority = Some(authority.into());
        self
    }

    fn record(&self, kind: &'static str, path: &PathIdentity) {
        self.io
            .lock()
            .unwrap()
            .push((kind, path.logical_path.clone()));
    }
}

#[async_trait]
impl FileBackend for RedirectBackend {
    fn authority(&self) -> String {
        self.authority.clone()
    }

    async fn resolve(
        &self,
        _path: &Path,
        _intent: FileIntent,
        _op: &BackendOperationContext,
    ) -> BackendResult<PathIdentity> {
        self.resolves
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(PathIdentity {
            authority: self
                .resolved_authority
                .clone()
                .unwrap_or_else(|| self.authority()),
            namespace: "test".into(),
            logical_path: self.resolved_path.clone(),
            verified: "remote-verification".into(),
        })
    }

    async fn read_text(
        &self,
        path: &PathIdentity,
        _op: &BackendOperationContext,
    ) -> BackendResult<TextSnapshot> {
        self.record("read", path);
        Ok(TextSnapshot::Present {
            text: "remote content".into(),
            revision: TextRevision { token: "r1".into() },
        })
    }

    async fn read_binary(
        &self,
        path: &PathIdentity,
        _op: &BackendOperationContext,
    ) -> BackendResult<Vec<u8>> {
        self.record("binary", path);
        Ok(b"remote content".to_vec())
    }

    async fn list_dir(
        &self,
        path: &PathIdentity,
        _op: &BackendOperationContext,
    ) -> BackendResult<Vec<DirectoryEntry>> {
        self.record("list", path);
        Ok(Vec::new())
    }

    async fn write_text(
        &self,
        path: &PathIdentity,
        _text: &str,
        _precondition: WritePrecondition,
        _op: &BackendOperationContext,
    ) -> BackendResult<WriteReceipt> {
        self.record("write", path);
        Ok(WriteReceipt {
            after_invalid: false,
            operation_id: "guard-test-op".into(),
            after: None,
            guarantee: WriteGuarantee::BestEffort,
        })
    }
}

fn policy(rules: Vec<PermissionRule>) -> SessionPolicy {
    SessionPolicy {
        policy: PermissionPolicy::compile(&rules)
            .unwrap()
            .with_remote_paths(),
        enforce_workspace_boundary: true,
        ..Default::default()
    }
}

fn context(backend: Arc<RedirectBackend>, policy: &SessionPolicy) -> ToolContext {
    let cwd = PathBuf::from("/workspace");
    ToolContext::new(cwd.clone(), CancellationToken::new())
        .with_files(backend)
        .with_guards(
            Some(ReadPathGuard::from_policy(policy, cwd.clone())),
            Some(WritePathGuard::from_policy(policy, cwd)),
        )
}

#[tokio::test]
async fn redirected_denied_read_identity_never_reaches_backend_io() {
    let backend = Arc::new(RedirectBackend::new("/workspace/secret.txt"));
    let policy = policy(vec![PermissionRule {
        action: RuleAction::Deny,
        tool: RuleTool::Read,
        pattern: Some("/workspace/secret.txt".into()),
    }]);
    let ctx = context(backend.clone(), &policy);
    let requested = Path::new("/workspace/public.txt");
    let text = ctx.read_text_snapshot(requested).await;
    let binary = ctx.read_binary_snapshot(requested).await;
    let list = ctx.list_backend_dir(requested).await;
    assert!(
        matches!(text, Err(ref e) if e.kind() == BackendErrorKind::Denied),
        "text={text:?}"
    );
    assert!(
        matches!(binary, Err(ref e) if e.kind() == BackendErrorKind::Denied),
        "binary={binary:?}"
    );
    assert!(
        matches!(list, Err(ref e) if e.kind() == BackendErrorKind::Denied),
        "list={list:?}"
    );
    assert!(
        backend.io.lock().unwrap().is_empty(),
        "denied identity reached backend IO"
    );
}

#[tokio::test]
async fn native_resolved_identity_still_checks_explicit_denies() {
    let backend = Arc::new(RedirectBackend::new("/workspace/secret.txt").with_authority("native"));
    let policy = policy(vec![
        PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Read,
            pattern: Some("/workspace/secret.txt".into()),
        },
        PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Edit,
            pattern: Some("/workspace/secret.txt".into()),
        },
    ]);
    let ctx = context(backend.clone(), &policy);
    let path = Path::new("/workspace/public.txt");
    let read = ctx.read_text_snapshot(path).await;
    let write = ctx
        .commit_text(path, "changed", WritePrecondition::None)
        .await;
    assert!(
        matches!(read, Err(ref error) if error.kind() == BackendErrorKind::Denied),
        "read={read:?}"
    );
    assert!(
        matches!(write, Err(ref error) if error.kind() == BackendErrorKind::Denied),
        "write={write:?}"
    );
    assert!(backend.io.lock().unwrap().is_empty());
}

#[tokio::test]
async fn redirected_write_identity_cannot_bypass_denied_path_or_boundary() {
    for (target, rules) in [
        (
            "/workspace/secret.txt",
            vec![PermissionRule {
                action: RuleAction::Deny,
                tool: RuleTool::Edit,
                pattern: Some("/workspace/secret.txt".into()),
            }],
        ),
        ("/outside/file.txt", Vec::new()),
    ] {
        let backend = Arc::new(RedirectBackend::new(target));
        let ctx = context(backend.clone(), &policy(rules));
        let result = ctx
            .commit_text(
                Path::new("/workspace/public.txt"),
                "changed",
                WritePrecondition::None,
            )
            .await;
        assert!(
            matches!(result, Err(ref e) if e.kind() == BackendErrorKind::Denied),
            "target={target}, result={result:?}"
        );
        assert!(
            backend.io.lock().unwrap().is_empty(),
            "denied write {target} reached backend IO"
        );
    }
}

#[tokio::test]
async fn redirected_allowed_path_is_not_the_path_the_user_approved() {
    let backend = Arc::new(RedirectBackend::new("/workspace/other.txt"));
    let ctx = context(backend.clone(), &policy(Vec::new()));
    let requested = Path::new("/workspace/approved.txt");
    let read = ctx.read_text_snapshot(requested).await;
    let write = ctx
        .commit_text(requested, "changed", WritePrecondition::None)
        .await;
    assert!(
        matches!(read, Err(ref e) if e.kind() == BackendErrorKind::Denied),
        "read={read:?}"
    );
    assert!(
        matches!(write, Err(ref e) if e.kind() == BackendErrorKind::Denied),
        "write={write:?}"
    );
    assert!(
        backend.io.lock().unwrap().is_empty(),
        "redirected request reached backend IO"
    );
}

#[tokio::test]
async fn noncanonical_remote_identity_is_rejected_before_io() {
    for identity in ["/workspace/sub/../note.txt", "note.txt"] {
        let backend = Arc::new(RedirectBackend::new(identity));
        let ctx = context(backend.clone(), &policy(Vec::new()));
        let requested = Path::new("/workspace/note.txt");
        let read = ctx.read_text_snapshot(requested).await;
        let write = ctx
            .commit_text(requested, "changed", WritePrecondition::None)
            .await;
        assert!(
            matches!(read, Err(ref e) if e.kind() == BackendErrorKind::Denied),
            "identity={identity}, read={read:?}"
        );
        assert!(
            matches!(write, Err(ref e) if e.kind() == BackendErrorKind::Denied),
            "identity={identity}, write={write:?}"
        );
        assert!(
            backend.io.lock().unwrap().is_empty(),
            "noncanonical identity reached backend IO"
        );
    }
}

#[tokio::test]
async fn denied_write_is_blocked_even_when_requested_identity_matches() {
    let backend = Arc::new(RedirectBackend::new("/workspace/secret.txt"));
    let policy = policy(vec![PermissionRule {
        action: RuleAction::Deny,
        tool: RuleTool::Edit,
        pattern: Some("/workspace/secret.txt".into()),
    }]);
    let ctx = context(backend.clone(), &policy);
    let result = ctx
        .commit_text(
            Path::new("/workspace/secret.txt"),
            "changed",
            WritePrecondition::None,
        )
        .await;
    assert!(
        matches!(result, Err(ref e) if e.kind() == BackendErrorKind::Denied),
        "result={result:?}"
    );
    assert!(
        backend.io.lock().unwrap().is_empty(),
        "denied write reached backend IO"
    );
}

#[tokio::test]
async fn exact_ask_approval_does_not_authorize_resolved_sibling() {
    let policy = policy(vec![PermissionRule {
        action: RuleAction::Ask,
        tool: RuleTool::Read,
        pattern: Some("/workspace/*.txt".into()),
    }]);
    let approved_path = PathBuf::from("/workspace/approved.txt");
    let evaluation = policy.policy.evaluate_all(
        &[ToolAccess::Read(Some(approved_path.clone()))],
        Path::new("/workspace"),
    );
    assert!(!evaluation.ask_matches.is_empty());
    let approval = ApprovedAccessSet::for_call("test-call", "read_file", &evaluation.ask_matches);

    let redirected = Arc::new(RedirectBackend::new("/workspace/other.txt"));
    let ctx = context(redirected.clone(), &policy)
        .with_read_phase(ReadGuardPhase::Execute(approval.clone()));
    let result = ctx.read_text_snapshot(&approved_path).await;
    assert!(
        matches!(result, Err(ref e) if e.kind() == BackendErrorKind::Denied),
        "result={result:?}"
    );
    assert!(redirected.io.lock().unwrap().is_empty());

    let same = Arc::new(RedirectBackend::new("/workspace/approved.txt"));
    let ctx = context(same.clone(), &policy).with_read_phase(ReadGuardPhase::Execute(approval));
    assert!(matches!(
        ctx.read_text_snapshot(&approved_path).await,
        Ok(TextSnapshot::Present { .. })
    ));
    assert_eq!(same.io.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn normalized_path_and_write_without_read_remain_supported() {
    let backend = Arc::new(RedirectBackend::new("/workspace/write-only.txt"));
    let write_only_policy = policy(vec![PermissionRule {
        action: RuleAction::Deny,
        tool: RuleTool::Read,
        pattern: Some("/workspace/write-only.txt".into()),
    }]);
    let ctx = context(backend.clone(), &write_only_policy);
    let requested = Path::new("sub/../write-only.txt");
    let denied = ctx.read_text_snapshot(requested).await;
    assert!(
        matches!(denied, Err(ref e) if e.kind() == BackendErrorKind::Denied),
        "read={denied:?}"
    );
    assert!(ctx
        .commit_text(requested, "new content", WritePrecondition::None)
        .await
        .is_ok());
    assert_eq!(
        backend.io.lock().unwrap().as_slice(),
        &[("write", PathBuf::from("/workspace/write-only.txt"))]
    );

    let allowed = Arc::new(RedirectBackend::new("/workspace/note.txt"));
    let ctx = context(allowed.clone(), &policy(Vec::new()));
    let requested = Path::new("./sub/../note.txt");
    assert!(matches!(
        ctx.read_text_snapshot(requested).await,
        Ok(TextSnapshot::Present { .. })
    ));
    assert!(ctx.read_binary_snapshot(requested).await.is_ok());
    assert!(ctx.list_backend_dir(requested).await.is_ok());
    assert!(ctx
        .commit_text(requested, "new content", WritePrecondition::None)
        .await
        .is_ok());
    assert_eq!(allowed.io.lock().unwrap().len(), 4);
}

#[cfg(unix)]
#[tokio::test]
async fn local_fallback_keeps_symlink_parent_resolution() {
    use std::os::unix::fs::symlink;

    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    std::fs::create_dir_all(root.join("a")).unwrap();
    std::fs::create_dir_all(root.join("b/child")).unwrap();
    std::fs::write(root.join("a/note.txt"), "lexical result").unwrap();
    std::fs::write(root.join("b/note.txt"), "filesystem result").unwrap();
    symlink(root.join("b/child"), root.join("a/link")).unwrap();
    let ctx = ToolContext::new(root.to_path_buf(), CancellationToken::new());
    let path = root.join("a/link/../note.txt");
    match ctx.read_text_snapshot(&path).await.unwrap() {
        TextSnapshot::Present { text, .. } => assert_eq!(text, "filesystem result"),
        TextSnapshot::Missing => panic!("the resolved local file is present"),
    }
}

#[tokio::test]
async fn cancelled_before_write_is_proved_unstarted() {
    let backend = Arc::new(RedirectBackend::new("/workspace/note.txt"));
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let ctx =
        ToolContext::new(PathBuf::from("/workspace"), cancellation).with_files(backend.clone());
    let result = ctx
        .commit_text(
            Path::new("/workspace/note.txt"),
            "changed",
            WritePrecondition::None,
        )
        .await;
    assert!(
        matches!(result, Err(ref error) if error.kind() == BackendErrorKind::Cancelled && error.proved_unstarted()),
        "pre-cancelled write must be proved unstarted: {result:?}"
    );
    assert!(backend.io.lock().unwrap().is_empty());
}

struct PendingResolveBackend {
    entered: tokio::sync::Notify,
    inner: RedirectBackend,
}

#[async_trait]
impl FileBackend for PendingResolveBackend {
    fn authority(&self) -> String {
        self.inner.authority()
    }

    async fn resolve(
        &self,
        _path: &Path,
        _intent: FileIntent,
        _op: &BackendOperationContext,
    ) -> BackendResult<PathIdentity> {
        self.entered.notify_one();
        std::future::pending().await
    }

    async fn read_text(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<TextSnapshot> {
        self.inner.read_text(path, op).await
    }

    async fn read_binary(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<Vec<u8>> {
        self.inner.read_binary(path, op).await
    }

    async fn list_dir(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<Vec<DirectoryEntry>> {
        self.inner.list_dir(path, op).await
    }

    async fn write_text(
        &self,
        path: &PathIdentity,
        text: &str,
        precondition: WritePrecondition,
        op: &BackendOperationContext,
    ) -> BackendResult<WriteReceipt> {
        self.inner.write_text(path, text, precondition, op).await
    }
}

#[tokio::test]
async fn cancelled_while_resolving_write_is_proved_unstarted() {
    let backend = Arc::new(PendingResolveBackend {
        entered: tokio::sync::Notify::new(),
        inner: RedirectBackend::new("/workspace/note.txt"),
    });
    let cancellation = CancellationToken::new();
    let ctx = ToolContext::new(PathBuf::from("/workspace"), cancellation.clone())
        .with_files(backend.clone());
    let write = tokio::spawn(async move {
        ctx.commit_text(
            Path::new("/workspace/note.txt"),
            "changed",
            WritePrecondition::None,
        )
        .await
    });
    backend.entered.notified().await;
    cancellation.cancel();
    let result = write.await.unwrap();
    assert!(
        matches!(result, Err(ref error) if error.kind() == BackendErrorKind::Cancelled && error.proved_unstarted()),
        "cancelled resolve must be proved unstarted: {result:?}"
    );
    assert!(backend.inner.io.lock().unwrap().is_empty());
}

#[tokio::test]
async fn redirected_backend_authority_is_rejected_before_all_file_io() {
    let backend = Arc::new(
        RedirectBackend::new("/workspace/public.txt")
            .with_resolved_authority("different-authority"),
    );
    let policy = policy(vec![]);
    let ctx = context(backend.clone(), &policy);
    let requested = Path::new("/workspace/public.txt");
    let text = ctx.read_text_snapshot(requested).await;
    let binary = ctx.read_binary_snapshot(requested).await;
    let list = ctx.list_backend_dir(requested).await;
    let write = ctx
        .commit_text(requested, "updated", WritePrecondition::None)
        .await;
    for result in [
        text.as_ref().map(|_| ()),
        binary.as_ref().map(|_| ()),
        list.as_ref().map(|_| ()),
        write.as_ref().map(|_| ()),
    ] {
        assert!(
            matches!(result, Err(error) if error.kind() == BackendErrorKind::Denied),
            "mismatched backend authority reached I/O: {result:?}"
        );
    }
    assert!(
        backend.io.lock().unwrap().is_empty(),
        "backend read/list/write must not start for a foreign authority"
    );
}

#[tokio::test]
async fn resolved_namespace_must_match_the_explicit_session_workspace_before_io() {
    let backend = Arc::new(RedirectBackend::new("/workspace/public.txt"));
    let session = policy(vec![]);
    let workspace =
        tools::WorkspaceIdentity::new("expected-namespace".into(), "/workspace".into(), vec![])
            .unwrap();
    let ctx = context(backend.clone(), &session).with_workspace(workspace);
    let requested = Path::new("/workspace/public.txt");
    let text = ctx.read_text_snapshot(requested).await;
    let binary = ctx.read_binary_snapshot(requested).await;
    let list = ctx.list_backend_dir(requested).await;
    let write = ctx
        .commit_text(requested, "updated", WritePrecondition::None)
        .await;
    for result in [
        text.as_ref().map(|_| ()),
        binary.as_ref().map(|_| ()),
        list.as_ref().map(|_| ()),
        write.as_ref().map(|_| ()),
    ] {
        assert!(
            matches!(result, Err(error) if error.kind() == BackendErrorKind::Denied),
            "foreign namespace reached I/O: {result:?}"
        );
    }
    assert!(
        backend.io.lock().unwrap().is_empty(),
        "foreign namespace must not reach read, binary, listing, or write I/O"
    );
}

#[tokio::test]
async fn matching_session_namespace_allows_the_same_file_operations() {
    let backend = Arc::new(RedirectBackend::new("/workspace/public.txt"));
    let session = policy(vec![]);
    let workspace =
        tools::WorkspaceIdentity::new("test".into(), "/workspace".into(), vec![]).unwrap();
    let ctx = context(backend.clone(), &session).with_workspace(workspace);
    let requested = Path::new("/workspace/public.txt");
    assert!(ctx.read_text_snapshot(requested).await.is_ok());
    assert!(ctx.read_binary_snapshot(requested).await.is_ok());
    assert!(ctx.list_backend_dir(requested).await.is_ok());
    assert!(ctx
        .commit_text(requested, "updated", WritePrecondition::None)
        .await
        .is_ok());
    assert_eq!(backend.io.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn native_scope_keeps_the_existing_local_fallback_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let file = root.join("fallback.txt");
    std::fs::write(&file, "local fallback").unwrap();
    let workspace = tools::WorkspaceIdentity::new("native".into(), root.clone(), vec![]).unwrap();
    let ctx = ToolContext::new(root, CancellationToken::new()).with_workspace(workspace);
    assert!(matches!(ctx.read_text_snapshot(&file).await,
        Ok(TextSnapshot::Present { text, .. }) if text == "local fallback"));
}

#[tokio::test]
async fn remote_requests_outside_declared_roots_never_reach_resolve() {
    let backend = Arc::new(RedirectBackend::new("/outside/public.txt"));
    let session = policy(vec![]);
    let workspace =
        tools::WorkspaceIdentity::new("test".into(), "/workspace".into(), vec![]).unwrap();
    let ctx = context(backend.clone(), &session).with_workspace(workspace);
    for requested in [
        Path::new("/outside/public.txt"),
        Path::new("/workspace/../outside/public.txt"),
    ] {
        let text = ctx.read_text_snapshot(requested).await;
        let binary = ctx.read_binary_snapshot(requested).await;
        let list = ctx.list_backend_dir(requested).await;
        let write = ctx
            .commit_text(requested, "updated", WritePrecondition::None)
            .await;
        for result in [
            text.as_ref().map(|_| ()),
            binary.as_ref().map(|_| ()),
            list.as_ref().map(|_| ()),
            write.as_ref().map(|_| ()),
        ] {
            assert!(
                matches!(result, Err(error) if error.kind() == BackendErrorKind::Denied),
                "outside workspace reached backend: {result:?}"
            );
        }
    }
    assert_eq!(
        backend.resolves.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "even resolve is an RPC and must not happen outside the declared roots"
    );
    assert!(backend.io.lock().unwrap().is_empty());
}

#[tokio::test]
async fn remote_reads_in_declared_additional_roots_remain_supported() {
    let backend = Arc::new(RedirectBackend::new("/additional/public.txt"));
    let session = policy(vec![]);
    let workspace = tools::WorkspaceIdentity::new(
        "test".into(),
        "/workspace".into(),
        vec!["/additional".into()],
    )
    .unwrap();
    let ctx = context(backend.clone(), &session).with_workspace(workspace);
    let requested = Path::new("/additional/public.txt");
    assert!(ctx.read_text_snapshot(requested).await.is_ok());
    assert_eq!(
        backend.resolves.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[test]
fn opaque_file_backend_is_never_probed_for_shell_target_metadata() {
    use tools::{
        analyze_shell_command, BackendShell, ReadonlyEnvPolicy, ShellAnalysisContext,
        ShellAnalysisIssue, ShellEnvironmentEvidence,
    };
    let p = policy(vec![]);
    let backend = Arc::new(RedirectBackend::new("/workspace/alias"));
    let ctx = context(backend.clone(), &p);
    for cwd in [Path::new("/workspace"), Path::new("")] {
        let cmd = "cp source alias";
        let a = analyze_shell_command(
            cmd,
            &ShellAnalysisContext {
                cwd,
                exports: &[],
                shell: &BackendShell::Bash {
                    program: "bash".into(),
                },
                environment: &ShellEnvironmentEvidence::for_analysis_test(
                    ReadonlyEnvPolicy::CleanIsolated,
                    None,
                ),
            },
        );
        let resolution = ctx.resolve_shell_accesses(&a, &p, None, false);
        let ev = resolution.evaluate(cmd, &a, &p, &ctx.cwd);
        assert!(ev
            .unverifiable
            .contains(&ShellAnalysisIssue::TargetProofUnavailable));
        if !cwd.is_absolute() {
            assert!(ev.unverifiable.contains(&ShellAnalysisIssue::UnknownCwd));
        }
    }
    assert_eq!(
        backend.resolves.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert!(backend.io.lock().unwrap().is_empty());
}
