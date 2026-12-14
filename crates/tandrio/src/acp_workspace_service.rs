//! Private workspace RPC service. Deployment flags, never request labels, grant access.
//! No model tools, shell execution, credentials, or user configuration are loaded.
use base64::Engine;
use clap::Parser;
use rmcp::{
    model::{CustomRequest, CustomResult, ErrorCode, ServerInfo},
    service::RequestContext,
    RoleServer, ServiceExt,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    future::Future,
    io,
    path::PathBuf,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, ReadBuf};
use tokio_util::sync::CancellationToken;
use tools::{
    workspace_mutations, BackendError, BackendErrorKind, BackendOperationContext,
    DirectoryEntryKind, ExecutionOwner, FileBackend, FileIntent, NativeFileBackend,
    PermissionPolicy, ReadGuardPhase, SessionPolicy, TextSnapshot, WorkspaceIdentity,
    WritePrecondition,
};

pub const READ: &str = "tandrio_workspace/read";
pub const WRITE: &str = "tandrio_workspace/write";
pub const DIRECTORY: &str = "tandrio_workspace/directory";
pub const BINARY: &str = "tandrio_workspace/binary";
pub const METADATA: &str = "tandrio_workspace/metadata";
pub const REVISION: &str = "tandrio_workspace/revision";

