//! Real connection owners for the reload cleanup/status follow-on.
mod common;

use acp::{ProtocolFlavor, SessionFactory};
use common::runtime::AcpTestRig;
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const FIRST: &str = "real child A CloseWriter diagnostic";
const SECOND: &str = "real child B CloseWriter diagnostic";

struct Factory {
    inner: acp::ShellSessionFactory,
    handle: Mutex<Option<Arc<shell::SessionHandle>>>,
    budgets: Mutex<Option<(Arc<protocol::ContentBudget>, Arc<protocol::ContentBudget>)>>,
}
#[async_trait::async_trait]
impl SessionFactory for Factory {
    fn storage(&self) -> Option<chat::SessionStorageLayout> {
        self.inner.storage()
    }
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
        *self.budgets.lock().unwrap() = Some((
            bindings.content_budget.clone(),
            bindings
                .resident_budget
                .clone()
                .expect("real connection residency ledger"),
        ));
        let runtime = self.inner.create(start, bindings).await?;
        *self.handle.lock().unwrap() = Some(runtime.handle.clone());
        Ok(runtime)
    }
    async fn catalog(
        &self,
        context: &acp::FactoryContext,
    ) -> acp::AcpResult<Vec<shell::RouteSnapshot>> {
        self.inner.catalog(context).await
    }
}

struct Release(Arc<Notify>);
impl Drop for Release {
    fn drop(&mut self) {
        self.0.notify_waiters();
    }
}

async fn checkpoint(handle: &shell::SessionHandle) {
    let sender = handle.frozen_event_sender_for_test().unwrap();
    let (done, ack) = tokio::sync::oneshot::channel();
    sender
        .send(shell::SessionEvent::ForkBarrier {
            done: Arc::new(Mutex::new(Some(done))),
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), ack)
        .await
        .expect("real event pump checkpoint")
        .unwrap();
}

