//! Real SDK transaction failures. Faults wrap the public factory/resource boundary;
//! persistence, actors, resource ownership and JSON-RPC routing remain real.
use crate::common;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use acp::{AcpResult, ProtocolError, ProtocolFlavor, SessionFactory};
use common::runtime::AcpTestRig;
use serde_json::{json, Value};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const WAIT: Duration = Duration::from_secs(15);

#[derive(Default)]
struct FaultGate {
    entered: Notify,
    release: Notify,
    cancel: Mutex<Option<CancellationToken>>,
}

impl FaultGate {
    async fn block(&self, cancel: Option<CancellationToken>) {
        *self.cancel.lock().unwrap() = cancel;
        self.entered.notify_one();
        self.release.notified().await;
    }

    async fn reached(&self) {
        tokio::time::timeout(WAIT, self.entered.notified())
            .await
            .expect("controlled transaction boundary was not reached");
    }

    async fn cancellation_observed(&self) {
        let cancel = self.cancel.lock().unwrap().clone().unwrap();
        tokio::time::timeout(WAIT, cancel.cancelled())
            .await
            .expect("SDK did not cancel the target request token");
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FactoryFault {
    PrepareFailure,
    PrepareCancellation,
    CreateFailure,
    WrongIdentity,
    WrongIdentityUnconfirmed,
    ExistingIdentity,
    CancelAfterCreateUnconfirmed,
    TunnelCreateFailure,
}

struct FaultFactory {
    shell: acp::ShellSessionFactory,
    storage: chat::SessionStorageLayout,
    fault: Mutex<Option<FactoryFault>>,
    target: Mutex<Option<PathBuf>>,
    handles: Mutex<Vec<Arc<shell::SessionHandle>>>,
    source_descriptor: Mutex<Option<chat::SessionDescriptor>>,
    fork_creates: AtomicUsize,
    gate: FaultGate,
}

impl FaultFactory {
    fn arm(&self, fault: FactoryFault) {
        *self.fault.lock().unwrap() = Some(fault);
    }

    fn target(&self) -> PathBuf {
        self.target.lock().unwrap().clone().unwrap()
    }

    fn handle(&self, index: usize) -> Arc<shell::SessionHandle> {
        self.handles.lock().unwrap()[index].clone()
    }
}

#[async_trait::async_trait]
impl SessionFactory for FaultFactory {
    fn storage(&self) -> Option<chat::SessionStorageLayout> {
        Some(self.storage.clone())
    }

    async fn prepare(
        &self,
        start: &acp::SessionStart,
        bindings: &acp::SessionBindings,
    ) -> AcpResult<()> {
        self.shell.prepare(start, bindings).await?;
        if let Some(path) = &start.resume_path {
            *self.target.lock().unwrap() = Some(path.clone());
            let fault = *self.fault.lock().unwrap();
            if matches!(
                fault,
                Some(FactoryFault::PrepareFailure | FactoryFault::PrepareCancellation)
            ) {
                self.gate.block(Some(bindings.cancel.clone())).await;
                if fault == Some(FactoryFault::PrepareFailure) {
                    return Err(ProtocolError::internal("controlled target prepare failure"));
                }
            }
        }
        Ok(())
    }

    async fn create(
        &self,
        mut start: acp::SessionStart,
        bindings: acp::SessionBindings,
    ) -> AcpResult<acp::RuntimeSession> {
        let fork = start.resume_path.is_some();
        let fault = *self.fault.lock().unwrap();
        if fork {
            self.fork_creates.fetch_add(1, Ordering::SeqCst);
            if fault == Some(FactoryFault::ExistingIdentity) {
                let handle = self.handle(0);
                let descriptor = self.source_descriptor.lock().unwrap().clone().unwrap();
                let journal = chat::ProjectionJournal::open(&handle.session_path())
                    .map_err(|error| ProtocolError::internal(error.to_string()))?;
                return Ok(acp::RuntimeSession {
                    handle,
                    descriptor,
                    journal,
                });
            }
            if fault == Some(FactoryFault::TunnelCreateFailure) {
                let transport = bindings
                    .mcp_bindings
                    .first()
                    .and_then(|binding| binding.transport.clone())
                    .expect("fork must carry its requested real ACP tunnel");
                transport
                    .request(
                        "resources/subscribe",
                        Some(json!({"uri": "test://transaction-pending"})),
                        bindings.cancel.child_token(),
                    )
                    .await
                    .map_err(|error| ProtocolError::internal(error.to_string()))?;
                self.gate.block(Some(bindings.cancel.clone())).await;
                return Err(ProtocolError::internal(
                    "controlled subscribed target factory failure",
                ));
            }
            if fault == Some(FactoryFault::CreateFailure) {
                self.gate.block(Some(bindings.cancel.clone())).await;
                return Err(ProtocolError::internal("controlled target create failure"));
            }
            if matches!(
                fault,
                Some(FactoryFault::WrongIdentity | FactoryFault::WrongIdentityUnconfirmed)
            ) {
                // Return an actual independent actor with a different persistent ID.
                // The lifecycle must reject and stop this actor before compensating.
                start.resume_path = None;
            }
        }
        let cancel = bindings.cancel.clone();
        let runtime = self.shell.create(start, bindings).await?;
        if !fork {
            *self.source_descriptor.lock().unwrap() = Some(runtime.descriptor.clone());
        }
        if fork
            && matches!(
                fault,
                Some(
                    FactoryFault::WrongIdentityUnconfirmed
                        | FactoryFault::CancelAfterCreateUnconfirmed
                )
            )
        {
            let release = Arc::new(Notify::new());
            release.notify_one();
            runtime
                .handle
                .set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
                    started: Arc::new(Notify::new()),
                    release,
                    fail_with: Some("controlled shutdown confirmation failure".into()),
                }));
        }
        self.handles.lock().unwrap().push(runtime.handle.clone());
        if fork && fault == Some(FactoryFault::CancelAfterCreateUnconfirmed) {
            self.gate.block(Some(cancel)).await;
        }
        Ok(runtime)
    }

    async fn catalog(&self, context: &acp::FactoryContext) -> AcpResult<Vec<shell::RouteSnapshot>> {
        self.shell.catalog(context).await
    }
}