#[derive(Parser)]
#[command(name = "tandrio-acp-workspace")]
pub struct WorkspaceServiceArgs {
    #[arg(long)]
    namespace: String,
    /// Trusted service-host roots; repeat for additional roots. Absolute directories only.
    #[arg(long = "root", required = true)]
    roots: Vec<PathBuf>,
    /// Writable subset of roots. Omitted means read-only.
    #[arg(long = "write-root")]
    write_roots: Vec<PathBuf>,
    #[arg(long, default_value_t = 2 * 1024 * 1024, value_parser = clap::value_parser!(u32).range(1..=33554432))]
    max_content_bytes: u32,
    #[arg(long, default_value_t = 4096, value_parser = clap::value_parser!(u32).range(1..=65536))]
    max_directory_entries: u32,
    /// No-progress timeout; defaults to the ACP deployment deadline.
    #[arg(long, default_value_t = 30000, value_parser = clap::value_parser!(u32).range(10..=300000))]
    output_no_progress_ms: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Params {
    namespace: String,
    // Correlation only. Neither this string nor a metadata proof grants authority.
    session_id: String,
    path: PathBuf,
    #[serde(default)]
    intent: Option<String>,
    #[serde(default)]
    text: Option<String>,
}

struct WorkspaceServer {
    namespace: String,
    requests: Arc<RequestOwners>,
    reads: NativeFileBackend,
    writes: Option<NativeFileBackend>,
    write_roots: Vec<PathBuf>,
    max_content_bytes: usize,
    max_result_bytes: usize,
    permit: Arc<tokio::sync::Semaphore>,
}

fn invalid() -> rmcp::ErrorData {
    rmcp::ErrorData::invalid_params("invalid workspace request", None)
}
fn denied() -> rmcp::ErrorData {
    rmcp::ErrorData::new(ErrorCode(-32002), "workspace access denied", None)
}
fn limited() -> rmcp::ErrorData {
    rmcp::ErrorData::new(ErrorCode(-32000), "workspace resource limit exceeded", None)
}
fn backend_error(error: BackendError) -> rmcp::ErrorData {
    // Never echo paths, text, parser input, OS diagnostics or private state.
    match error.kind() {
        BackendErrorKind::Denied => denied(),
        BackendErrorKind::Cancelled => rmcp::ErrorData::new(ErrorCode(-32800), "cancelled", None),
        BackendErrorKind::NotFound => {
            rmcp::ErrorData::new(ErrorCode(-32002), "workspace entry not found", None)
        }
        BackendErrorKind::Unsupported => limited(),
        BackendErrorKind::Conflict => {
            rmcp::ErrorData::new(ErrorCode(-32000), "workspace revision conflict", None)
        }
        _ => rmcp::ErrorData::internal_error("workspace operation failed", None),
    }
}
fn canonical_roots(paths: Vec<PathBuf>) -> Result<Vec<PathBuf>, &'static str> {
    let mut roots = Vec::new();
    for path in paths {
        if !path.is_absolute() {
            return Err("roots must be absolute directories");
        }
        let path = path.canonicalize().map_err(|_| "root is unavailable")?;
        if !path.is_dir() {
            return Err("root is not a directory");
        }
        if !roots.contains(&path) {
            roots.push(path);
        }
    }
    Ok(roots)
}
fn make_backend(
    namespace: &str,
    roots: &[PathBuf],
    bytes: usize,
    entries: usize,
    source: Option<&NativeFileBackend>,
) -> Result<NativeFileBackend, &'static str> {
    let workspace = WorkspaceIdentity::new(namespace.into(), roots[0].clone(), roots[1..].to_vec())
        .map_err(|_| "invalid workspace roots")?;
    let policy = SessionPolicy {
        policy: PermissionPolicy::compile(&tools::default_sensitive_rules())
            .map_err(|_| "invalid service policy")?,
        ..SessionPolicy::default()
    };
    let backend = NativeFileBackend::new(
        workspace,
        policy,
        workspace_mutations().lock_for(&"native".into()),
    )
    .with_read_limits(bytes, entries);
    match source {
        Some(source) => backend.with_pinned_roots_from(source),
        None => backend.with_pinned_roots(),
    }
    .map_err(|_| "workspace roots could not be pinned")
}
impl WorkspaceServer {
    fn new(args: WorkspaceServiceArgs) -> Result<Self, &'static str> {
        if args.namespace.is_empty()
            || args.namespace.len() > 128
            || !args
                .namespace
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:".contains(&byte))
        {
            return Err("invalid namespace");
        }
        let roots = canonical_roots(args.roots)?;
        if roots.is_empty() {
            return Err("at least one root is required");
        }
        let writable = canonical_roots(args.write_roots)?;
        if writable
            .iter()
            .any(|path| !roots.iter().any(|root| path.starts_with(root)))
        {
            return Err("write root is outside trusted roots");
        }
        let bytes = args.max_content_bytes as usize;
        let entries = args.max_directory_entries as usize;
        let reads = make_backend(&args.namespace, &roots, bytes, entries, None)?;
        let writes = if writable.is_empty() {
            None
        } else {
            Some(make_backend(
                &args.namespace,
                &writable,
                bytes,
                entries,
                Some(&reads),
            )?)
        };
        Ok(Self {
            requests: Arc::default(),
            reads,
            writes,
            write_roots: writable,
            namespace: args.namespace,
            max_content_bytes: bytes,
            max_result_bytes: bytes.saturating_mul(6).saturating_add(1024),
            permit: Arc::new(tokio::sync::Semaphore::new(1)),
        })
    }

    async fn dispatch(
        &self,
        request: CustomRequest,
        cancel: CancellationToken,
    ) -> Result<CustomResult, rmcp::ErrorData> {
        if !matches!(
            request.method.as_str(),
            READ | WRITE | DIRECTORY | BINARY | METADATA | REVISION
        ) {
            return Err(rmcp::ErrorData::new(
                ErrorCode::METHOD_NOT_FOUND,
                "unknown workspace method",
                None,
            ));
        }
        let mut params: Params =
            serde_json::from_value(request.params.ok_or_else(invalid)?).map_err(|_| invalid())?;
        if params.namespace != self.namespace {
            return Err(denied());
        }
        if params.session_id.is_empty()
            || params.session_id.len() > 256
            || !params.path.is_absolute()
            || params.path.to_str().is_none_or(|path| path.len() > 4096)
        {
            return Err(invalid());
        }
        if params
            .text
            .as_ref()
            .is_some_and(|text| text.len() > self.max_content_bytes)
        {
            return Err(limited());
        }
        if request.method != METADATA && params.intent.is_some()
            || request.method != WRITE && params.text.is_some()
        {
            return Err(invalid());
        }
        params.path = protocol::workspace::normalize_lexically(&params.path);
        // Bound retained operation/results and allow cancellation while waiting for admission.
        let _permit = tokio::select! { biased; _ = cancel.cancelled() => return Err(backend_error(BackendError::cancelled())), permit = self.permit.acquire() => permit.map_err(|_| limited())? };
        let op = BackendOperationContext {
            owner: ExecutionOwner {
                session_id: "workspace-service".into(),
                executor_id: None,
                turn_id: None,
            },
            cancel,
            phase: ReadGuardPhase::Preview,
        };
        let intent = if request.method == WRITE {
            FileIntent::Write
        } else if request.method == METADATA {
            match params.intent.as_deref() {
                Some("read") => FileIntent::Read,
                Some("write") => FileIntent::Write,
                _ => return Err(invalid()),
            }
        } else {
            FileIntent::Read
        };
        // Route by logical path, never by operation intent. A pinned write
        // subroot remains the SAME file authority for before/revision/commit/
        // after even when an ordinary directory is renamed and replaced.
        let in_write_root = self
            .write_roots
            .iter()
            .any(|root| params.path.starts_with(root));
        let files = if in_write_root {
            self.writes.as_ref().ok_or_else(denied)?
        } else if intent == FileIntent::Write {
            return Err(denied());
        } else {
            &self.reads
        };
        // Resolve on every operation. Never trust a prior metadata result supplied by the peer.
        // The write backend is itself anchored ONLY to write roots, not broad read roots.
        let identity = files
            .resolve(&params.path, intent, &op)
            .await
            .map_err(backend_error)?;
        let value = match request.method.as_str() {
            METADATA => json!({"verified":identity.verified,"logicalPath":identity.logical_path}),
            READ => snapshot(
                files
                    .read_text(&identity, &op)
                    .await
                    .map_err(backend_error)?,
            ),
            REVISION => match files
                .read_text(&identity, &op)
                .await
                .map_err(backend_error)?
            {
                TextSnapshot::Missing => json!({"missing":true}),
                TextSnapshot::Present { revision, .. } => json!({"revision":revision.token}),
            },
            BINARY => {
                let bytes = files
                    .read_binary(&identity, &op)
                    .await
                    .map_err(backend_error)?;
                json!({"bytes":base64::engine::general_purpose::STANDARD.encode(bytes)})
            }
            DIRECTORY => match files.list_dir(&identity, &op).await {
                Ok(entries) => {
                    // Cap wire expansion too; path lengths can exceed the entry count budget.
                    let mut used = 32usize;
                    let mut result = Vec::new();
                    for entry in entries {
                        let path = entry.path.to_str().ok_or_else(invalid)?;
                        used = used
                            .checked_add(path.len().saturating_mul(6).saturating_add(64))
                            .ok_or_else(limited)?;
                        if used > self.max_result_bytes {
                            return Err(limited());
                        }
                        let kind = match entry.kind {
                            DirectoryEntryKind::File => "file",
                            DirectoryEntryKind::Directory => "directory",
                            DirectoryEntryKind::Symlink => "symlink",
                        };
                        result.push(json!({"path":path,"kind":kind}));
                    }
                    json!({"entries":result})
                }
                Err(error) if error.kind() == BackendErrorKind::NotFound => {
                    json!({"missing": true})
                }
                Err(error) => return Err(backend_error(error)),
            },
            WRITE => {
                let text = params.text.as_deref().ok_or_else(invalid)?;
                let receipt = files
                    .write_text(&identity, text, WritePrecondition::None, &op)
                    .await
                    .map_err(backend_error)?;
                let mut value = receipt.after.map(snapshot).unwrap_or_else(|| json!({}));
                value
                    .as_object_mut()
                    .expect("snapshot object")
                    .insert("operationId".into(), json!(receipt.operation_id));
                value
            }
            _ => unreachable!(),
        };
        if op.cancel.is_cancelled() {
            return Err(backend_error(BackendError::cancelled()));
        }
        Ok(CustomResult(value))
    }
}
fn snapshot(value: TextSnapshot) -> Value {
    match value {
        TextSnapshot::Missing => json!({"missing":true}),
        TextSnapshot::Present { text, revision } => json!({"text":text,"revision":revision.token}),
    }
}
impl rmcp::handler::server::ServerHandler for WorkspaceServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(rmcp::model::ServerCapabilities::default()).with_server_info(
            rmcp::model::Implementation::new("tandrio-acp-workspace", env!("CARGO_PKG_VERSION")),
        )
    }
    fn on_custom_request(
        &self,
        request: CustomRequest,
        context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<CustomResult, rmcp::ErrorData>> + Send + '_ {
        let cancel = self.requests.token(&context.id).unwrap_or(context.ct);
        self.dispatch(request, cancel)
    }
}

