//! Real SDK reverse requests for bounded, owned URL consent slots.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use acp::{
    ProtocolFlavor, ServerLimits, SessionBindings, SessionFactory, SessionStart,
    ShellSessionFactory,
};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use tools::interaction::{
    InteractionError, InteractionHandle, InteractionNotifier, Sensitivity, UserAnswer, UserQuestion,
};

use crate::common;
use common::runtime::AcpTestRig;

type Captured = Arc<Mutex<Option<Arc<dyn InteractionHandle>>>>;
#[derive(Default)]
struct Notifier(Mutex<Vec<(String, bool)>>);
impl InteractionNotifier for Notifier {
    fn opened(&self, key: &str) {
        self.0.lock().unwrap().push((key.to_owned(), true));
    }
    fn closed(&self, key: &str) {
        self.0.lock().unwrap().push((key.to_owned(), false));
    }
}
struct CaptureFactory {
    inner: ShellSessionFactory,
    interaction: Captured,
    budget: Arc<Mutex<Option<Arc<protocol::ContentBudget>>>>,
}
#[async_trait::async_trait]
impl SessionFactory for CaptureFactory {
    async fn prepare(
        &self,
        start: &SessionStart,
        bindings: &SessionBindings,
    ) -> acp::AcpResult<()> {
        self.inner.prepare(start, bindings).await
    }
    async fn create(
        &self,
        start: SessionStart,
        bindings: SessionBindings,
    ) -> acp::AcpResult<acp::RuntimeSession> {
        *self.interaction.lock().unwrap() = bindings.tools_interaction.clone();
        *self.budget.lock().unwrap() = Some(bindings.content_budget.clone());
        self.inner.create(start, bindings).await
    }
    async fn catalog(
        &self,
        context: &acp::FactoryContext,
    ) -> acp::AcpResult<Vec<shell::RouteSnapshot>> {
        self.inner.catalog(context).await
    }
}

fn ask(
    interaction: Arc<dyn InteractionHandle>,
    id: &'static str,
) -> tokio::task::JoinHandle<Result<UserAnswer, InteractionError>> {
    tokio::spawn(async move {
        interaction
            .ask(
                UserQuestion::Url {
                    message: "Authorize an external service".into(),
                    url: "https://example.test/consent".into(),
                    elicitation_id: id.into(),
                    sensitivity: Sensitivity::Ordinary,
                },
                CancellationToken::new(),
            )
            .await
    })
}

async fn next_url(rig: &mut AcpTestRig, from: usize, id: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(request) = rig.trace().frames[from..].iter().find(|frame| {
                frame["method"] == "elicitation/create" && frame["params"]["elicitationId"] == id
            }) {
                return request.clone();
            }
            rig.collect().await;
        }
    })
    .await
    .expect("actual URL reverse request")
}

async fn consent(rig: &mut AcpTestRig, interaction: Arc<dyn InteractionHandle>, id: &'static str) {
    let from = rig.trace().frames.len();
    let result = ask(interaction, id);
    let request = next_url(rig, from, id).await;
    rig.reply(request["id"].as_str().unwrap(), json!({"action":"accept"}))
        .await;
    let result = tokio::time::timeout(Duration::from_secs(3), result)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(result, UserAnswer::UrlAccepted { elicitation_id } if elicitation_id == id));
    rig.collect().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn consent_slots_are_bounded_paid_and_retired_for_both_protocols() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let home = tempfile::tempdir().unwrap();
        let captured: Captured = Arc::new(Mutex::new(None));
        let captured_budget = Arc::new(Mutex::new(None));
        let factory = Arc::new(CaptureFactory {
            inner: ShellSessionFactory::new(acp::SessionStorageLayout {
                root: home.path().into(),
            })
            .with_sampler_factory(|| sampler::scripted_handle(vec![]).0),
            interaction: captured.clone(),
            budget: captured_budget.clone(),
        });
        let limits = ServerLimits {
            permissions_per_session: 2,
            ..ServerLimits::default()
        };
        let mut rig = AcpTestRig::start_with_factory(flavor, limits, factory, home).await;
        rig.set_client_capabilities(json!({"elicitation":{"url":{}}}));
        assert_eq!(
            rig.initialize().await["result"]["protocolVersion"],
            flavor.version()
        );
        let session = rig.open_session().await;
        let interaction = captured.lock().unwrap().as_ref().unwrap().clone();
        let notifier = Arc::new(Notifier::default());
        interaction.attach_notifier(notifier.clone());
        let budget = captured_budget.lock().unwrap().as_ref().unwrap().clone();
        rig.collect().await;
        let baseline = rig.content_bytes();
        consent(&mut rig, interaction.clone(), "slot-a").await;
        consent(&mut rig, interaction.clone(), "slot-b").await;
        let occupied = rig.content_bytes();
        let slots_paid = occupied > baseline;

        let from = rig.trace().frames.len();
        let mut refused = ask(interaction.clone(), "slot-c");
        let outcome = tokio::time::timeout(Duration::from_millis(700), &mut refused).await;
        if outcome.is_err() {
            let request = next_url(&mut rig, from, "slot-c").await;
            rig.reply(request["id"].as_str().unwrap(), json!({"action":"decline"}))
                .await;
            let _ = refused.await;
            panic!("a third URL request reached the client despite the configured two-slot limit");
        }
        assert!(matches!(
            outcome.unwrap().unwrap(),
            Err(InteractionError::BudgetExceeded)
        ));
        assert!(
            slots_paid,
            "actual consent slots must remain charged while retained"
        );
        assert!(rig.gateway().complete_elicitation("slot-a"));
        rig.collect().await;
        let after_release = rig.content_bytes();
        assert!(
            after_release < occupied,
            "completing an actual consent releases its owned slot"
        );

        // Cancelling a future after its request was dispatched must retire its
        // pending slot even though the client never replied.
        let from = rig.trace().frames.len();
        let notice_start = notifier.0.lock().unwrap().len();
        let pending = ask(interaction.clone(), "slot-d");
        let _request = next_url(&mut rig, from, "slot-d").await;
        pending.abort();
        let _ = pending.await;
        {
            let events = notifier.0.lock().unwrap();
            assert_eq!(
                events.len(),
                notice_start + 2,
                "a dropped reverse future must close its actual interaction notifier"
            );
            assert!(events[notice_start].1 && !events[notice_start + 1].1);
            assert_eq!(events[notice_start].0, events[notice_start + 1].0);
        }
        consent(&mut rig, interaction.clone(), "slot-d").await;
        assert!(rig.gateway().complete_elicitation("slot-b"));
        rig.collect().await;
        assert!(!rig.gateway().complete_elicitation("slot-a"));

        let snapshot = budget.snapshot();
        let pressure = budget
            .try_reserve(0, snapshot.max_bytes - snapshot.bytes)
            .unwrap();
        let no_credit =
            tokio::time::timeout(Duration::from_secs(3), ask(interaction.clone(), "slot-f"))
                .await
                .unwrap()
                .unwrap();
        assert!(matches!(no_credit, Err(InteractionError::BudgetExceeded)));
        drop(pressure);

        assert!(interaction.has_consented_url("slot-d"));
        let closed = rig
            .call("session/close", json!({"sessionId":session}))
            .await;
        assert!(closed.get("result").is_some(), "{closed}");
        assert!(
            !interaction.has_consented_url("slot-d"),
            "close retires actual slots even while an external handle survives"
        );
        assert!(!rig.gateway().complete_elicitation("slot-d"));
    }
}