async fn fault_rig(flavor: ProtocolFlavor) -> (AcpTestRig, Arc<FaultFactory>) {
    let home = tempfile::tempdir().unwrap();
    let storage = chat::SessionStorageLayout {
        root: home.path().into(),
    };
    let factory = Arc::new(FaultFactory {
        shell: acp::ShellSessionFactory::new(storage.clone())
            .with_sampler_factory(|| sampler::scripted_handle(Vec::new()).0),
        storage,
        fault: Mutex::new(None),
        target: Mutex::new(None),
        handles: Mutex::new(Vec::new()),
        source_descriptor: Mutex::new(None),
        fork_creates: AtomicUsize::new(0),
        gate: FaultGate::default(),
    });
    let mut rig =
        AcpTestRig::start_with_factory(flavor, acp::ServerLimits::default(), factory.clone(), home)
            .await;
    assert!(rig.initialize().await["result"].is_object());
    (rig, factory)
}

async fn begin_fork(rig: &mut AcpTestRig, source: &str) {
    rig.begin_call_id(
        "fault-fork",
        "session/fork",
        json!({
            "sessionId": source, "cwd": rig.cwd(), "mcpServers": [],
        }),
    )
    .await;
}

fn assert_code(response: &Value, code: i32) {
    assert_eq!(response["error"]["code"], code, "{response}");
    assert!(response.get("result").is_none(), "{response}");
}

async fn assert_source_usable(rig: &mut AcpTestRig, source: &str) {
    let response = rig
        .call(
            "session/set_config_option",
            json!({
                "sessionId": source, "configId": "mode", "type": "id", "value": "accept-edits",
            }),
        )
        .await;
    assert!(response["result"].is_object(), "{response}");
    assert_eq!(rig.session_count(), 1);
}

// Losing compensation after prepare/create failure would leave a second history
// or an occupied creation slot even though the SDK reported a failed fork.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_factory_failure_compensates_the_already_published_target() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        for fault in [FactoryFault::PrepareFailure, FactoryFault::CreateFailure] {
            let (mut rig, factory) = fault_rig(flavor).await;
            let source = rig.open_session().await;
            factory.arm(fault);
            begin_fork(&mut rig, &source).await;
            factory.gate.reached().await;
            let target = factory.target();
            assert!(target.exists(), "this gate is after native publication");
            assert_source_usable_during_setup(&mut rig, &source).await;
            factory.gate.release.notify_one();
            let response = rig.wait_id("fault-fork").await;
            assert_code(&response, -32603);
            assert!(
                !target.exists(),
                "confirmed failure must compensate: {response}"
            );
            assert!(chat::SessionWriteLease::acquire(&target).is_ok());
            assert!(factory.handle(0).session_path().exists());
            assert_source_usable(&mut rig, &source).await;
        }
    }
}