/// Byte-level NDJSON frame guard before rmcp's normal transport/parser. This is
/// not a second RPC dispatcher. Oversized frames close the private connection.
struct LimitedInput<R> {
    inner: R,
    frame_bytes: usize,
    max: usize,
}
impl<R: AsyncRead + Unpin> AsyncRead for LimitedInput<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        match Pin::new(&mut self.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                for byte in &buf.filled()[before..] {
                    if *byte == b'\n' {
                        self.frame_bytes = 0;
                    } else {
                        self.frame_bytes = self.frame_bytes.saturating_add(1);
                        if self.frame_bytes > self.max {
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "workspace frame limit exceeded",
                            )));
                        }
                    }
                }
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

#[cfg(unix)]
pub async fn run_stdio(args: WorkspaceServiceArgs) -> Result<(), &'static str> {
    // Binary has no logging subscriber; protocol payloads and parser errors are
    // never forwarded to stderr. Only static errors leave this function.
    let frame_max = (args.max_content_bytes as usize)
        .saturating_mul(6)
        .saturating_add(8192);
    let output_deadline = std::time::Duration::from_millis(u64::from(args.output_no_progress_ms));
    let progress = Arc::new(std::sync::Mutex::new(OutputProgress::new()));
    let server = WorkspaceServer::new(args)?;
    let requests = Arc::clone(&server.requests);
    let input = LimitedInput {
        inner: NonblockingFd::new(libc::STDIN_FILENO, None)
            .map_err(|_| "workspace input must be a pollable pipe")?,
        frame_bytes: 0,
        max: frame_max,
    };
    let transport = BoundedTransport::new(rmcp::transport::async_rw::AsyncRwTransport::new_server(
        input,
        NonblockingFd::new(
            libc::STDOUT_FILENO,
            Some((
                Arc::clone(&progress),
                output_deadline,
                Arc::clone(&requests),
            )),
        )
        .map_err(|_| "workspace output must be a pollable pipe")?,
    ))
    .with_output_progress(progress, output_deadline)
    .with_requests(requests);
    server
        .serve(transport)
        .await
        .map_err(|_| "workspace handshake failed")?
        .waiting()
        .await
        .map_err(|_| "workspace connection failed")?;
    Ok(())
}

