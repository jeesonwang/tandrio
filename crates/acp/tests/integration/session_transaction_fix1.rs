//! Real SDK transaction failures. Faults wrap the public factory/resource boundary;
//! persistence, actors, resource ownership and JSON-RPC routing remain real.
use crate::common;

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use acp::{
    AcpResult, ProtocolError, ProtocolFlavor, ServerLimits, SessionFactory, ShellSessionFactory,
};
use common::runtime::AcpTestRig;
use serde_json::{json, Value};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const WAIT: Duration = Duration::from_secs(5);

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
    CreateFailure,
    CancelAfterCreate,
}

struct FaultFactory {
    shell: acp::ShellSessionFactory,
    storage: chat::SessionStorageLayout,
    fault: Mutex<Option<FactoryFault>>,
    target: Mutex<Option<PathBuf>>,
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
        }
        Ok(())
    }
    async fn create(
        &self,
        start: acp::SessionStart,
        bindings: acp::SessionBindings,
    ) -> AcpResult<acp::RuntimeSession> {
        let fork = start.resume_path.is_some();
        let fault = *self.fault.lock().unwrap();
        if fork {
            self.fork_creates.fetch_add(1, Ordering::SeqCst);
            if fault == Some(FactoryFault::CreateFailure) {
                self.gate.block(Some(bindings.cancel.clone())).await;
                return Err(ProtocolError::internal("controlled target create failure"));
            }
        }
        let cancel = bindings.cancel.clone();
        let runtime = self.shell.create(start, bindings).await?;
        if fork && fault == Some(FactoryFault::CancelAfterCreate) {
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
struct AlwaysUnconfirmed(Arc<std::sync::atomic::AtomicBool>);
#[async_trait::async_trait]
impl acp::OwnedResource for AlwaysUnconfirmed {
    async fn cleanup(&mut self) -> Result<(), acp::ResourceCleanupError> {
        if self.0.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(acp::ResourceCleanupError::unconfirmed(
                "review unconfirmed target resource",
            ))
        }
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_live_fork_compensation_must_close_disk_admission() {
    let mut all_fenced = true;
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let (mut rig, factory) = fault_rig(flavor).await;
        let source = rig.open_session().await;
        factory.arm(FactoryFault::CancelAfterCreate);
        begin_fork(&mut rig, &source).await;
        factory.gate.reached().await;
        let target = factory.target();
        let id = target.file_stem().unwrap().to_str().unwrap().to_owned();
        let registry = rig.gateway().lifecycle().registry();
        let confirmed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _lease = registry
            .register(
                acp::ResourceOwner::new(registry.connection(), &id),
                Box::new(AlwaysUnconfirmed(confirmed.clone())),
            )
            .unwrap();
        rig.notify("$/cancel_request", json!({"requestId":"fault-fork"}))
            .await;
        factory.gate.cancellation_observed().await;
        factory.gate.release.notify_one();
        let response = rig.wait_id("fault-fork").await;
        assert_code(&response, -32603);
        assert_eq!(response["error"]["data"]["committedSessionId"], id);
        assert!(target.exists());
        let pending = chat::session_deletion_pending(&target);
        let raw = chat::ChatStateHandle::load(target.clone(), "review".into()).await;
        println!(
            "flavor={flavor:?} pending={pending} raw_load_ok={} target_live={}",
            raw.is_ok(),
            rig.gateway().lifecycle().contains(&id)
        );
        assert!(
            raw.is_err(),
            "raw load must not revive unconfirmed target cleanup"
        );
        all_fenced &= pending;
        assert!(matches!(
            chat::SessionWriteLease::acquire(&target),
            Err(chat::ChatError::WriterActive)
        ));
        let mut second = AcpTestRig::start_with_factory(
            flavor,
            ServerLimits::default(),
            Arc::new(ShellSessionFactory::new(factory.storage.clone())),
            tempfile::tempdir().unwrap(),
        )
        .await;
        assert!(second.initialize().await["result"].is_object());
        let load = second
            .call(
                if flavor == ProtocolFlavor::V1 {
                    "session/load"
                } else {
                    "session/resume"
                },
                json!({"sessionId":id,"cwd":rig.cwd(),"mcpServers":[]}),
            )
            .await;
        assert!(load["error"].is_object(), "{load}");
        confirmed.store(true, Ordering::SeqCst);
        let deleted = rig.call("session/delete", json!({"sessionId":id})).await;
        assert!(deleted["result"].is_object(), "{deleted}");
        assert!(!target.exists());
        assert_source_usable(&mut rig, &source).await;
    }
    assert!(
        all_fenced,
        "unconfirmed target resource requires durable delete admission fence"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_no_cell_cleanup_must_retain_recovery_lease() {
    let mut all_retained = true;
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let (mut rig, factory) = fault_rig(flavor).await;
        let source = rig.open_session().await;
        factory.arm(FactoryFault::CreateFailure);
        begin_fork(&mut rig, &source).await;
        factory.gate.reached().await;
        let target = factory.target();
        let id = target.file_stem().unwrap().to_str().unwrap().to_owned();
        let registry = rig.gateway().lifecycle().registry();
        let confirmed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _lease = registry
            .register(
                acp::ResourceOwner::new(registry.connection(), &id),
                Box::new(AlwaysUnconfirmed(confirmed.clone())),
            )
            .unwrap();
        factory.gate.release.notify_one();
        let response = rig.wait_id("fault-fork").await;
        assert_code(&response, -32603);
        assert_eq!(response["error"]["data"]["committedSessionId"], id);
        assert!(target.exists() && chat::session_deletion_pending(&target));
        assert!(!rig.gateway().lifecycle().contains(&id));
        let recovered = chat::SessionTransactions::new(factory.storage.clone())
            .recover()
            .await
            .unwrap();
        println!(
            "flavor={flavor:?} concurrent_recovered={recovered} target_exists={}",
            target.exists()
        );
        all_retained &= target.exists();
        assert_eq!(recovered, 0);
        assert!(matches!(
            chat::SessionTransactions::new(factory.storage.clone())
                .delete(&id)
                .await,
            Err(chat::ChatError::WriterActive)
        ));
        confirmed.store(true, Ordering::SeqCst);
        let deleted = rig.call("session/delete", json!({"sessionId":id})).await;
        assert!(deleted["result"].is_object(), "{deleted}");
        assert!(!target.exists());
        assert_source_usable(&mut rig, &source).await;
    }
    assert!(
        all_retained,
        "another recovery owner must not delete a target with live unconfirmed resources"
    );
}

#[test]
#[ignore = "launched by the parent recovery test with a pending delete"]
fn actual_delete_owner_process() {
    let Some(root) = std::env::var_os("TASK20_FIX1_PROCESS_ROOT") else {
        return;
    };
    let id = std::env::var("TASK20_FIX1_PROCESS_ID").unwrap();
    let tx = chat::SessionTransactions::new(chat::SessionStorageLayout { root: root.into() })
        .in_namespace("test");
    let _guard = tx.prepare_delete(&id).unwrap();
    std::fs::write(
        std::env::var("TASK20_FIX1_PROCESS_READY").unwrap(),
        b"ready",
    )
    .unwrap();
    loop {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}
struct OwnerProcess(std::process::Child);
impl Drop for OwnerProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn transaction_artifact(path: &std::path::Path, suffix: &str) -> PathBuf {
    path.with_file_name(format!(
        "{}.{suffix}",
        path.file_name().unwrap().to_string_lossy()
    ))
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn production_initialize_recovers_killed_transactions_and_skips_active_owner() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let home = tempfile::tempdir().unwrap();
        let storage = chat::SessionStorageLayout {
            root: home.path().into(),
        };
        let cwd = home.path().join("workspace");
        std::fs::create_dir(&cwd).unwrap();
        let workspace =
            protocol::WorkspaceIdentity::new("test".into(), cwd.clone(), vec![]).unwrap();
        let mut paths = vec![];
        for _ in 0..4 {
            let (id, path) = chat::create_session(&storage, &workspace).unwrap();
            let writer = chat::ChatStateHandle::spawn(path.clone(), "sys".into())
                .await
                .unwrap();
            writer.shutdown_history().await.unwrap();
            paths.push((id, path));
        }
        let (deleting, delete_path) = &paths[0];
        let ready = home.path().join("owner-ready");
        let child_dir = delete_path
            .parent()
            .unwrap()
            .join("subagents")
            .join(deleting);
        std::fs::create_dir_all(&child_dir).unwrap();
        let (child_id, child) = chat::create_session_file(&child_dir).unwrap();
        let grand_dir = child_dir.join("subagents").join(child_id);
        std::fs::create_dir_all(&grand_dir).unwrap();
        let (_, grand) = chat::create_session_file(&grand_dir).unwrap();
        for path in [&child, &grand] {
            let writer = chat::ChatStateHandle::spawn(path.clone(), "sys".into())
                .await
                .unwrap();
            writer.shutdown_history().await.unwrap();
        }
        let mut process = OwnerProcess(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "--ignored",
                    "session_transaction_fix1::actual_delete_owner_process",
                    "--nocapture",
                ])
                .env("TASK20_FIX1_PROCESS_ROOT", home.path())
                .env("TASK20_FIX1_PROCESS_ID", deleting)
                .env("TASK20_FIX1_PROCESS_READY", &ready)
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        );
        tokio::time::timeout(WAIT, async {
            while !ready.exists() {
                assert!(
                    process.0.try_wait().unwrap().is_none(),
                    "delete owner exited early"
                );
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        for path in [delete_path, &child, &grand] {
            assert!(
                matches!(
                    chat::SessionWriteLease::acquire(path),
                    Err(chat::ChatError::WriterActive)
                ),
                "external process must retain every writer lock"
            );
            assert!(chat::ChatStateHandle::load(path.clone(), "sys".into())
                .await
                .is_err());
        }
        let active = chat::SessionTransactions::new(storage.clone())
            .prepare_delete(&paths[3].0)
            .unwrap();
        let foreign =
            protocol::WorkspaceIdentity::new("foreign".into(), cwd.clone(), vec![]).unwrap();
        let (foreign_id, foreign_path) = chat::create_session(&storage, &foreign).unwrap();
        let writer = chat::ChatStateHandle::spawn(foreign_path.clone(), "sys".into())
            .await
            .unwrap();
        writer.shutdown_history().await.unwrap();
        drop(
            chat::SessionTransactions::new(storage.clone())
                .prepare_delete(&foreign_id)
                .unwrap(),
        );
        for (id, path) in [&paths[1], &paths[2]] {
            std::fs::write(
                transaction_artifact(path, "fork-intent"),
                serde_json::to_vec(
                    &json!({"version":1,"kind":"fork","session_id":id,"namespace":"test"}),
                )
                .unwrap(),
            )
            .unwrap();
            std::fs::create_dir(transaction_artifact(path, "fork-stage")).unwrap();
        }
        std::fs::remove_file(&paths[1].1).unwrap();
        let factory = Arc::new(ShellSessionFactory::new(storage.clone()));
        let mut first = AcpTestRig::start_with_namespace(
            flavor,
            ServerLimits::default(),
            factory.clone(),
            tempfile::tempdir().unwrap(),
            "test",
        )
        .await;
        assert!(first.initialize().await["result"].is_object());
        assert!(delete_path.exists(), "real process still owns deletion");
        assert!(paths[3].1.exists());
        assert!(foreign_path.exists());
        assert!(!transaction_artifact(&paths[1].1, "fork-stage").exists());
        assert!(!transaction_artifact(&paths[1].1, "fork-intent").exists());
        assert!(paths[2].1.exists());
        assert!(!transaction_artifact(&paths[2].1, "fork-stage").exists());
        assert!(!transaction_artifact(&paths[2].1, "fork-intent").exists());
        process.0.kill().unwrap();
        process.0.wait().unwrap();
        let mut restarted = AcpTestRig::start_with_namespace(
            flavor,
            ServerLimits::default(),
            factory,
            tempfile::tempdir().unwrap(),
            "test",
        )
        .await;
        assert!(restarted.initialize().await["result"].is_object());
        assert!(!delete_path.exists());
        assert!(!chat::session_deletion_pending(delete_path));
        assert!(!child.exists());
        assert!(!grand.exists());
        assert!(paths[3].1.exists());
        assert!(foreign_path.exists());
        drop(active);
    }
}

#[tokio::test]
async fn production_recovery_failure_does_not_open_namespace_admission() {
    let home = tempfile::tempdir().unwrap();
    let storage = chat::SessionStorageLayout {
        root: home.path().into(),
    };
    let workspace =
        protocol::WorkspaceIdentity::new("test".into(), home.path().into(), vec![]).unwrap();
    let (id, path) = chat::create_session(&storage, &workspace).unwrap();
    std::fs::write(
        transaction_artifact(&path, "fork-intent"),
        serde_json::to_vec(&json!({"version":9,"kind":"fork","session_id":id,"namespace":"test"}))
            .unwrap(),
    )
    .unwrap();
    let mut rig = AcpTestRig::start_with_namespace(
        ProtocolFlavor::V2,
        ServerLimits::default(),
        Arc::new(ShellSessionFactory::new(storage)),
        home,
        "test",
    )
    .await;
    assert!(rig.initialize().await["error"].is_object());
    assert!(path.exists());
    let response = rig.call("session/list", json!({})).await;
    assert!(response["error"].is_object(), "{response}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_plan_fork_replay_and_next_turn_keep_branch_entity_identity() {
    let home = tempfile::tempdir().unwrap();
    let storage = chat::SessionStorageLayout {
        root: home.path().into(),
    };
    let factory = Arc::new(
        ShellSessionFactory::new(storage.clone()).with_sampler_factory(|| {
            let mut scripts = vec![];
            for index in 0..6 {
                let calls = if index % 2 == 0 {
                    vec![protocol::ToolCall {
                        id: format!("plan-call-{index}"),
                        name: "todo_write".into(),
                        arguments:
                            r#"{"todos":[{"id":"1","content":"stable plan","status":"pending"}]}"#
                                .into(),
                    }]
                } else {
                    vec![]
                };
                let mut response = protocol::ConversationResponse::assistant("plan answer", calls);
                if index % 2 == 1 {
                    response.stop_reason = Some(protocol::StopReason::Stop);
                }
                scripts.push(sampler::ScriptedResponse::Events(vec![
                    sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response,
                    },
                ]));
            }
            sampler::scripted_handle(scripts).0
        }),
    );
    let mut rig =
        AcpTestRig::start_with_factory(ProtocolFlavor::V2, ServerLimits::default(), factory, home)
            .await;
    rig.initialize().await;
    let source = rig.open_session().await;
    let cwd = rig.cwd().to_path_buf();
    for _ in 0..2 {
        plan_prompt(&mut rig, &source).await;
    }
    let catalog = chat::SessionTransactions::new(storage);
    let source_path = catalog.resolve_path(&source).unwrap();
    let original = plan_ids(&source_path).await;
    assert!(original.len() >= 2, "actual producer plan updates required");
    assert!(original.iter().all(|id| id == &original[0]));
    let mut branches = Vec::new();
    for _ in 0..2 {
        let response = rig
            .call(
                "session/fork",
                json!({"sessionId":source,"cwd":cwd,"mcpServers":[]}),
            )
            .await;
        let branch = response["result"]["sessionId"]
            .as_str()
            .expect("fork succeeds")
            .to_owned();
        let path = catalog.resolve_path(&branch).unwrap();
        let copied = plan_ids(&path).await;
        assert_eq!(copied.len(), original.len());
        assert!(copied.iter().all(|id| id == &copied[0]));
        assert_ne!(copied[0], original[0]);
        for _ in 0..2 {
            assert!(
                rig.call("session/close", json!({"sessionId":branch})).await["result"].is_object()
            );
            let before = rig.trace().frames.len();
            let resumed=rig.call("session/resume",json!({"sessionId":branch,"cwd":cwd,"mcpServers":[],"replayFrom":{"type":"start"}})).await;
            assert!(resumed["result"].is_object(), "{resumed}");
            let frames = rig.trace().frames[before..].to_vec();
            let replayed: Vec<_> = frames
                .iter()
                .filter(|f| f["method"] == "session/update" && f["params"]["sessionId"] == branch)
                .filter_map(|f| f["params"]["update"]["plan"]["planId"].as_str())
                .collect();
            assert_eq!(replayed.len(), original.len(), "{frames:?}");
            assert!(replayed.iter().all(|id| *id == copied[0]));
        }
        plan_prompt(&mut rig, &branch).await;
        let continued = plan_ids(&path).await;
        assert!(continued.len() > copied.len());
        assert!(continued.iter().all(|id| id == &copied[0]));
        branches.push(copied[0].clone());
    }
    assert_ne!(branches[0], branches[1]);
    plan_prompt(&mut rig, &source).await;
    assert!(plan_ids(&source_path)
        .await
        .iter()
        .all(|id| id == &original[0]));
}
async fn plan_prompt(rig: &mut AcpTestRig, id: &str) {
    let response = rig
        .call(
            "session/prompt",
            json!({"sessionId":id,"prompt":[{"type":"text","text":"update the same plan"}]}),
        )
        .await;
    assert!(response["result"].is_object(), "{response}");
    tokio::time::timeout(WAIT, async {
        while rig.gateway().lifecycle().session(id).unwrap().is_busy() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}
async fn plan_ids(path: &std::path::Path) -> Vec<String> {
    chat::ProjectionJournal::open(path)
        .unwrap()
        .snapshot()
        .await
        .unwrap()
        .iter()
        .filter_map(|r| {
            r.payload["update"]["plan"]["planId"]
                .as_str()
                .map(str::to_owned)
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retained_no_cell_guards_consume_capacity_once_until_retry_retires() {
    let (mut rig, factory) = fault_rig(ProtocolFlavor::V2).await;
    let source = rig.open_session().await;
    factory.arm(FactoryFault::CreateFailure);
    let registry = rig.gateway().lifecycle().registry();
    let mut targets = vec![];
    let mut leases = vec![];
    let confirmed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    for _ in 1..ServerLimits::default().resident_sessions {
        begin_fork(&mut rig, &source).await;
        factory.gate.reached().await;
        let path = factory.target();
        let id = path.file_stem().unwrap().to_str().unwrap().to_owned();
        leases.push(
            registry
                .register(
                    acp::ResourceOwner::new(registry.connection(), &id),
                    Box::new(AlwaysUnconfirmed(confirmed.clone())),
                )
                .unwrap(),
        );
        factory.gate.release.notify_one();
        let response = rig.wait_id("fault-fork").await;
        assert_eq!(response["error"]["data"]["committedSessionId"], id);
        assert!(path.exists());
        targets.push((id, path));
        // A retry borrows the retained owner; it cannot consume a second slot
        // or try to acquire its own flock descriptor again.
        let retry = rig
            .call(
                "session/delete",
                json!({"sessionId":targets.last().unwrap().0}),
            )
            .await;
        assert_eq!(
            retry["error"]["message"],
            "session resource cleanup unconfirmed"
        );
    }
    let before = factory.fork_creates.load(Ordering::SeqCst);
    let blocked = rig
        .call(
            "session/fork",
            json!({"sessionId":source,"cwd":rig.cwd(),"mcpServers":[]}),
        )
        .await;
    assert_eq!(blocked["error"]["message"], "resident session limit");
    assert_eq!(factory.fork_creates.load(Ordering::SeqCst), before);
    let blocked = rig
        .call("session/new", json!({"cwd":rig.cwd(),"mcpServers":[]}))
        .await;
    assert_eq!(blocked["error"]["message"], "resident session limit");
    confirmed.store(true, Ordering::SeqCst);
    for (id, path) in targets {
        let deleted = rig.call("session/delete", json!({"sessionId":id})).await;
        assert!(deleted["result"].is_object(), "{deleted}");
        assert!(!path.exists());
    }
    assert_source_usable(&mut rig, &source).await;
    let allowed = rig
        .call("session/new", json!({"cwd":rig.cwd(),"mcpServers":[]}))
        .await;
    assert!(allowed["result"]["sessionId"].is_string(), "{allowed}");
}