async fn assert_source_usable_during_setup(rig: &mut AcpTestRig, source: &str) {
    let configured = rig
        .call(
            "session/set_config_option",
            json!({
                "sessionId": source, "configId": "mode", "type": "id", "value": "default",
            }),
        )
        .await;
    assert!(
        configured["result"].is_object(),
        "source gate spans target setup: {configured}"
    );
}

// A cancelled prepare that returns must not spawn a new actor afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_cancel_during_target_prepare_does_not_enter_factory_create() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let (mut rig, factory) = fault_rig(flavor).await;
        let source = rig.open_session().await;
        factory.arm(FactoryFault::PrepareCancellation);
        begin_fork(&mut rig, &source).await;
        factory.gate.reached().await;
        let target = factory.target();
        assert!(target.exists());
        rig.notify("$/cancel_request", json!({"requestId": "fault-fork"}))
            .await;
        factory.gate.cancellation_observed().await;
        factory.gate.release.notify_one();
        let response = rig.wait_id("fault-fork").await;
        assert_code(&response, -32800);
        assert_eq!(
            factory.fork_creates.load(Ordering::SeqCst),
            0,
            "a known-cancelled target must not start an actor"
        );
        assert!(!target.exists());
        assert_source_usable(&mut rig, &source).await;
    }
}

// Treating the factory's actual ID as the requested branch ID would publish an
// unrelated actor and let a failed fork delete or overwrite another owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_wrong_factory_identity_is_stopped_before_target_compensation() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let (mut rig, factory) = fault_rig(flavor).await;
        let source = rig.open_session().await;
        factory.arm(FactoryFault::WrongIdentity);
        begin_fork(&mut rig, &source).await;
        let response = rig.wait_id("fault-fork").await;
        assert_code(&response, -32603);
        let wrong = factory.handle(1);
        let target = factory.target();
        assert_ne!(wrong.session_path(), target);
        assert!(
            !target.exists(),
            "failed branch must be compensated: {response}"
        );
        assert!(
            chat::SessionWriteLease::acquire(&wrong.session_path()).is_ok(),
            "unexpected actor writer must be confirmed closed"
        );
        assert!(!rig.gateway().lifecycle().contains(&wrong.session_id()));
        assert_source_usable(&mut rig, &source).await;
    }
}

// Deleting after an unconfirmed stop loses the only durable recovery identity.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_unconfirmed_factory_actor_preserves_committed_id_and_writer_lease() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let (mut rig, factory) = fault_rig(flavor).await;
        let source = rig.open_session().await;
        factory.arm(FactoryFault::WrongIdentityUnconfirmed);
        begin_fork(&mut rig, &source).await;
        let response = rig.wait_id("fault-fork").await;
        assert_code(&response, -32603);
        let target = factory.target();
        let committed = target.file_stem().unwrap().to_str().unwrap();
        assert_eq!(
            response["error"]["data"]["committedSessionId"], committed,
            "{response}"
        );
        assert!(
            target.exists(),
            "unconfirmed actor cannot authorize compensation"
        );
        assert!(rig.gateway().lifecycle().contains(committed));
        assert_eq!(rig.session_count(), 2);
        let wrong = factory.handle(1);
        assert!(
            matches!(
                chat::SessionWriteLease::acquire(&wrong.session_path()),
                Err(chat::ChatError::WriterActive)
            ),
            "uncertain writer lease must remain owned"
        );
        assert!(factory.handle(0).session_path().exists());
    }
}

struct RetryResource {
    gate: Arc<FaultGate>,
    attempts: Arc<AtomicUsize>,
    fail_first: bool,
}

#[async_trait::async_trait]
impl acp::OwnedResource for RetryResource {
    async fn cleanup(&mut self) -> Result<(), acp::ResourceCleanupError> {
        if self.attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            self.gate.block(None).await;
            if self.fail_first {
                return Err(acp::ResourceCleanupError::unconfirmed(
                    "controlled cleanup uncertainty",
                ));
            }
        }
        Ok(())
    }
}

