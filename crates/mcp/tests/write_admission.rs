use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use mcp::{
    McpMessageTransport, McpNotificationStream, McpRpcError, McpSource, McpWorkspaceBackend,
    McpWorkspaceBinding,
};
use serde_json::{json, Value};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tools::{
    BackendErrorKind, BackendOperationContext, ExecutionOwner, FileBackend, PathIdentity,
    ReadGuardPhase, TextRevision, ToolContext, WritePrecondition,
};

#[derive(Clone, Copy)]
enum Behavior {
    BlockWrite,
    BlockRevision,
    FailWrite,
    MissingTarget,
}

struct Transport {
    behavior: Behavior,
    entered: Notify,
    release: Notify,
    writes: AtomicUsize,
    receipt: &'static str,
}

impl Transport {
    fn new(behavior: Behavior, receipt: &'static str) -> Self {
        Self {
            behavior,
            entered: Notify::new(),
            release: Notify::new(),
            writes: AtomicUsize::new(0),
            receipt,
        }
    }
}

#[async_trait]
impl McpMessageTransport for Transport {
    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        _cancel: CancellationToken,
    ) -> Result<Value, McpRpcError> {
        match method {
            "workspace/metadata" => Ok(json!({
                "verified": "verified",
                "logicalPath": params.unwrap()["path"]
            })),
            "workspace/read" if matches!(self.behavior, Behavior::MissingTarget) => {
                Ok(json!({"missing":true}))
            }
            "workspace/revision" if matches!(self.behavior, Behavior::MissingTarget) => {
                Ok(json!({"missing":true}))
            }
            "workspace/revision" => {
                if matches!(self.behavior, Behavior::BlockRevision) {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                Ok(json!({"revision":"r1"}))
            }
            "workspace/write" => {
                self.writes.fetch_add(1, Ordering::SeqCst);
                if matches!(self.behavior, Behavior::BlockWrite) {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                if matches!(self.behavior, Behavior::FailWrite) {
                    return Err(McpRpcError::new(-32603, "internal error", None));
                }
                Ok(json!({"operationId":self.receipt}))
            }
            _ => panic!("unexpected workspace method {method}"),
        }
    }

    async fn notify(&self, _: &str, _: Option<Value>) -> Result<(), McpRpcError> {
        Ok(())
    }

    fn notification_stream(&self) -> McpNotificationStream {
        Box::pin(futures::stream::pending())
    }
}

fn owner(session_id: &str) -> ExecutionOwner {
    ExecutionOwner {
        session_id: session_id.into(),
        executor_id: Some("executor".into()),
        turn_id: Some("turn".into()),
    }
}

fn operation(session_id: &str) -> BackendOperationContext {
    BackendOperationContext {
        owner: owner(session_id),
        cancel: CancellationToken::new(),
        phase: ReadGuardPhase::Preview,
    }
}

fn backend(namespace: &str, transport: Arc<Transport>) -> Arc<McpWorkspaceBackend> {
    let binding = McpWorkspaceBinding::new(
        namespace,
        "workspace/read",
        "workspace/write",
        "workspace/list",
        "workspace/binary",
        "workspace/metadata",
        "workspace/revision",
    );
    Arc::new(McpWorkspaceBackend::new(
        binding,
        transport,
        McpSource {
            server: "workspace-test".into(),
            session_id: "session-1".into(),
        },
    ))
}

fn identity(namespace: &str, path: &str) -> PathIdentity {
    PathIdentity {
        authority: format!("mcp:{namespace}"),
        namespace: namespace.into(),
        logical_path: PathBuf::from(path),
        verified: "verified".into(),
    }
}

async fn entered(transport: &Transport) {
    tokio::time::timeout(Duration::from_secs(2), transport.entered.notified())
        .await
        .expect("first operation never reached the gated method");
}

#[tokio::test]
async fn direct_write_alias_is_rejected_while_sent_and_after_caller_drop() {
    let namespace = "admission-direct-abort";
    let path = "/workspace/direct-drop.txt";
    let alias = "/workspace/child/../direct-drop.txt";
    let transport = Arc::new(Transport::new(Behavior::BlockWrite, "receipt"));
    let backend = backend(namespace, transport.clone());
    let first_backend = backend.clone();
    let first = tokio::spawn(async move {
        first_backend
            .write_text(
                &identity(namespace, path),
                "first",
                WritePrecondition::None,
                &operation("one"),
            )
            .await
    });
    entered(&transport).await;

    let during = tokio::time::timeout(
        Duration::from_millis(150),
        backend.write_text(
            &identity(namespace, alias),
            "second",
            WritePrecondition::None,
            &operation("two"),
        ),
    )
    .await;
    let during_conflict =
        matches!(during, Ok(Err(ref error)) if error.kind() == BackendErrorKind::Conflict);
    first.abort();
    let _ = first.await;
    let authority = format!("mcp:{namespace}");
    let quarantined = tools::workspace_mutations().is_quarantined(&authority, &PathBuf::from(path));
    let after = tokio::time::timeout(
        Duration::from_millis(150),
        backend.write_text(
            &identity(namespace, path),
            "third",
            WritePrecondition::None,
            &operation("three"),
        ),
    )
    .await;
    let after_conflict =
        matches!(after, Ok(Err(ref error)) if error.kind() == BackendErrorKind::Conflict);
    let writes = transport.writes.load(Ordering::SeqCst);
    assert!(during_conflict && quarantined && after_conflict && writes == 1,
        "sent write admitted another direct writer: during_conflict={during_conflict}, quarantined={quarantined}, after_conflict={after_conflict}, writes={writes}");
}

#[tokio::test]
async fn revision_is_inside_admission_and_presend_drop_releases_it() {
    let namespace = "admission-revision-abort";
    let path = "/workspace/preflight-drop.txt";
    let transport = Arc::new(Transport::new(Behavior::BlockRevision, "ok"));
    let backend = backend(namespace, transport.clone());
    let first_backend = backend.clone();
    let first = tokio::spawn(async move {
        first_backend
            .write_text(
                &identity(namespace, path),
                "first",
                WritePrecondition::CheckRevision(TextRevision { token: "r1".into() }),
                &operation("one"),
            )
            .await
    });
    entered(&transport).await;
    let during = tokio::time::timeout(
        Duration::from_millis(150),
        backend.write_text(
            &identity(namespace, path),
            "second",
            WritePrecondition::None,
            &operation("two"),
        ),
    )
    .await;
    let blocked = matches!(during, Err(_) | Ok(Err(_)));
    let writes_during = transport.writes.load(Ordering::SeqCst);
    first.abort();
    let _ = first.await;
    let authority = format!("mcp:{namespace}");
    let stale_quarantine =
        tools::workspace_mutations().is_quarantined(&authority, &PathBuf::from(path));
    let after = backend
        .write_text(
            &identity(namespace, path),
            "after",
            WritePrecondition::None,
            &operation("three"),
        )
        .await;
    let writes = transport.writes.load(Ordering::SeqCst);
    assert!(blocked && writes_during == 0 && !stale_quarantine && after.is_ok() && writes == 1,
        "revision must be serialized and unsent abort released: blocked={blocked}, writes_during={writes_during}, stale_quarantine={stale_quarantine}, after={after:?}, writes={writes}");
}

#[tokio::test]
async fn confirmed_write_receipt_does_not_clear_another_unknown() {
    let namespace = "admission-receipt-isolation";
    let path = "/workspace/receipt-isolation.txt";
    let other_id = "foreign-unconfirmed";
    let transport = Arc::new(Transport::new(Behavior::BlockWrite, other_id));
    let backend = backend(namespace, transport.clone());
    let files: Arc<dyn FileBackend> = backend;
    let context = ToolContext::new(PathBuf::from("/workspace"), CancellationToken::new())
        .with_files(files)
        .with_execution(owner("one"));
    let handle = tokio::spawn(async move {
        context
            .commit_text(&PathBuf::from(path), "first", WritePrecondition::None)
            .await
    });
    entered(&transport).await;
    let authority = format!("mcp:{namespace}");
    let target = PathBuf::from(path);
    tools::workspace_mutations().note_unconfirmed(&authority, &target, other_id, &owner("other"));
    transport.release.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("first write never completed")
        .expect("first write task panicked");
    let still_quarantined = tools::workspace_mutations().is_quarantined(&authority, &target);
    assert!(result.is_ok() && still_quarantined,
        "one receipt cannot settle another operation: result={result:?}, quarantined={still_quarantined}");
    assert!(tools::workspace_mutations().clear_rejected(&authority, &target, other_id));
    assert!(!tools::workspace_mutations().is_quarantined(&authority, &target));
}

#[test]
fn multiple_unknowns_on_a_path_require_separate_proofs() {
    let coordinator = tools::workspace_mutations();
    let authority = "mcp:admission-distinct-unknowns".to_string();
    let path = PathBuf::from("/workspace/multi-unknown.txt");
    coordinator.note_unconfirmed(&authority, &path, "first", &owner("one"));
    coordinator.note_unconfirmed(&authority, &path, "second", &owner("two"));
    assert!(coordinator.clear_rejected(&authority, &path, "second"));
    let first_still_unknown = coordinator.is_quarantined(&authority, &path);
    let first_cleared = coordinator.clear_rejected(&authority, &path, "first");
    assert!(
        first_still_unknown && first_cleared,
        "clearing the second result must not erase the first unknown"
    );
}

#[tokio::test]
async fn direct_backend_error_records_unknown_without_tool_context() {
    let namespace = "admission-direct-error";
    let path = "/workspace/direct-error.txt";
    let transport = Arc::new(Transport::new(Behavior::FailWrite, "unused"));
    let backend = backend(namespace, transport.clone());
    let first = backend
        .write_text(
            &identity(namespace, path),
            "first",
            WritePrecondition::None,
            &operation("one"),
        )
        .await;
    let authority = format!("mcp:{namespace}");
    let quarantined = tools::workspace_mutations().is_quarantined(&authority, &PathBuf::from(path));
    let second = backend
        .write_text(
            &identity(namespace, path),
            "second",
            WritePrecondition::None,
            &operation("two"),
        )
        .await;
    let writes = transport.writes.load(Ordering::SeqCst);
    assert!(
        matches!(first, Err(ref error) if error.kind() == BackendErrorKind::CommitUnknown)
            && quarantined
            && matches!(second, Err(ref error) if error.kind() == BackendErrorKind::Conflict)
            && writes == 1,
        "direct sent failure was not isolated: quarantined={quarantined}, writes={writes}"
    );
}

#[test]
fn ambiguous_legacy_ids_are_not_proof_for_any_one_operation() {
    let coordinator = tools::workspace_mutations();
    let authority = "mcp:admission-ambiguous-unknowns".to_string();
    let path = PathBuf::from("/workspace/ambiguous-unknown.txt");
    coordinator.note_unconfirmed(&authority, &path, "same", &owner("one"));
    coordinator.note_unconfirmed(&authority, &path, "same", &owner("two"));
    assert!(!coordinator.clear_rejected(&authority, &path, "same"));
    assert!(coordinator.is_quarantined(&authority, &path));

    let same_owner_path = PathBuf::from("/workspace/ambiguous-same-owner.txt");
    coordinator.note_unconfirmed(&authority, &same_owner_path, "same", &owner("one"));
    coordinator.note_unconfirmed(&authority, &same_owner_path, "same", &owner("one"));
    assert!(!coordinator.clear_rejected(&authority, &same_owner_path, "same"));
    assert!(coordinator.is_quarantined(&authority, &same_owner_path));
}

#[test]
fn empty_operation_id_and_a_cancelled_token_do_not_prove_someone_elses_stop() {
    let coordinator = tools::workspace_mutations();
    let authority = "mcp:admission-empty-id".to_string();
    let path = PathBuf::from("/workspace/unknown-empty-id.txt");
    coordinator.note_unconfirmed(&authority, &path, "", &owner("one"));
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(!coordinator.clear_proved_stop(&authority, &path, "", &cancel));
    assert!(coordinator.is_quarantined(&authority, &path));
}

#[test]
fn legacy_proof_cannot_clear_id_shared_with_a_tracked_write() {
    let coordinator = tools::workspace_mutations();
    let authority = "mcp:admission-tracked-legacy-id".to_string();
    let path = PathBuf::from("/workspace/tracked-and-legacy.txt");
    let tracked = coordinator
        .try_begin_tracked_write(&authority, &path, "shared-id", &owner("tracked"))
        .expect("fresh tracked path");
    coordinator.note_unconfirmed(&authority, &path, "shared-id", &owner("legacy"));
    assert!(
        !coordinator.clear_rejected(&authority, &path, "shared-id"),
        "an unqualified ID cannot distinguish tracked and legacy obligations"
    );
    assert!(coordinator.is_quarantined(&authority, &path));
    assert!(tracked.confirm());
    assert!(coordinator.clear_rejected(&authority, &path, "shared-id"));
    assert!(!coordinator.is_quarantined(&authority, &path));
}

#[tokio::test]
async fn malformed_revision_never_matches_an_empty_expected_token() {
    struct RevisionTransport {
        revision: Value,
        writes: AtomicUsize,
    }
    #[async_trait]
    impl McpMessageTransport for RevisionTransport {
        async fn request(
            &self,
            method: &str,
            _: Option<Value>,
            _: CancellationToken,
        ) -> Result<Value, McpRpcError> {
            match method {
                "workspace/revision" => Ok(self.revision.clone()),
                "workspace/write" => {
                    self.writes.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({"operationId":"confirmed"}))
                }
                _ => panic!("unexpected method {method}"),
            }
        }
        async fn notify(&self, _: &str, _: Option<Value>) -> Result<(), McpRpcError> {
            Ok(())
        }
        fn notification_stream(&self) -> McpNotificationStream {
            Box::pin(futures::stream::pending())
        }
    }

    for (index, response) in [
        json!({}),
        json!({"revision":null}),
        json!({"revision":0}),
        json!({"missing":true, "revision":""}),
    ]
    .into_iter()
    .enumerate()
    {
        let namespace = format!("admission-invalid-revision-{index}");
        let transport = Arc::new(RevisionTransport {
            revision: response,
            writes: AtomicUsize::new(0),
        });
        let binding = McpWorkspaceBinding::new(
            &namespace,
            "workspace/read",
            "workspace/write",
            "workspace/list",
            "workspace/binary",
            "workspace/metadata",
            "workspace/revision",
        );
        let backend = McpWorkspaceBackend::new(
            binding,
            transport.clone(),
            McpSource {
                server: "workspace-test".into(),
                session_id: "session-1".into(),
            },
        );
        let path = "/workspace/invalid-revision.txt";
        let result = backend
            .write_text(
                &identity(&namespace, path),
                "replacement",
                WritePrecondition::CheckRevision(TextRevision {
                    token: String::new(),
                }),
                &operation("one"),
            )
            .await;
        let quarantined = tools::workspace_mutations()
            .is_quarantined(&format!("mcp:{namespace}"), &PathBuf::from(path));
        assert!(matches!(result, Err(ref error) if error.kind() == BackendErrorKind::Io)
            && transport.writes.load(Ordering::SeqCst) == 0 && !quarantined,
            "malformed revision {index} must fail before writing: result={result:?}, writes={}, quarantined={quarantined}",
            transport.writes.load(Ordering::SeqCst));
    }

    let namespace = "admission-valid-empty-revision";
    let transport = Arc::new(RevisionTransport {
        revision: json!({"revision":""}),
        writes: AtomicUsize::new(0),
    });
    let binding = McpWorkspaceBinding::new(
        namespace,
        "workspace/read",
        "workspace/write",
        "workspace/list",
        "workspace/binary",
        "workspace/metadata",
        "workspace/revision",
    );
    let backend = McpWorkspaceBackend::new(
        binding,
        transport.clone(),
        McpSource {
            server: "workspace-test".into(),
            session_id: "session-1".into(),
        },
    );
    let result = backend
        .write_text(
            &identity(namespace, "/workspace/empty-revision.txt"),
            "replacement",
            WritePrecondition::CheckRevision(TextRevision {
                token: String::new(),
            }),
            &operation("one"),
        )
        .await;
    assert!(
        result.is_ok() && transport.writes.load(Ordering::SeqCst) == 1,
        "a present empty string remains a token: {result:?}"
    );
}