struct LocalCredentials;
impl acp::CredentialSource for LocalCredentials {
    fn reload(&self, provider: &str) -> Result<acp::CredentialState, acp::AuthError> {
        if provider != "local" {
            return Err(acp::AuthError::InvalidProvider);
        }
        let config = sampler::SamplerConfig {
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
            model: "m".into(),
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: vec![],
            header_values: Default::default(),
            command_cwd: None,
            query_params: vec![],
            context_window: 64000,
            context_window_overridden: true,
            max_completion_tokens: 1024,
            max_completion_tokens_overridden: true,
            auto_compact_threshold_percent: 85,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            generation: 0,
            provider_scope: protocol::ProviderScope::new(
                protocol::ApiBackend::ChatCompletions,
                "local",
                "m",
            ),
        };
        acp::CredentialState::new("local", vec![config])
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn logout_retires_consented_and_pending_url_requests_before_relogin() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let home = tempfile::tempdir().unwrap();
        let captured: Captured = Arc::new(Mutex::new(None));
        let budget = Arc::new(Mutex::new(None));
        let factory = Arc::new(CaptureFactory {
            inner: ShellSessionFactory::new(acp::SessionStorageLayout {
                root: home.path().into(),
            })
            .with_sampler_factory(|| sampler::scripted_handle(vec![]).0),
            interaction: captured.clone(),
            budget,
        });
        let mut rig =
            AcpTestRig::start_with_factory(flavor, ServerLimits::default(), factory, home).await;
        rig.gateway()
            .install_auth(Arc::new(LocalCredentials), "local")
            .unwrap();
        rig.set_client_capabilities(json!({"elicitation":{"url":{}}}));
        rig.initialize().await;
        let (login_method, logout_method) = if flavor == ProtocolFlavor::V1 {
            ("authenticate", "logout")
        } else {
            ("auth/login", "auth/logout")
        };
        let logged_in = rig
            .call(login_method, json!({"methodId":"configured_credentials"}))
            .await;
        assert!(logged_in.get("result").is_some(), "{logged_in}");
        let session = rig.open_session().await;
        let interaction = captured.lock().unwrap().as_ref().unwrap().clone();
        consent(&mut rig, interaction.clone(), "old-consent").await;
        let from = rig.trace().frames.len();
        let mut pending = ask(interaction.clone(), "old-pending");
        let request = next_url(&mut rig, from, "old-pending").await;
        let logout = rig.call(logout_method, json!({})).await;
        assert!(logout.get("result").is_some(), "{logout}");
        let late_completion = rig.gateway().complete_elicitation("old-consent");
        let still_consented = interaction.has_consented_url("old-consent");
        let stopped = tokio::time::timeout(Duration::from_millis(700), &mut pending).await;
        let cancelled = match stopped {
            Ok(Ok(Err(InteractionError::Cancelled))) => true,
            Ok(_) => false,
            Err(_) => {
                rig.reply(request["id"].as_str().unwrap(), json!({"action":"decline"}))
                    .await;
                let _ = pending.await;
                false
            }
        };
        assert!(
            !late_completion && !still_consented,
            "logout must retire a previously consented URL before accepting completion"
        );
        assert!(
            cancelled,
            "logout must cancel an outstanding reverse URL request"
        );
        let relogin = rig
            .call(login_method, json!({"methodId":"configured_credentials"}))
            .await;
        assert!(relogin.get("result").is_some(), "{relogin}");
        consent(&mut rig, interaction.clone(), "new-consent").await;
        assert!(rig.gateway().complete_elicitation("new-consent"));
        rig.collect().await;
        let closed = rig
            .call("session/close", json!({"sessionId":session}))
            .await;
        assert!(closed.get("result").is_some(), "{closed}");
    }
}
