//! Real connection owners for MultiAgent V2 cleanup & budget retirement.
use crate::common;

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
                        response: protocol::ConversationResponse::assistant("done", vec![]),
                    }],
                }])
                .0
            }),
        handle: Mutex::new(None),
        budgets: Mutex::new(None),
    });
    let mut rig =
        AcpTestRig::start_with_factory(flavor, acp::ServerLimits::default(), factory.clone(), home)
            .await;
    rig.set_client_capabilities(json!({"subagents": {}}));
    rig.initialize().await;
    let root = rig.open_session().await;
    let prompt = rig
        .begin_call(
            "session/prompt",
            json!({"sessionId": root, "prompt": [{"type": "text", "text": "hold"}]}),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("real root sampler active");
    let handle = factory.handle.lock().unwrap().clone().unwrap();
    let (budget, resident) = factory.budgets.lock().unwrap().clone().unwrap();
    let control = handle.subagent_control().unwrap();

    for (idx, name) in ["owner_a", "owner_b"].into_iter().enumerate() {
        control
            .spawn_agent(
                name,
                format!("accepted owner {idx}"),
                None,
                Some(tools::ForkTurns::None),
                None,
                None,
                None,
                &format!("call-owner-{idx}"),
                &CancellationToken::new(),
            )
            .await
            .expect("spawn child");
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let rows: Vec<_> = control
                .snapshots()
                .await
                .unwrap()
                .into_iter()
                .filter(|row| row.session_id != row.root_session_id)
                .collect();
            if rows.len() == 2 && rows.iter().all(|row| row.session_path.is_some()) {
                break;
            }
            rig.collect().await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("two resident child sessions with paths");
    checkpoint(&handle).await;
    rig.collect().await;

    let mut rows: Vec<_> = control
        .snapshots()
        .await
        .unwrap()
        .into_iter()
        .filter(|row| row.session_id != row.root_session_id)
        .collect();
    rows.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    let paths = rows
        .iter()
        .map(|row| std::path::PathBuf::from(row.session_path.as_ref().unwrap()))
        .collect::<Vec<_>>();
    drop(rows);
    for (path, message) in paths.iter().zip([FIRST, SECOND]) {
        assert!(chat::SessionWriteLease::acquire(path).is_err());
        chat::persist_fault::fail_history_close_with_message_for(path.clone(), message);
    }

    assert_eq!(
        resident.snapshot().items,
        3,
        "root plus two active child residents remain charged"
    );

    let report = control
        .shutdown_descendants()
        .await
        .expect("shutdown_descendants returns cleanup report");
    assert!(
        !report.is_clean(),
        "injected close failures must be reported: {report:?}"
    );

    for path in &paths {
        assert!(chat::SessionWriteLease::acquire(path).is_err());
    }
    let clean_report = control
        .shutdown_descendants()
        .await
        .expect("subsequent cleanup is clean");
    assert!(clean_report.is_clean(), "{clean_report:?}");
    for path in &paths {
        assert!(chat::SessionWriteLease::acquire(path).is_ok());
    }

    release.notify_waiters();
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
    drop(paths);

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
        model_id: "tandrio".into(),
        endpoint: sampler::EndpointUpdate {
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: "tandrio".into(),
            context_window: 8_192,
            max_completion_tokens: 1_024,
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
        thinking_map: std::collections::BTreeMap::new(),
    }
}