#[tokio::test]
async fn revision_missing_flag_must_be_boolean_when_present() {
    struct RevisionFlagTransport {
        response: Value,
        writes: AtomicUsize,
    }
    #[async_trait]
    impl McpMessageTransport for RevisionFlagTransport {
        async fn request(
            &self,
            method: &str,
            _: Option<Value>,
            _: CancellationToken,
        ) -> Result<Value, McpRpcError> {
            match method {
                "workspace/revision" => Ok(self.response.clone()),
                "workspace/write" => {
                    self.writes.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({"operationId":"confirmed"}))
                }
                _ => panic!("unexpected method {method}"),
            }
        }
        async fn notify(&self, _: &str, _: Option<Value>) -> Result<(), McpRpcError> {
            Ok(())
        }
        fn notification_stream(&self) -> McpNotificationStream {
            Box::pin(futures::stream::pending())
        }
    }

    let cases = [
        (json!({"revision":"", "missing":null}), false),
        (json!({"revision":"", "missing":"false"}), false),
        (json!({"revision":"", "missing":0}), false),
        (json!({"revision":"", "missing":false}), true),
        (json!({"revision":""}), true),
    ];
    let mut wrong = Vec::new();
    for (index, (response, valid)) in cases.into_iter().enumerate() {
        let namespace = format!("admission-revision-missing-flag-{index}");
        let transport = Arc::new(RevisionFlagTransport {
            response,
            writes: AtomicUsize::new(0),
        });
        let binding = McpWorkspaceBinding::new(
            &namespace,
            "workspace/read",
            "workspace/write",
            "workspace/list",
            "workspace/binary",
            "workspace/metadata",
            "workspace/revision",
        );
        let backend = McpWorkspaceBackend::new(
            binding,
            transport.clone(),
            McpSource {
                server: "workspace-test".into(),
                session_id: "session-1".into(),
            },
        );
        let path = "/workspace/revision-flag.txt";
        let result = backend
            .write_text(
                &identity(&namespace, path),
                "replacement",
                WritePrecondition::CheckRevision(TextRevision {
                    token: String::new(),
                }),
                &operation("one"),
            )
            .await;
        let writes = transport.writes.load(Ordering::SeqCst);
        let quarantined = tools::workspace_mutations()
            .is_quarantined(&format!("mcp:{namespace}"), &PathBuf::from(path));
        let correct = if valid {
            result.is_ok() && writes == 1 && !quarantined
        } else {
            matches!(result, Err(ref error) if error.kind() == BackendErrorKind::Io)
                && writes == 0
                && !quarantined
        };
        if !correct {
            wrong.push((index, result, writes, quarantined));
        }
    }
    assert!(
        wrong.is_empty(),
        "invalid missing flags must fail before the write: {wrong:?}"
    );
}