/// Keep request payloads AND response buffers bounded through the actual write.
/// Delegates all protocol parsing and dispatch to rmcp. Saturation or duplicate
/// IDs close this private connection rather than retaining unbounded work.
struct BoundedTransport<T> {
    inner: T,
    initialized: bool,
    progress: Arc<std::sync::Mutex<OutputProgress>>,
    output_deadline: std::time::Duration,
    stopped: CancellationToken,
    requests: Arc<RequestOwners>,
}
impl<T> BoundedTransport<T> {
    fn new(inner: T) -> Self {
        Self {
            inner,
            initialized: false,
            progress: Arc::new(std::sync::Mutex::new(OutputProgress::new())),
            output_deadline: std::time::Duration::from_secs(30),
            stopped: CancellationToken::new(),
            requests: Arc::default(),
        }
    }
    fn with_requests(mut self, requests: Arc<RequestOwners>) -> Self {
        self.stopped = requests.closed.clone();
        self.requests = requests;
        self
    }
    fn with_output_progress(
        mut self,
        progress: Arc<std::sync::Mutex<OutputProgress>>,
        deadline: std::time::Duration,
    ) -> Self {
        self.progress = progress;
        self.output_deadline = deadline;
        self
    }
}
impl<T: rmcp::transport::Transport<RoleServer, Error = io::Error>>
    rmcp::transport::Transport<RoleServer> for BoundedTransport<T>
{
    type Error = io::Error;
    fn send(
        &mut self,
        item: rmcp::service::TxJsonRpcMessage<RoleServer>,
    ) -> impl std::future::Future<Output = io::Result<()>> + Send + 'static {
        use rmcp::model::JsonRpcMessage;
        let id = match &item {
            JsonRpcMessage::Response(response) => Some(response.id.clone()),
            JsonRpcMessage::Error(error) => error.id.clone(),
            _ => None,
        };
        let sent = self.inner.send(item);
        let retirement = id.and_then(|id| self.requests.retirement(id));
        let stopped = self.stopped.clone();
        let progress = Arc::clone(&self.progress);
        let deadline = self.output_deadline;
        let future = async move {
            let _waiter = OutputWaiter::new(Arc::clone(&progress));
            let result = tokio::select! {
                biased;
                _ = stopped.cancelled() => Err(io::Error::new(io::ErrorKind::BrokenPipe, "workspace output stopped")),
                result = sent => result,
                _ = wait_for_stall(progress, deadline) => { stopped.cancel(); Err(io::Error::new(io::ErrorKind::TimedOut, "workspace output stalled")) }
            };
            if result.is_err() {
                stopped.cancel();
            }
            result
        };
        OwnedSend {
            future: Some(Box::pin(future)),
            retirement,
            entered_sdk: false,
        }
    }
    async fn receive(&mut self) -> Option<rmcp::service::RxJsonRpcMessage<RoleServer>> {
        use rmcp::model::{ClientNotification, JsonRpcMessage};
        loop {
            let received = tokio::select! { biased; _ = self.stopped.cancelled() => None, item = self.inner.receive() => item };
            let Some(item) = received else {
                self.requests.close();
                return None;
            };
            match &item {
                JsonRpcMessage::Request(request) => {
                    let cancellable = !matches!(
                        request.request,
                        rmcp::model::ClientRequest::InitializeRequest(_)
                    );
                    if !self.requests.admit(request.id.clone(), cancellable) {
                        self.requests.close();
                        return None;
                    }
                }
                // No application notification handler is needed. Drop unknown
                // custom notification payloads before rmcp can spawn handlers.
                JsonRpcMessage::Notification(notification) => match &notification.notification {
                    ClientNotification::InitializedNotification(_) if !self.initialized => {
                        self.initialized = true;
                    }
                    ClientNotification::CancelledNotification(cancel) => {
                        let Some(id) = &cancel.params.request_id else {
                            continue;
                        };
                        // Do not ask rmcp to remove its response association:
                        // its internal drop path has no payload retirement hook.
                        // Actual work sees this owner token; response disposal is
                        // performed by OwnedSend before entering the SDK writer.
                        self.requests.cancel(id);
                        continue;
                    }
                    _ => continue,
                },
                _ => continue,
            }
            return Some(item);
        }
    }
    async fn close(&mut self) -> io::Result<()> {
        self.stopped.cancel();
        self.requests.close();
        let result = tokio::time::timeout(std::time::Duration::from_secs(1), self.inner.close())
            .await
            .unwrap_or_else(|_| {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "workspace close timed out",
                ))
            });
        if result.is_ok() {
            self.requests.writer_dropped();
        }
        // Keep any unconfirmed owner reservations until their payload owners
        // retire or the closed connection is dropped. Never publish false-empty.
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::{model::JsonRpcMessage, transport::Transport};
    use tokio::io::AsyncWriteExt;
    fn args(root: &std::path::Path) -> WorkspaceServiceArgs {
        WorkspaceServiceArgs {
            namespace: "unit".into(),
            roots: vec![root.to_path_buf()],
            write_roots: vec![root.to_path_buf()],
            max_content_bytes: 1024,
            max_directory_entries: 2,
            output_no_progress_ms: 30000,
        }
    }
    #[tokio::test]
    async fn cancellation_waiting_for_admission_has_no_side_effect_or_permit_leak() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let service = WorkspaceServer::new(args(&root)).unwrap();
        let held = service.permit.acquire().await.unwrap();
        let request_id = rmcp::model::NumberOrString::Number(42);
        assert!(service.requests.admit(request_id.clone(), true));
        let cancel = service.requests.token(&request_id).unwrap();
        let request = CustomRequest::new(
            WRITE,
            Some(
                json!({"namespace":"unit", "sessionId":"admin", "path":root.join("new"), "text":"payload"}),
            ),
        );
        let pending = service.dispatch(request, cancel.clone());
        tokio::pin!(pending);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut pending)
                .await
                .is_err()
        );
        service.requests.cancel(&request_id);
        assert_eq!(
            service.requests.entries.lock().unwrap().len(),
            1,
            "cancel retired a gated handler payload"
        );
        assert_eq!(pending.await.unwrap_err().code, ErrorCode(-32800));
        assert_eq!(
            service.requests.entries.lock().unwrap().len(),
            1,
            "handler finish is not response disposal"
        );
        assert!(!root.join("new").exists());
        drop(held);
        assert_eq!(service.permit.available_permits(), 1);
    }
    #[tokio::test]
    async fn typed_transport_bounds_until_real_write_and_reclaims_on_close() {
        let (service, mut peer) = tokio::io::duplex(8192);
        let (read, write) = tokio::io::split(service);
        let mut transport = BoundedTransport::new(
            rmcp::transport::async_rw::AsyncRwTransport::new_server(read, write),
        );
        for id in 0..16 {
            peer.write_all(
                format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"ping\"}}\n").as_bytes(),
            )
            .await
            .unwrap();
            assert!(transport.receive().await.is_some());
        }
        assert_eq!(transport.requests.entries.lock().unwrap().len(), 16);
        // Merely constructing a send future must not free the reservation.
        let sent = transport.send(JsonRpcMessage::error(
            invalid(),
            Some(rmcp::model::NumberOrString::Number(0)),
        ));
        assert_eq!(transport.requests.entries.lock().unwrap().len(), 16);
        sent.await.unwrap();
        assert_eq!(transport.requests.entries.lock().unwrap().len(), 15);
        peer.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"ping\"}\n")
            .await
            .unwrap();
        assert!(
            transport.receive().await.is_some(),
            "ID reuse after actual send must work"
        );
        peer.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":17,\"method\":\"ping\"}\n")
            .await
            .unwrap();
        assert!(
            transport.receive().await.is_none(),
            "17th outstanding request must close"
        );
        transport.close().await.unwrap();
        assert!(transport.requests.closed.is_cancelled());
    }
    #[tokio::test]
    async fn prewriter_cancel_and_future_drop_retire_only_after_payload_drop() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Payload {
            pool: Arc<RequestOwners>,
            id: rmcp::model::RequestId,
            dropped: Arc<AtomicBool>,
        }
        impl Drop for Payload {
            fn drop(&mut self) {
                assert!(
                    self.pool.entries.lock().unwrap().contains_key(&self.id),
                    "slot was freed before payload"
                );
                self.dropped.store(true, Ordering::SeqCst);
            }
        }
        let pool = Arc::new(RequestOwners::default());
        let id = rmcp::model::NumberOrString::Number(7);
        assert!(pool.admit(id.clone(), true));
        let old_generation = pool.retirement(id.clone()).unwrap();
        let dropped = Arc::new(AtomicBool::new(false));
        let payload = Payload {
            pool: Arc::clone(&pool),
            id: id.clone(),
            dropped: Arc::clone(&dropped),
        };
        let pending = async move {
            let _payload = payload;
            std::future::pending::<()>().await;
            Ok(())
        };
        let send = OwnedSend {
            future: Some(Box::pin(pending)),
            retirement: pool.retirement(id.clone()),
            entered_sdk: false,
        };
        pool.cancel(&id);
        assert_eq!(pool.entries.lock().unwrap().len(), 1);
        assert!(!dropped.load(Ordering::SeqCst));
        send.await.unwrap();
        assert!(dropped.load(Ordering::SeqCst));
        assert!(pool.entries.lock().unwrap().is_empty());
        assert!(pool.admit(id.clone(), true));
        old_generation.finish(SendDisposition::Discarded);
        assert_eq!(
            pool.entries.lock().unwrap().len(),
            1,
            "late generation retired a new ID"
        );
        let dropped2 = Arc::new(AtomicBool::new(false));
        let payload = Payload {
            pool: Arc::clone(&pool),
            id: id.clone(),
            dropped: Arc::clone(&dropped2),
        };
        let future = async move {
            let _payload = payload;
            std::future::pending::<()>().await;
            Ok(())
        };
        drop(OwnedSend {
            future: Some(Box::pin(future)),
            retirement: pool.retirement(id),
            entered_sdk: false,
        });
        assert!(dropped2.load(Ordering::SeqCst));
        assert!(pool.entries.lock().unwrap().is_empty());
    }
    #[tokio::test]
    async fn encoded_send_drop_closes_admission_and_keeps_credit_until_real_writer_close() {
        let (service, mut peer) = tokio::io::duplex(128);
        let (read, write) = tokio::io::split(service);
        let mut transport = BoundedTransport::new(
            rmcp::transport::async_rw::AsyncRwTransport::new_server(read, write),
        );
        peer.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
            .await
            .unwrap();
        transport.receive().await.unwrap();
        let response = JsonRpcMessage::response(
            rmcp::model::ServerResult::CustomResult(CustomResult(json!({"text":"x".repeat(8192)}))),
            rmcp::model::NumberOrString::Number(1),
        );
        let mut send = Box::pin(transport.send(response));
        std::future::poll_fn(|cx| {
            assert!(send.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        transport
            .requests
            .cancel(&rmcp::model::NumberOrString::Number(1));
        assert_eq!(
            transport.requests.entries.lock().unwrap().len(),
            1,
            "cancel released a live SDK buffer"
        );
        drop(send);
        assert_eq!(
            transport.requests.entries.lock().unwrap().len(),
            1,
            "future drop hid opaque writer bytes"
        );
        assert!(transport.requests.closed.is_cancelled());
        assert!(!transport
            .requests
            .admit(rmcp::model::NumberOrString::Number(2), true));
        transport.close().await.unwrap();
        assert!(transport.requests.entries.lock().unwrap().is_empty());
    }
    #[tokio::test]
    async fn unconfirmed_close_retains_the_opaque_writer_credit_until_retry_drops_it() {
        let (service, mut peer) = tokio::io::duplex(128);
        let (read, write) = tokio::io::split(service);
        let mut transport = BoundedTransport::new(
            rmcp::transport::async_rw::AsyncRwTransport::new_server(read, write),
        );
        peer.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
            .await
            .unwrap();
        transport.receive().await.unwrap();
        let response = JsonRpcMessage::response(
            rmcp::model::ServerResult::CustomResult(CustomResult(json!({"text":"x".repeat(8192)}))),
            rmcp::model::NumberOrString::Number(1),
        );
        let mut send = Box::pin(transport.send(response));
        std::future::poll_fn(|cx| {
            assert!(send.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        // Keep the REAL SDK send future holding its writer mutex. The close
        // timeout cannot prove that FramedWrite's encoded bytes were dropped.
        assert!(transport.close().await.is_err());
        assert!(!transport
            .requests
            .writer_closed
            .load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(transport.requests.entries.lock().unwrap().len(), 1);
        drop(send);
        assert_eq!(transport.requests.entries.lock().unwrap().len(), 1);
        transport.close().await.unwrap();
        assert!(transport.requests.entries.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancellation_after_entering_sdk_finishes_the_frame_then_allows_id_reuse() {
        use tokio::io::AsyncBufReadExt;
        let (service, peer) = tokio::io::duplex(128);
        let (read, write) = tokio::io::split(service);
        let mut transport = BoundedTransport::new(
            rmcp::transport::async_rw::AsyncRwTransport::new_server(read, write),
        );
        let (peer_read, mut peer_write) = tokio::io::split(peer);
        peer_write
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
            .await
            .unwrap();
        transport.receive().await.unwrap();
        let id = rmcp::model::NumberOrString::Number(1);
        let owner = transport
            .requests
            .entries
            .lock()
            .unwrap()
            .get(&id)
            .unwrap()
            .clone();
        let response = JsonRpcMessage::response(
            rmcp::model::ServerResult::CustomResult(CustomResult(json!({"text":"x".repeat(8192)}))),
            id.clone(),
        );
        let mut send = Box::pin(transport.send(response));
        std::future::poll_fn(|cx| {
            assert!(send.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        transport.requests.cancel(&id);
        assert_eq!(transport.requests.entries.lock().unwrap().len(), 1);
        let receive = async {
            let mut reader = tokio::io::BufReader::new(peer_read);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            serde_json::from_str::<Value>(&line).unwrap()
        };
        let (sent, response) = tokio::join!(send, receive);
        sent.unwrap();
        assert_eq!(response["result"]["text"].as_str().unwrap().len(), 8192);
        assert_eq!(
            owner.completion.load(std::sync::atomic::Ordering::Acquire),
            SendDisposition::Written as u8
        );
        assert!(transport.requests.admit(id, true));
        transport.close().await.unwrap();
    }

    #[tokio::test]
    async fn initialization_cannot_be_cancelled_and_unknown_ids_do_not_change_owners() {
        let pool = Arc::new(RequestOwners::default());
        let id = rmcp::model::NumberOrString::Number(0);
        assert!(pool.admit(id.clone(), false));
        pool.cancel(&id);
        pool.cancel(&rmcp::model::NumberOrString::Number(99));
        assert!(!pool.token(&id).unwrap().is_cancelled());
        assert_eq!(pool.entries.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn byte_frame_guard_rejects_before_rmcp_parsing_and_keeps_split_lines() {
        use tokio::io::AsyncReadExt;
        let (read, mut write) = tokio::io::duplex(64);
        let mut limited = LimitedInput {
            inner: read,
            frame_bytes: 0,
            max: 4,
        };
        write.write_all(b"abc").await.unwrap();
        let mut out = [0; 3];
        limited.read_exact(&mut out).await.unwrap();
        write.write_all(b"d\nxy").await.unwrap();
        let mut out = [0; 4];
        limited.read_exact(&mut out).await.unwrap();
        write.write_all(b"zzz").await.unwrap();
        assert!(limited.read_exact(&mut [0; 3]).await.is_err());
    }
}

#[cfg(not(unix))]
pub async fn run_stdio(_args: WorkspaceServiceArgs) -> Result<(), &'static str> {
    Err("workspace anchored stdio service requires a Unix host")
}

/// Pollable pipes avoid Tokio stdin/stdout's uncancellable blocking workers.
/// The launcher must dedicate the child pipe/socket ends to this binary. A dup
/// shares status flags with the original inherited end; unrelated pipe ends
/// are distinct. Regular files and terminals are rejected before flag changes.
#[cfg(unix)]
struct NonblockingFd(
    tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>,
    Option<Arc<std::sync::Mutex<OutputProgress>>>,
    Option<WriterWatch>,
    // Retain the closed ledger with any opaque SDK writer until its owner drops.
    Option<Arc<RequestOwners>>,
);
#[cfg(unix)]
impl NonblockingFd {
    fn new(
        original: i32,
        output: Option<(
            Arc<std::sync::Mutex<OutputProgress>>,
            std::time::Duration,
            Arc<RequestOwners>,
        )>,
    ) -> io::Result<Self> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        let fd = unsafe { libc::fcntl(original, libc::F_DUPFD_CLOEXEC, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        use std::os::unix::fs::FileTypeExt;
        let file = std::fs::File::from(owned);
        let kind = file.metadata()?.file_type();
        if !kind.is_fifo() && !kind.is_socket() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "stdio must be a dedicated pipe or socket",
            ));
        }
        let owned: OwnedFd = file.into();
        let flags = unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_GETFL) };
        if flags < 0
            || unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) }
                < 0
        {
            return Err(io::Error::last_os_error());
        }
        let (progress, watch, owners) = match output {
            Some((progress, deadline, owners)) => (
                Some(progress),
                Some(WriterWatch::new(deadline)),
                Some(owners),
            ),
            None => (None, None, None),
        };
        Ok(Self(
            // SAFETY: `owned` is a valid, open OwnedFd dedicated exclusively to this AsyncFd for its lifetime.
            unsafe { tokio::io::unix::AsyncFd::register(owned)? },
            progress,
            watch,
            owners,
        ))
    }
}
#[cfg(unix)]
impl Drop for NonblockingFd {
    fn drop(&mut self) {
        // This is NOT writer-buffer retirement: FramedWrite may still have
        // fields left to drop. Keep admission closed; inner.close success is
        // the separate proof used to retire opaque encoded buffers.
        if let Some(owners) = &self.3 {
            owners.close();
        }
    }
}

#[cfg(unix)]
impl AsyncRead for NonblockingFd {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        use std::os::fd::AsRawFd;
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            let mut ready = std::task::ready!(self.0.poll_read_ready(cx))?;
            match ready.try_io(|fd| {
                let dst = buf.initialize_unfilled();
                let read = unsafe {
                    libc::read(fd.get_ref().as_raw_fd(), dst.as_mut_ptr().cast(), dst.len())
                };
                if read < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(read as usize)
                }
            }) {
                Ok(Ok(read)) => {
                    buf.advance(read);
                    return Poll::Ready(Ok(()));
                }
                Ok(Err(error)) => return Poll::Ready(Err(error)),
                Err(_) => continue,
            }
        }
    }
}
#[cfg(unix)]
impl tokio::io::AsyncWrite for NonblockingFd {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        use std::os::fd::AsRawFd;
        let this = self.get_mut();
        if let Some(watch) = &mut this.2 {
            watch.start();
        }
        loop {
            let mut ready = match this.0.poll_write_ready(cx) {
                Poll::Pending => {
                    return match &mut this.2 {
                        Some(watch) => watch.poll_stall(cx),
                        None => Poll::Pending,
                    }
                }
                Poll::Ready(result) => result?,
            };
            match ready.try_io(|fd| {
                let written = unsafe {
                    libc::write(fd.get_ref().as_raw_fd(), bytes.as_ptr().cast(), bytes.len())
                };
                if written < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(written as usize)
                }
            }) {
                Ok(result) => {
                    if result.as_ref().is_ok_and(|written| *written > 0) {
                        if let Some(watch) = &mut this.2 {
                            watch.progress();
                        }
                        if let Some(progress) = &this.1 {
                            progress.lock().expect("output progress").last =
                                tokio::time::Instant::now();
                        }
                    }
                    return Poll::Ready(result);
                }
                Err(_) => continue,
            }
        }
    }
    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Some(watch) = &mut self.get_mut().2 {
            watch.active = false;
        }
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Some(watch) = &mut self.get_mut().2 {
            watch.active = false;
        }
        Poll::Ready(Ok(()))
    }
}