async fn first_error_owner_case(flavor: ProtocolFlavor) {
    let home = tempfile::tempdir().unwrap();
    let storage = std::fs::canonicalize(home.path()).unwrap();
    let managers = Arc::new(Mutex::new(Vec::new()));
    let capture = managers.clone();
    let observer = shell::observe_managers_for_test(storage.clone(), move |access| {
        capture.lock().unwrap().push(access);
    });
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let _release = Release(release.clone());
    let start_root = started.clone();
    let release_root = release.clone();
    let factory = Arc::new(Factory {
        inner: acp::ShellSessionFactory::new(chat::SessionStorageLayout { root: storage })
            .with_subagents()
            .with_route(route())
            .with_sampler_factory(move || {
                sampler::scripted_handle(vec![sampler::ScriptedResponse::Gated {
                    started: start_root.clone(),
                    release: release_root.clone(),
                    events: vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant(
                            "root complete",
                            vec![],
                        ),
                    }],
                }])
                .0
            })
            .with_child_sampler_factory(|_| sampler::scripted_handle(Vec::new()).0),
        handle: Mutex::new(None),
        budgets: Mutex::new(None),
    });
    let mut rig =
        AcpTestRig::start_with_factory(flavor, acp::ServerLimits::default(), factory.clone(), home)
            .await;
    rig.set_client_capabilities(json!({"subagents":{}}));
    rig.initialize().await;
    let root = rig.open_session().await;
    let handle = factory.handle.lock().unwrap().take().unwrap();
    let (budget, resident) = factory.budgets.lock().unwrap().take().unwrap();
    assert_eq!(budget.snapshot().max_bytes, 512 * 1024 * 1024);
    assert_eq!(budget.snapshot().max_items, usize::MAX / 4);
    assert_eq!(resident.snapshot().max_items, 16);
    let access = managers
        .lock()
        .unwrap()
        .first()
        .expect("actual bound manager observed")
        .clone();
    let control = handle.subagent_control().unwrap();
    let prompt = rig.begin_call("session/prompt", json!({"sessionId":root,"prompt":[{"type":"text","text":"hold actual parent checkpoint"}]})).await;
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .unwrap();
    let gate = shell::SpawnTestGate::new(shell::SpawnPause::AfterAcceptBeforeCommit);
    let _release_gate = Release(gate.release.clone());
    assert!(access.set_spawn_gate(Some(gate.clone())));
    let mut tasks = Vec::new();
    let mut cancels = Vec::new();
    for index in 0..2 {
        let child_control = control.clone();
        let cancel = CancellationToken::new();
        cancels.push(cancel.clone());
        tasks.push(tokio::spawn(async move {
            child_control
                .spawn_owned(format!("accepted owner {index}"), &cancel)
                .await
        }));
        tokio::time::timeout(Duration::from_secs(3), async {
            while gate.entered_count.load(std::sync::atomic::Ordering::SeqCst) != index + 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("actual child accepted before resident commit");
    }
    checkpoint(&handle).await;
    rig.collect().await;
    let mut rows = control.snapshots().await.unwrap();
    rows.sort_by(|a, b| a.agent_id.cmp(&b.agent_id));
    assert_eq!(rows.len(), 2);
    let ids = rows
        .iter()
        .map(|row| row.agent_id.clone())
        .collect::<Vec<_>>();
    let paths = rows
        .iter()
        .map(|row| std::path::PathBuf::from(row.session_path.as_ref().unwrap()))
        .collect::<Vec<_>>();
    drop(rows);
    for (path, message) in paths.iter().zip([FIRST, SECOND]) {
        assert!(chat::SessionWriteLease::acquire(path).is_err());
        chat::persist_fault::fail_history_close_with_message_for(path.clone(), message);
    }
    let before_pressure = budget.snapshot();
    // Explicit competing test pressure, not another business operation or a
    // payment for the diagnostic under observation.
    let pressure = budget
        .try_reserve(
            before_pressure.max_items - before_pressure.items,
            before_pressure.max_bytes - before_pressure.bytes,
        )
        .unwrap();
    assert_eq!(budget.snapshot().bytes, before_pressure.max_bytes);
    assert_eq!(budget.snapshot().items, before_pressure.max_items);
    for cancel in cancels {
        cancel.cancel();
    }
    let mut owned_replies = Vec::new();
    for task in tasks {
        let error = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("real first cleanup error")
            .unwrap()
            .expect_err("actual CloseWriter failed");
        let source = error.diagnostic().expect("original owned cleanup source");
        assert!(
            ids.iter().any(|id| source.context() == Some(id.as_str())),
            "original failure retains its real child id"
        );
        assert!(source.text() == Some(FIRST) || source.text() == Some(SECOND));
        owned_replies.push(error);
    }
    let watchers = access.stop_diagnostics();
    assert_eq!(watchers.len(), 2);
    assert!(watchers.iter().all(|watcher| watcher.has_first_error()));
    assert_eq!(
        resident.snapshot().items,
        3,
        "root plus two actual unconfirmed writers remain charged"
    );
    let after_first_failures = budget.snapshot();
    let report_pressure = budget
        .try_reserve(
            after_first_failures.max_items - after_first_failures.items,
            after_first_failures.max_bytes - after_first_failures.bytes,
        )
        .unwrap();
    assert_eq!(budget.snapshot().bytes, after_first_failures.max_bytes);
    assert_eq!(budget.snapshot().items, after_first_failures.max_items);
    let quota = control
        .close_all_owned()
        .await
        .expect_err("full ledger refuses a new report owner before allocation");
    assert!(matches!(quota, tools::OwnedSubagentError::Quota(_)));
    drop(quota);
    assert!(
        watchers.iter().all(|watcher| watcher.has_first_error()),
        "failed report admission does not acknowledge original errors"
    );
    assert_eq!(
        resident.snapshot().items,
        3,
        "report admission failure never retires an unconfirmed writer"
    );
    drop(report_pressure);
    drop(pressure);
    let after_pressure = budget.snapshot();
    assert!(
        after_pressure.bytes > 0,
        "non-target connection owners still live after pressure release"
    );
    assert_eq!(resident.snapshot().items, 3);
    let error = control
        .close_all_owned()
        .await
        .expect_err("first errors survive real successful retry/join in the original paid result");
    let mut found_ids = [false; 2];
    let mut found_sources = [false; 2];
    error.visit_diagnostics(&mut |diagnostic| {
        for (index, id) in ids.iter().enumerate() {
            found_ids[index] |= diagnostic.context() == Some(id.as_str());
        }
        found_sources[0] |= diagnostic.text() == Some(FIRST);
        found_sources[1] |= diagnostic.text() == Some(SECOND);
    });
    assert_eq!(found_ids, [true, true]);
    assert_eq!(found_sources, [true, true]);
    assert_eq!(error.to_string(), "subagent runtime failed");
    drop(error);
    assert_eq!(resident.snapshot().items, 1);
    for path in &paths {
        assert!(chat::SessionWriteLease::acquire(path).is_ok());
    }
    control
        .close_all()
        .await
        .expect("consumed diagnostics permit admission recovery");
    let mut observed = [false; 2];
    for watcher in &watchers {
        watcher.inspect_first_error(|message| {
            let message = message.expect("same original first error remains for the old reader");
            observed[0] |= message == FIRST;
            observed[1] |= message == SECOND;
        });
    }
    assert_eq!(observed, [true, true]);
    assert!(access.set_spawn_gate(None));
    release.notify_one();
    let response = rig.wait_id(&prompt).await;
    assert!(response.get("result").is_some(), "normal parent completion");
    rig.gateway()
        .lifecycle()
        .close(&root)
        .await
        .expect("real parent actor/pump/writer close");
    assert_eq!(rig.session_count(), 0);
    rig.collect().await;
    assert_eq!(resident.snapshot().items, 0);
    drop(control);
    drop(handle);
    drop(factory);
    drop(observer);
    managers.lock().unwrap().clear();
    assert!(
        !access.is_alive(),
        "the observation never owns a second manager lifetime"
    );
    drop(access);
    drop(ids);
    drop(paths);
    let target_bytes = watchers
        .iter()
        .map(|watcher| watcher.first_error_capacity())
        .sum::<usize>();
    assert!(target_bytes > 0);
    let held = budget.snapshot();
    drop(watchers); // Observation Drop never ACKs or consumes any error.
    let held_results = budget.snapshot();
    let result_source_bytes = owned_replies
        .iter()
        .map(|error| error.diagnostic().unwrap().retained_allocation_bytes())
        .sum::<usize>();
    assert!(
        held_results.items >= 2 && held_results.bytes >= result_source_bytes,
        "the original returned results still own their paid sources after the last watch is gone"
    );
    drop(owned_replies);
    let retired = budget.snapshot();
    println!("first_error_owner_observation flavor={flavor:?} after_pressure_bytes={} target_source_allocation_bytes={target_bytes} held_items={} held_bytes={} final_items={} final_bytes={}", after_pressure.bytes, held.items, held.bytes, retired.items, retired.bytes);
    assert_eq!(
        (retired.items, retired.bytes),
        (0, rig.writer_idle_bytes()),
        "only the live writer's timer credit remains"
    );
    assert!(
        held.items >= 2 && held.bytes >= target_bytes,
        "the last actual original watch still held both original diagnostic source allocations before Drop"
    );
    rig.close_client().await;
    rig.join_agent().await;
    let closed = budget.snapshot();
    assert_eq!(
        (closed.items, closed.bytes),
        (0, 0),
        "all actual source owners retired"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_first_error_keeps_original_watch_allocation_on_connection_ledger() {
    first_error_owner_case(ProtocolFlavor::V1).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_first_error_keeps_original_watch_allocation_on_connection_ledger() {
    first_error_owner_case(ProtocolFlavor::V2).await;
}

fn route() -> shell::RouteSnapshot {
    shell::RouteSnapshot {
        route_name: "local".into(),
        model_id: "nanobuild".into(),
        endpoint: sampler::EndpointUpdate {
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: Vec::new(),
            query_params: Vec::new(),
            model: "nanobuild".into(),
            context_window: 8_192,
            max_completion_tokens: 1_024,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            include_stream_options: false,
            accepts_images: false,
        },
        reasoning: false,
        startup_thinking: None,
        thinking_map: std::collections::BTreeMap::new(),
    }
}