fn install_cleanup_gate(
    rig: &AcpTestRig,
    source: &str,
    fail_first: bool,
) -> (acp::ResourceLease, Arc<FaultGate>, Arc<AtomicUsize>) {
    let registry = rig.gateway().lifecycle().registry();
    let gate = Arc::new(FaultGate::default());
    let attempts = Arc::new(AtomicUsize::new(0));
    let lease = registry
        .register(
            acp::ResourceOwner::new(registry.connection(), source),
            Box::new(RetryResource {
                gate: gate.clone(),
                attempts: attempts.clone(),
                fail_first,
            }),
        )
        .unwrap();
    (lease, gate, attempts)
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_delete_retries_after_staging_hands_off_image_cleanup() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let (mut rig, factory) = fault_rig(flavor).await;
        let source = rig.open_session().await;
        let handle = factory.handle(0);
        let path = handle.session_path();
        let budget = protocol::ContentBudget::new(1, 32 * 1024);
        let mut images = chat::StagedImages::new(handle.image_store().unwrap())
            .with_cleanup_budget(budget.clone());
        let image = images
            .store(&protocol::FittedImage {
                bytes: b"image fixture".to_vec(),
                mime: "image/png",
                width: 1,
                height: 1,
                decoded_width: 1,
                decoded_height: 1,
            })
            .unwrap();
        let alias = image.with_extension("retained");
        std::fs::hard_link(&image, &alias).unwrap();

        let result = rig
            .call("session/delete", json!({"sessionId": source}))
            .await;
        assert_code(&result, -32603);
        assert!(rig.gateway().lifecycle().contains(&source));
        assert!(path.is_file());
        assert!(!chat::session_deletion_pending(&path));
        assert!(image.is_file());
        assert!(images.reclaim().is_err());
        assert!(alias.is_file());
        assert_ne!(budget.snapshot().bytes, 0);

        let result = rig
            .call("session/delete", json!({"sessionId": source}))
            .await;
        assert!(result["result"].is_object());
        assert!(!rig.gateway().lifecycle().contains(&source));
        assert!(!path.exists());
        assert!(!alias.exists());
        assert_eq!(budget.snapshot().bytes, 0);
        assert!(chat::SessionWriteLease::acquire(&path).is_ok());
    }
}

// Removing the live entry before resource cleanup succeeds breaks both intent
// recovery and the explicit retry of an unconfirmed resource.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_delete_retains_intent_and_owner_until_cleanup_retry_succeeds() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let (mut rig, factory) = fault_rig(flavor).await;
        let source = rig.open_session().await;
        let path = factory.handle(0).session_path();
        let (_lease, gate, attempts) = install_cleanup_gate(&rig, &source, true);
        rig.begin_call_id(
            "fault-delete",
            "session/delete",
            json!({"sessionId": source}),
        )
        .await;
        gate.reached().await;
        assert!(chat::session_deletion_pending(&path));
        assert!(path.exists());
        assert!(rig.gateway().lifecycle().contains(&source));
        let prompt = rig
            .call(
                "session/prompt",
                json!({
                    "sessionId": source, "prompt": [{"type": "text", "text": "blocked by delete"}],
                }),
            )
            .await;
        assert!(prompt["error"].is_object(), "{prompt}");
        gate.release.notify_one();
        let response = rig.wait_id("fault-delete").await;
        assert_code(&response, -32603);
        assert!(path.exists() && chat::session_deletion_pending(&path));
        assert!(rig.gateway().lifecycle().contains(&source));
        let response = rig
            .call("session/delete", json!({"sessionId": source}))
            .await;
        assert!(
            response["result"].is_object(),
            "retry must finish: {response}"
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert!(!path.exists());
        assert!(!chat::session_deletion_pending(&path));
        assert!(!rig.gateway().lifecycle().contains(&source));
        assert_eq!(rig.session_count(), 0);
        assert!(chat::SessionWriteLease::acquire(&path).is_ok());
    }
}

// Cancellation after durable delete intent may report cancellation, but must
// still finish cleanup; it cannot restore a supposedly untouched session.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_delete_cancel_after_intent_finishes_owned_cleanup() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let (mut rig, factory) = fault_rig(flavor).await;
        let source = rig.open_session().await;
        let path = factory.handle(0).session_path();
        let (_lease, gate, attempts) = install_cleanup_gate(&rig, &source, false);
        rig.begin_call_id(
            "cancel-delete",
            "session/delete",
            json!({"sessionId": source}),
        )
        .await;
        gate.reached().await;
        assert!(path.exists() && chat::session_deletion_pending(&path));
        rig.notify("$/cancel_request", json!({"requestId": "cancel-delete"}))
            .await;
        // A subsequent real request is an ingress barrier for the preceding
        // cancellation notification; the cleanup gate stays explicitly held.
        let listed = rig.call("session/list", json!({"cwd": rig.cwd()})).await;
        assert!(listed["result"].is_object(), "{listed}");
        assert!(rig.gateway().lifecycle().contains(&source));
        gate.release.notify_one();
        let response = rig.wait_id("cancel-delete").await;
        assert_code(&response, -32800);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(!path.exists());
        assert!(!rig.gateway().lifecycle().contains(&source));
        assert_eq!(rig.session_count(), 0);
        assert!(chat::SessionWriteLease::acquire(&path).is_ok());
    }
}