struct OutputProgress {
    pending: usize,
    last: tokio::time::Instant,
}
impl OutputProgress {
    fn new() -> Self {
        Self {
            pending: 0,
            last: tokio::time::Instant::now(),
        }
    }
}
struct OutputWaiter(Arc<std::sync::Mutex<OutputProgress>>);
impl OutputWaiter {
    fn new(progress: Arc<std::sync::Mutex<OutputProgress>>) -> Self {
        {
            let mut state = progress.lock().expect("output progress");
            if state.pending == 0 {
                state.last = tokio::time::Instant::now();
            }
            state.pending += 1;
        }
        Self(progress)
    }
}
impl Drop for OutputWaiter {
    fn drop(&mut self) {
        self.0.lock().expect("output progress").pending -= 1;
    }
}
async fn wait_for_stall(
    progress: Arc<std::sync::Mutex<OutputProgress>>,
    deadline: std::time::Duration,
) {
    loop {
        let until = progress.lock().expect("output progress").last + deadline;
        tokio::time::sleep_until(until).await;
        if progress.lock().expect("output progress").last + deadline <= tokio::time::Instant::now()
        {
            return;
        }
    }
}

#[derive(Default)]
struct RequestOwners {
    entries: std::sync::Mutex<std::collections::HashMap<rmcp::model::RequestId, Arc<RequestOwner>>>,
    closed: CancellationToken,
    writer_closed: std::sync::atomic::AtomicBool,
}
struct RequestOwner {
    cancel: CancellationToken,
    cancellable: bool,
    completion: std::sync::atomic::AtomicU8,
}
#[derive(Clone, Copy)]
#[repr(u8)]
enum SendDisposition {
    Written = 1,
    Discarded = 2,
    AwaitingWriterDrop = 3,
}
impl RequestOwners {
    fn admit(&self, id: rmcp::model::RequestId, cancellable: bool) -> bool {
        let mut entries = self.entries.lock().expect("request owners");
        if self.closed.is_cancelled() || entries.len() >= 16 || entries.contains_key(&id) {
            return false;
        }
        entries.insert(
            id,
            Arc::new(RequestOwner {
                cancel: self.closed.child_token(),
                cancellable,
                completion: std::sync::atomic::AtomicU8::new(0),
            }),
        );
        true
    }
    fn token(&self, id: &rmcp::model::RequestId) -> Option<CancellationToken> {
        self.entries
            .lock()
            .expect("request owners")
            .get(id)
            .map(|owner| owner.cancel.clone())
    }
    fn cancel(&self, id: &rmcp::model::RequestId) {
        if let Some(owner) = self.entries.lock().expect("request owners").get(id) {
            if owner.cancellable {
                owner.cancel.cancel();
            }
        }
    }
    fn retirement(self: &Arc<Self>, id: rmcp::model::RequestId) -> Option<Retirement> {
        let owner = self
            .entries
            .lock()
            .expect("request owners")
            .get(&id)?
            .clone();
        Some(Retirement {
            pool: Arc::clone(self),
            id,
            owner,
        })
    }
    fn close(&self) {
        self.closed.cancel();
    }
    fn writer_dropped(&self) {
        use std::sync::atomic::Ordering;
        let mut entries = self.entries.lock().expect("request owners");
        self.writer_closed.store(true, Ordering::Release);
        entries.retain(|_, owner| {
            if owner.completion.load(Ordering::Acquire) == SendDisposition::AwaitingWriterDrop as u8
            {
                owner
                    .completion
                    .store(SendDisposition::Discarded as u8, Ordering::Release);
                false
            } else {
                true
            }
        });
    }
}
struct Retirement {
    pool: Arc<RequestOwners>,
    id: rmcp::model::RequestId,
    owner: Arc<RequestOwner>,
}
impl Retirement {
    fn await_writer_drop(self) {
        self.pool.close();
        let entries = self.pool.entries.lock().expect("request owners");
        self.owner.completion.store(
            SendDisposition::AwaitingWriterDrop as u8,
            std::sync::atomic::Ordering::Release,
        );
        let closed = self
            .pool
            .writer_closed
            .load(std::sync::atomic::Ordering::Acquire);
        drop(entries);
        if closed {
            self.finish(SendDisposition::Discarded);
        }
        // Otherwise the closed connection/writer retains the map reservation.
    }
    fn finish(self, disposition: SendDisposition) {
        self.owner
            .completion
            .store(disposition as u8, std::sync::atomic::Ordering::Release);
        let mut entries = self.pool.entries.lock().expect("request owners");
        if entries
            .get(&self.id)
            .is_some_and(|current| Arc::ptr_eq(current, &self.owner))
        {
            entries.remove(&self.id);
        }
    }
}
struct OwnedSend {
    future: Option<Pin<Box<dyn std::future::Future<Output = io::Result<()>> + Send>>>,
    retirement: Option<Retirement>,
    entered_sdk: bool,
}
impl std::future::Future for OwnedSend {
    type Output = io::Result<()>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if !this.entered_sdk {
            if this
                .retirement
                .as_ref()
                .is_some_and(|ticket| ticket.owner.cancel.is_cancelled())
            {
                // Drop the actual response/future BEFORE releasing its slot.
                drop(this.future.take());
                if let Some(ticket) = this.retirement.take() {
                    ticket.finish(SendDisposition::Discarded);
                }
                return Poll::Ready(Ok(()));
            }
            // Once entered, the SDK may have buffered/written part of a frame.
            // A normal cancel cannot safely retract that opaque writer state.
            this.entered_sdk = true;
        }
        match this
            .future
            .as_mut()
            .expect("live send future")
            .as_mut()
            .poll(cx)
        {
            Poll::Pending => Poll::Pending,
            Poll::Ready(result) => {
                drop(this.future.take());
                if let Some(ticket) = this.retirement.take() {
                    if result.is_ok() {
                        ticket.finish(SendDisposition::Written);
                    } else {
                        ticket.await_writer_drop();
                    }
                }
                Poll::Ready(result)
            }
        }
    }
}
impl Drop for OwnedSend {
    fn drop(&mut self) {
        drop(self.future.take());
        if let Some(ticket) = self.retirement.take() {
            if self.entered_sdk {
                ticket.await_writer_drop();
            } else {
                ticket.finish(SendDisposition::Discarded);
            }
        }
    }
}

/// Every byte written by rmcp passes this watchdog, including automatic errors
/// emitted INSIDE AsyncRwTransport::receive, outside BoundedTransport::send.
#[cfg(unix)]
struct WriterWatch {
    deadline: std::time::Duration,
    sleep: Pin<Box<tokio::time::Sleep>>,
    active: bool,
}
#[cfg(unix)]
impl WriterWatch {
    fn new(deadline: std::time::Duration) -> Self {
        Self {
            deadline,
            sleep: Box::pin(tokio::time::sleep(deadline)),
            active: false,
        }
    }
    fn start(&mut self) {
        if !self.active {
            self.progress();
            self.active = true;
        }
    }
    fn progress(&mut self) {
        self.sleep
            .as_mut()
            .reset(tokio::time::Instant::now() + self.deadline);
    }
    fn poll_stall(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        if self.sleep.as_mut().poll(cx).is_ready() {
            Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "workspace output stalled",
            )))
        } else {
            Poll::Pending
        }
    }
}