// Models an existing third-party wrapper compiled before write tracking was
// added: it forwards operations but has no special capability forwarding.
struct LegacyForwarder {
    inner: Arc<dyn FileBackend>,
}

#[async_trait]
impl FileBackend for LegacyForwarder {
    fn authority(&self) -> tools::BackendAuthorityId {
        self.inner.authority()
    }
    async fn resolve(
        &self,
        path: &std::path::Path,
        intent: tools::FileIntent,
        op: &BackendOperationContext,
    ) -> tools::BackendResult<PathIdentity> {
        self.inner.resolve(path, intent, op).await
    }
    async fn read_text(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> tools::BackendResult<tools::TextSnapshot> {
        self.inner.read_text(path, op).await
    }
    async fn write_text(
        &self,
        path: &PathIdentity,
        text: &str,
        precondition: WritePrecondition,
        op: &BackendOperationContext,
    ) -> tools::BackendResult<tools::WriteReceipt> {
        self.inner.write_text(path, text, precondition, op).await
    }
    async fn read_binary(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> tools::BackendResult<Vec<u8>> {
        self.inner.read_binary(path, op).await
    }
    async fn list_dir(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> tools::BackendResult<Vec<tools::DirectoryEntry>> {
        self.inner.list_dir(path, op).await
    }
}

#[tokio::test]
async fn legacy_wrapper_success_cannot_clear_another_unknown() {
    let namespace = "admission-legacy-wrapper-success";
    let path = PathBuf::from("/workspace/legacy-wrapper.txt");
    let other_id = "other-unknown";
    let transport = Arc::new(Transport::new(Behavior::BlockWrite, other_id));
    let inner: Arc<dyn FileBackend> = backend(namespace, transport.clone());
    let wrapped: Arc<dyn FileBackend> = Arc::new(LegacyForwarder { inner });
    let ctx = ToolContext::new(PathBuf::from("/workspace"), CancellationToken::new())
        .with_files(wrapped)
        .with_execution(owner("first"));
    let target = path.clone();
    let task = tokio::spawn(async move {
        ctx.commit_text(&target, "first", WritePrecondition::None)
            .await
    });
    entered(&transport).await;
    let authority = format!("mcp:{namespace}");
    tools::workspace_mutations().note_unconfirmed(&authority, &path, other_id, &owner("other"));
    transport.release.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        result.is_ok(),
        "the tracked write has a real success receipt: {result:?}"
    );
    assert!(
        tools::workspace_mutations().is_quarantined(&authority, &path),
        "an unforwarding wrapper let one receipt clear another unknown"
    );
    assert!(tools::workspace_mutations().clear_rejected(&authority, &path, other_id));
    assert!(!tools::workspace_mutations().is_quarantined(&authority, &path));
}

#[tokio::test]
async fn legacy_wrapper_preserves_recorded_marker_on_unknown() {
    let namespace = "admission-legacy-wrapper-error";
    let path = PathBuf::from("/workspace/legacy-wrapper-error.txt");
    let transport = Arc::new(Transport::new(Behavior::FailWrite, "unused"));
    let inner: Arc<dyn FileBackend> = backend(namespace, transport.clone());
    let wrapped: Arc<dyn FileBackend> = Arc::new(LegacyForwarder { inner });
    let ctx = ToolContext::new(PathBuf::from("/workspace"), CancellationToken::new())
        .with_files(wrapped)
        .with_execution(owner("first"));
    let result = ctx
        .commit_text(&path, "first", WritePrecondition::None)
        .await;
    let authority = format!("mcp:{namespace}");
    let tracked = tools::workspace_mutations().is_quarantined(&authority, &path);
    assert!(
        matches!(result, Err(ref error) if error.kind() == BackendErrorKind::CommitUnknown
        && error.quarantine_recorded())
            && tracked
            && transport.writes.load(Ordering::SeqCst) == 1,
        "unknown through a legacy wrapper must carry its existing owner, got {result:?}"
    );
}

#[tokio::test]
async fn proved_unstarted_result_cannot_clear_another_unknown() {
    struct UnstartedBackend {
        entered: Notify,
        release: Notify,
    }
    #[async_trait]
    impl FileBackend for UnstartedBackend {
        fn authority(&self) -> String {
            "legacy:unstarted-concurrent".into()
        }
        async fn resolve(
            &self,
            path: &std::path::Path,
            _: tools::FileIntent,
            _: &BackendOperationContext,
        ) -> tools::BackendResult<PathIdentity> {
            Ok(PathIdentity {
                authority: self.authority(),
                namespace: "legacy".into(),
                logical_path: path.to_path_buf(),
                verified: "verified".into(),
            })
        }
        async fn read_text(
            &self,
            _: &PathIdentity,
            _: &BackendOperationContext,
        ) -> tools::BackendResult<tools::TextSnapshot> {
            unreachable!()
        }
        async fn write_text(
            &self,
            _: &PathIdentity,
            _: &str,
            _: WritePrecondition,
            _: &BackendOperationContext,
        ) -> tools::BackendResult<tools::WriteReceipt> {
            self.entered.notify_one();
            self.release.notified().await;
            let mut error = tools::BackendError::cancelled_before_start();
            // Different transactions may reuse an unqualified backend ID.
            error.operation_id = Some("other-unknown".into());
            Err(error)
        }
        async fn read_binary(
            &self,
            _: &PathIdentity,
            _: &BackendOperationContext,
        ) -> tools::BackendResult<Vec<u8>> {
            unreachable!()
        }
        async fn list_dir(
            &self,
            _: &PathIdentity,
            _: &BackendOperationContext,
        ) -> tools::BackendResult<Vec<tools::DirectoryEntry>> {
            unreachable!()
        }
    }
    let backend = Arc::new(UnstartedBackend {
        entered: Notify::new(),
        release: Notify::new(),
    });
    let cancel = CancellationToken::new();
    let path = PathBuf::from("/workspace/other-unknown.txt");
    let ctx = ToolContext::new(PathBuf::from("/workspace"), cancel.clone())
        .with_files(backend.clone())
        .with_execution(owner("first"));
    let target = path.clone();
    let task = tokio::spawn(async move {
        ctx.commit_text(&target, "unused", WritePrecondition::None)
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), backend.entered.notified())
        .await
        .unwrap();
    let authority = backend.authority();
    tools::workspace_mutations().note_unconfirmed(
        &authority,
        &path,
        "other-unknown",
        &owner("other"),
    );
    cancel.cancel();
    backend.release.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(result, Err(ref error) if error.proved_unstarted()));
    assert!(
        tools::workspace_mutations().is_quarantined(&authority, &path),
        "this request's pre-start cancel cannot settle a different unknown operation"
    );
    assert!(tools::workspace_mutations().clear_rejected(&authority, &path, "other-unknown"));
}

#[tokio::test]
async fn legacy_success_receipt_cannot_clear_another_concurrent_unknown() {
    struct LegacyRace {
        first_entered: Notify,
        release_first: Notify,
        calls: AtomicUsize,
    }
    #[async_trait]
    impl FileBackend for LegacyRace {
        fn authority(&self) -> String {
            "legacy:concurrent-receipt".into()
        }
        async fn resolve(
            &self,
            path: &std::path::Path,
            _: tools::FileIntent,
            _: &BackendOperationContext,
        ) -> tools::BackendResult<PathIdentity> {
            Ok(PathIdentity {
                authority: self.authority(),
                namespace: "legacy".into(),
                logical_path: path.to_path_buf(),
                verified: "verified".into(),
            })
        }
        async fn read_text(
            &self,
            _: &PathIdentity,
            _: &BackendOperationContext,
        ) -> tools::BackendResult<tools::TextSnapshot> {
            unreachable!()
        }
        async fn write_text(
            &self,
            _: &PathIdentity,
            text: &str,
            _: WritePrecondition,
            op: &BackendOperationContext,
        ) -> tools::BackendResult<tools::WriteReceipt> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if text == "first" {
                self.first_entered.notify_one();
                self.release_first.notified().await;
                Ok(tools::WriteReceipt {
                    after_invalid: false,
                    operation_id: "shared-id".into(),
                    after: None,
                    guarantee: tools::WriteGuarantee::BestEffort,
                })
            } else {
                Err(tools::BackendError::commit_unknown(
                    "shared-id",
                    op.owner.clone(),
                    "write outcome uncertain",
                ))
            }
        }
        async fn read_binary(
            &self,
            _: &PathIdentity,
            _: &BackendOperationContext,
        ) -> tools::BackendResult<Vec<u8>> {
            unreachable!()
        }
        async fn list_dir(
            &self,
            _: &PathIdentity,
            _: &BackendOperationContext,
        ) -> tools::BackendResult<Vec<tools::DirectoryEntry>> {
            unreachable!()
        }
    }
    let backend = Arc::new(LegacyRace {
        first_entered: Notify::new(),
        release_first: Notify::new(),
        calls: AtomicUsize::new(0),
    });
    let path = PathBuf::from("/workspace/legacy-concurrent.txt");
    let first_ctx = ToolContext::new(PathBuf::from("/workspace"), CancellationToken::new())
        .with_files(backend.clone())
        .with_execution(owner("first"));
    let target = path.clone();
    let first = tokio::spawn(async move {
        first_ctx
            .commit_text(&target, "first", WritePrecondition::None)
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), backend.first_entered.notified())
        .await
        .unwrap();
    let second_ctx = ToolContext::new(PathBuf::from("/workspace"), CancellationToken::new())
        .with_files(backend.clone())
        .with_execution(owner("second"));
    let second = second_ctx
        .commit_text(&path, "second", WritePrecondition::None)
        .await;
    let authority = backend.authority();
    assert!(matches!(second, Err(ref error) if error.kind() == BackendErrorKind::CommitUnknown));
    assert!(tools::workspace_mutations().is_quarantined(&authority, &path));
    backend.release_first.notify_one();
    let first = tokio::time::timeout(Duration::from_secs(2), first)
        .await
        .unwrap()
        .unwrap();
    assert!(first.is_ok() && backend.calls.load(Ordering::SeqCst) == 2);
    assert!(
        tools::workspace_mutations().is_quarantined(&authority, &path),
        "a success receipt cannot settle a different concurrent unknown even when IDs match"
    );
    assert!(tools::workspace_mutations().clear_rejected(&authority, &path, "shared-id"));
}