// Rejecting an identity collision must not close the actor of a pre-existing
// owner merely because the factory returned an alias of that actor.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_wrong_factory_identity_cannot_close_an_existing_source_owner() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let (mut rig, factory) = fault_rig(flavor).await;
        let source = rig.open_session().await;
        let source_path = factory.handle(0).session_path();
        factory.arm(FactoryFault::ExistingIdentity);
        begin_fork(&mut rig, &source).await;
        let response = rig.wait_id("fault-fork").await;
        assert_code(&response, -32603);
        assert!(source_path.exists());
        assert!(
            matches!(
                chat::SessionWriteLease::acquire(&source_path),
                Err(chat::ChatError::WriterActive)
            ),
            "rejecting a factory alias must not stop the existing source writer"
        );
        assert_source_usable(&mut rig, &source).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_cancel_during_factory_create_failure_compensates_published_history() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let (mut rig, factory) = fault_rig(flavor).await;
        let source = rig.open_session().await;
        factory.arm(FactoryFault::CreateFailure);
        begin_fork(&mut rig, &source).await;
        factory.gate.reached().await;
        let target = factory.target();
        assert!(target.exists());
        rig.notify("$/cancel_request", json!({"requestId": "fault-fork"}))
            .await;
        factory.gate.cancellation_observed().await;
        factory.gate.release.notify_one();
        let response = rig.wait_id("fault-fork").await;
        assert_code(&response, -32800);
        assert!(!target.exists());
        assert!(chat::SessionWriteLease::acquire(&target).is_ok());
        assert_source_usable(&mut rig, &source).await;
    }
}

// A cancelled RPC must not erase the committed target ID from the wire error
// when the eventual factory actor cannot be confirmed stopped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_cancel_with_unconfirmed_target_stop_keeps_committed_diagnostics() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let (mut rig, factory) = fault_rig(flavor).await;
        let source = rig.open_session().await;
        factory.arm(FactoryFault::CancelAfterCreateUnconfirmed);
        begin_fork(&mut rig, &source).await;
        factory.gate.reached().await;
        let target = factory.target();
        let target_handle = factory.handle(1);
        let committed = target_handle.session_id();
        assert_eq!(target_handle.session_path(), target);
        assert!(target.exists());
        assert!(matches!(
            chat::SessionWriteLease::acquire(&target),
            Err(chat::ChatError::WriterActive)
        ));
        rig.notify("$/cancel_request", json!({"requestId": "fault-fork"}))
            .await;
        factory.gate.cancellation_observed().await;
        factory.gate.release.notify_one();
        let response = rig.wait_id("fault-fork").await;
        assert_code(&response, -32603);
        assert_eq!(
            response["error"]["data"]["committedSessionId"], committed,
            "cancel must not hide an unconfirmed committed branch: {response}"
        );
        assert!(target.exists());
        assert!(rig.gateway().lifecycle().contains(&committed));
        assert_eq!(rig.session_count(), 2);
        assert!(
            matches!(
                chat::SessionWriteLease::acquire(&target),
                Err(chat::ChatError::WriterActive)
            ),
            "unconfirmed target writer must stay owned"
        );
        assert!(factory.handle(0).session_path().exists());
    }
}

// Drive real SDK reverse requests with ordinary list round trips as read
// barriers. No timer/sleep chooses the transaction boundary; Notify controls
// factory completion and the reverse RPC response controls unsubscribe receipt.
async fn answer_pending_tunnel_requests(
    rig: &mut AcpTestRig,
    answered: &mut HashSet<String>,
    confirm_unsubscribe: bool,
) -> bool {
    let listed = rig.call("session/list", json!({"cwd": rig.cwd()})).await;
    assert!(listed["result"].is_object(), "{listed}");
    let frames: Vec<Value> = rig
        .trace()
        .frames
        .iter()
        .flat_map(|frame| {
            frame
                .as_array()
                .cloned()
                .unwrap_or_else(|| vec![frame.clone()])
        })
        .filter(|frame| frame["method"] == "mcp/message" && frame.get("id").is_some())
        .collect();
    let mut subscribed = false;
    for frame in frames {
        let id = frame["id"].as_str().unwrap();
        if !answered.insert(id.to_owned()) {
            continue;
        }
        assert_eq!(frame["params"]["serverId"], "transaction-provider");
        assert_eq!(
            frame["params"]["params"]["uri"],
            "test://transaction-pending"
        );
        let result = match frame["params"]["method"].as_str().unwrap() {
            "resources/subscribe" => {
                subscribed = true;
                json!({"result": {}})
            }
            "resources/unsubscribe" if confirm_unsubscribe => json!({"result": {}}),
            "resources/unsubscribe" => {
                json!({"error": {"code": -32004, "message": "controlled unsubscribe refusal"}})
            }
            unexpected => panic!("unexpected reverse MCP method {unexpected}"),
        };
        rig.reply(id, result).await;
    }
    subscribed
}

// Ignoring a failed TunnelLease.cleanup would delete a published branch while
// its target subscription remains unconfirmed under an anonymous pending owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_factory_failure_with_unconfirmed_real_tunnel_keeps_committed_target() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let (mut rig, factory) = fault_rig(flavor).await;
        let source = rig.open_session().await;
        factory.arm(FactoryFault::TunnelCreateFailure);
        rig.begin_call_id("tunnel-fork", "session/fork", json!({
            "sessionId": source, "cwd": rig.cwd(),
            "mcpServers": [{"type": "acp", "name": "target-pending", "serverId": "transaction-provider"}],
        })).await;
        let mut answered = HashSet::new();
        tokio::time::timeout(WAIT, async {
            while !answer_pending_tunnel_requests(&mut rig, &mut answered, false).await {}
        })
        .await
        .expect("SDK did not write the target resource subscription");
        factory.gate.reached().await;
        let target = factory.target();
        let committed = target.file_stem().unwrap().to_str().unwrap().to_owned();
        assert!(target.exists(), "native branch must already be committed");
        factory.gate.release.notify_one();
        let response = tokio::time::timeout(WAIT, async {
            loop {
                answer_pending_tunnel_requests(&mut rig, &mut answered, false).await;
                if let Some(response) = rig.take_matching("tunnel-fork") {
                    break response;
                }
            }
        })
        .await
        .expect("SDK fork did not complete its bounded cleanup attempts");
        assert!(
            rig.trace()
                .frames
                .iter()
                .any(|frame| frame["method"] == "mcp/message"
                    && frame["params"]["method"] == "resources/unsubscribe"),
            "must exercise the real tunnel unsubscribe, not a synthetic resource error"
        );
        assert_code(&response, -32603);
        assert_eq!(
            response["error"]["data"]["committedSessionId"], committed,
            "unconfirmed target tunnel cannot be reported as fully compensated: {response}"
        );
        assert!(
            target.exists(),
            "target identity must survive unconfirmed remote cleanup"
        );
        assert!(
            chat::session_deletion_pending(&target),
            "pending cleanup must durably forbid reopening the committed target"
        );
        assert!(
            chat::ChatStateHandle::load(target.clone(), "system".into())
                .await
                .is_err(),
            "a raw chat load must not revive the target while tunnel cleanup is unconfirmed"
        );
        assert!(factory.handle(0).session_path().exists());
        assert_source_usable_during_setup(&mut rig, &source).await;
        // No target actor was returned. Delete must still find and confirm this
        // committed ID's pending tunnel owner before deleting its history.
        assert!(!rig.gateway().lifecycle().contains(&committed));
        rig.begin_call_id(
            "tunnel-delete",
            "session/delete",
            json!({"sessionId": committed}),
        )
        .await;
        let deleted = tokio::time::timeout(WAIT, async {
            loop {
                answer_pending_tunnel_requests(&mut rig, &mut answered, true).await;
                if let Some(response) = rig.take_matching("tunnel-delete") {
                    break response;
                }
            }
        })
        .await
        .expect("delete did not confirm the retained pending tunnel owner");
        assert!(deleted["result"].is_object(), "{deleted}");
        assert!(!target.exists());
        assert!(chat::SessionWriteLease::acquire(&target).is_ok());
        assert_source_usable(&mut rig, &source).await;
    }
}