#[tokio::test]
async fn client_and_mcp_missing_target_supports_conditional_create_and_guards_existing() {
    use tools::{
        validate_edit_precondition, EditGuardError, EditOpKind, EditPrecondition, FileReadPathMode,
        FileReadState,
    };

    let namespace = "missing-with-create";
    let path = "/workspace/new.txt";
    let transport = Arc::new(Transport::new(Behavior::MissingTarget, "created-receipt"));
    let backend_with_check = backend(namespace, transport.clone());
    assert!(backend_with_check.supports_conditional_create());
    let ctx = ToolContext::new(PathBuf::from("/workspace"), CancellationToken::new())
        .with_files(backend_with_check.clone())
        .with_file_reads(FileReadPathMode::Logical, FileReadState::default());
    let checked =
        validate_edit_precondition(&ctx, PathBuf::from(path).as_path(), EditOpKind::WriteFile)
            .await
            .unwrap();
    assert_eq!(checked, EditPrecondition::Missing);
    let receipt = backend_with_check
        .write_text(
            &identity(namespace, path),
            "created bytes",
            WritePrecondition::CreateIfAbsent,
            &operation("missing-target"),
        )
        .await
        .unwrap();
    assert_eq!(receipt.operation_id, "created-receipt");
    assert_eq!(transport.writes.load(Ordering::SeqCst), 1);

    // If the target already exists at write time, CreateIfAbsent fails with Conflict.
    let existing_transport = Arc::new(Transport::new(Behavior::FailWrite, "unexpected"));
    let existing_backend = backend("existing-target", existing_transport.clone());
    let conflict = existing_backend
        .write_text(
            &identity("existing-target", path),
            "overwrite",
            WritePrecondition::CreateIfAbsent,
            &operation("existing-target"),
        )
        .await
        .unwrap_err();
    assert_eq!(conflict.kind(), BackendErrorKind::Conflict);
    assert_eq!(existing_transport.writes.load(Ordering::SeqCst), 0);

    // Without either revision_method or read_method, conditional create is unsupported.
    let unguarded_binding = McpWorkspaceBinding::new(
        "missing-without-create",
        "",
        "workspace/write",
        "workspace/list",
        "workspace/binary",
        "workspace/metadata",
        "",
    );
    let unguarded_transport = Arc::new(Transport::new(Behavior::MissingTarget, "unexpected"));
    let unguarded_backend = Arc::new(McpWorkspaceBackend::new(
        unguarded_binding,
        unguarded_transport.clone(),
        McpSource {
            server: "workspace-test".into(),
            session_id: "session-1".into(),
        },
    ));
    assert!(!unguarded_backend.supports_conditional_create());
    let unguarded_ctx = ToolContext::new(PathBuf::from("/workspace"), CancellationToken::new())
        .with_files(unguarded_backend.clone())
        .with_file_reads(FileReadPathMode::Logical, FileReadState::default());
    let err = validate_edit_precondition(
        &unguarded_ctx,
        PathBuf::from(path).as_path(),
        EditOpKind::WriteFile,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        &err,
        EditGuardError::Backend(err) if err.kind() == BackendErrorKind::Unsupported
    ));
    let err = unguarded_backend
        .write_text(
            &identity("missing-without-create", path),
            "unexpected bytes",
            WritePrecondition::CreateIfAbsent,
            &operation("missing-without-create"),
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind(), BackendErrorKind::Unsupported);
    assert_eq!(unguarded_transport.writes.load(Ordering::SeqCst), 0);
}
