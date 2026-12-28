use crate::common;
use acp::ProtocolFlavor;
use common::runtime::AcpTestRig;
use serde_json::json;
#[tokio::test]
async fn sessions_and_replay_gate() {
    let mut rig = AcpTestRig::start(ProtocolFlavor::V1).await;
    rig.initialize().await;
    let cwd = rig.cwd().to_path_buf();
    let created = rig
        .call("session/new", json!({"cwd":cwd,"mcpServers":[]}))
        .await;
    let id = created["result"]["sessionId"].as_str().unwrap().to_string();
    let listed = rig.call("session/list", json!({"cwd":cwd})).await;
    assert_eq!(listed["result"]["sessions"][0]["sessionId"], id, "{listed}");
    let closed = rig.call("session/close", json!({"sessionId":id})).await;
    assert!(closed.get("result").is_some(), "{closed}");
    let resumed = rig
        .call(
            "session/resume",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    assert!(resumed["result"]["configOptions"].is_array(), "{resumed}");
    assert_eq!(rig.session_count(), 1);
}

#[tokio::test]
async fn remote_workspace_new_list_resume_never_canonicalizes_local_cwd_or_crosses_namespace() {
    let home = tempfile::tempdir().unwrap();
    let storage = acp::SessionStorageLayout {
        root: home.path().into(),
    };
    let mut rig = AcpTestRig::start_with_namespace(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        std::sync::Arc::new(acp::ShellSessionFactory::new(storage.clone())),
        home,
        "remote-one",
    )
    .await;
    rig.set_client_capabilities(json!({"fs":{"readTextFile":true,"writeTextFile":true}}));
    rig.initialize().await;
    let cwd = "/acp-remote-workspace-does-not-exist-on-host/project";
    assert!(!std::path::Path::new(cwd).exists());
    let created = rig
        .call("session/new", json!({"cwd":cwd,"mcpServers":[]}))
        .await;
    let id = created["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("{created}"))
        .to_string();
    let listed = rig.call("session/list", json!({"cwd":cwd})).await;
    assert_eq!(listed["result"]["sessions"][0]["sessionId"], id, "{listed}");
    let closed = rig.call("session/close", json!({"sessionId":id})).await;
    assert!(closed.get("result").is_some(), "{closed}");
    let resumed = rig
        .call(
            "session/resume",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    assert!(resumed.get("result").is_some(), "{resumed}");
    let mut other = AcpTestRig::start_with_namespace(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        std::sync::Arc::new(acp::ShellSessionFactory::new(storage)),
        tempfile::tempdir().unwrap(),
        "remote-two",
    )
    .await;
    other.set_client_capabilities(json!({"fs":{"readTextFile":true,"writeTextFile":true}}));
    other.initialize().await;
    let listed = other.call("session/list", json!({"cwd":cwd})).await;
    assert_eq!(listed["result"]["sessions"], json!([]), "{listed}");
    let global = other.call("session/list", json!({})).await;
    assert_eq!(
        global["result"]["sessions"],
        json!([]),
        "namespace must constrain omitted-cwd list: {global}"
    );
    let wrong = other
        .call(
            "session/resume",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    assert_eq!(
        wrong["error"]["code"],
        acp::ProtocolError::RESOURCE_NOT_FOUND,
        "{wrong}"
    );
}

#[tokio::test]
async fn cwd_identity_roots_and_invalid_ids_are_checked_on_the_wire() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let mut rig = AcpTestRig::start(flavor).await;
        rig.initialize().await;
        let cwd = rig.cwd().to_path_buf();
        let extra = cwd.parent().unwrap().join("additional");
        let other = cwd.parent().unwrap().join("other");
        std::fs::create_dir_all(&extra).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let created = rig
            .call(
                "session/new",
                json!({"cwd":cwd,"additionalDirectories":[extra],"mcpServers":[]}),
            )
            .await;
        let id = created["result"]["sessionId"].as_str().unwrap().to_string();
        let listed = rig.call("session/list", json!({"cwd":cwd})).await;
        assert_eq!(
            listed["result"]["sessions"][0]["additionalDirectories"],
            json!([std::fs::canonicalize(&extra).unwrap()]),
            "{listed}"
        );
        let second = rig
            .call("session/new", json!({"cwd":other,"mcpServers":[]}))
            .await;
        assert!(second["result"]["sessionId"].is_string(), "{second}");
        let wrong = rig
            .call(
                "session/resume",
                json!({"sessionId":id,"cwd":other,"mcpServers":[]}),
            )
            .await;
        assert_eq!(wrong["error"]["code"], -32002, "{wrong}");
        assert_eq!(rig.session_count(), 2);
        for invalid in ["../secret", "/tmp/secret", "not-a-uuid"] {
            let bad = rig
                .call(
                    "session/resume",
                    json!({"sessionId":invalid,"cwd":cwd,"mcpServers":[]}),
                )
                .await;
            assert_eq!(bad["error"]["code"], -32602, "{bad}");
        }
        let resumed = rig
            .call(
                "session/resume",
                json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
            )
            .await;
        assert!(resumed.get("result").is_some(), "{resumed}");
        let listed = rig.call("session/list", json!({"cwd":cwd})).await;
        assert!(
            listed["result"]["sessions"][0]["additionalDirectories"]
                .as_array()
                .is_none_or(|roots| roots.is_empty()),
            "roots must be redeclared: {listed}"
        );
    }
}

#[test]
fn catalog_pagination_is_frozen_bound_and_expires() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("cwd");
    std::fs::create_dir(&cwd).unwrap();
    let layout = acp::SessionStorageLayout {
        root: home.path().to_path_buf(),
    };
    let workspace = protocol::WorkspaceIdentity::new("local".into(), cwd.clone(), vec![]).unwrap();
    let mut ids = std::collections::BTreeSet::new();
    for _ in 0..105 {
        ids.insert(chat::create_session(&layout, &workspace).unwrap().0);
    }
    let clock = std::sync::Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
    let clock_for_catalog = clock.clone();
    let catalog = acp::SessionCatalogService::with_clock(layout.clone(), move || {
        *clock_for_catalog.lock().unwrap()
    });
    let owner = acp::ConnectionId::fresh();
    let first = catalog.list(Some(&cwd), None, owner).unwrap();
    assert_eq!(first.items.len(), 100);
    let cursor = first.next_cursor.unwrap();
    assert!(catalog
        .list(None, Some(&cursor), acp::ConnectionId::fresh())
        .is_err());
    chat::create_session(&layout, &workspace).unwrap();
    let last = catalog.list(None, Some(&cursor), owner).unwrap();
    assert_eq!(last.items.len(), 5);
    let actual: std::collections::BTreeSet<_> = first
        .items
        .into_iter()
        .chain(last.items)
        .map(|i| i.session_id)
        .collect();
    assert_eq!(actual, ids);
    *clock.lock().unwrap() += std::time::Duration::from_secs(301);
    assert!(catalog.list(None, Some(&cursor), owner).is_err());
    assert!(catalog.resolve("../../secret", &cwd).is_err());
}

struct CaptureFactory {
    shell: acp::ShellSessionFactory,
    handles: std::sync::Arc<std::sync::Mutex<Vec<std::sync::Arc<shell::SessionHandle>>>>,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_v1_consumer_faults_on_corrupt_journal() {
    idle_consumer_fault(ProtocolFlavor::V1, "journal").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_v2_consumer_faults_on_corrupt_journal() {
    idle_consumer_fault(ProtocolFlavor::V2, "journal").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_v2_transient_journal_fault_preserves_connection_for_retry() {
    idle_consumer_fault(ProtocolFlavor::V2, "transient").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_v1_consumer_faults_on_required_config_rejection() {
    idle_consumer_fault(ProtocolFlavor::V1, "config").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_v1_transient_journal_fault_preserves_connection_for_retry() {
    idle_consumer_fault(ProtocolFlavor::V1, "transient").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_v1_consumer_faults_on_partial_outbox_admission_and_waits_writer() {
    idle_consumer_fault(ProtocolFlavor::V1, "outbox").await;
}
#[tokio::test]
async fn idle_v1_barrier_timeout_retains_source_until_actual_writer_receipt() {
    let home = tempfile::tempdir().unwrap();
    let handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let factory = std::sync::Arc::new(CaptureFactory {
        shell: acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_sampler_factory(|| {
            sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
                sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant(
                        "guarded output".repeat(1024),
                        vec![],
                    ),
                },
            ])])
            .0
        }),
        handles: handles.clone(),
    });
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits {
            cleanup_hard: std::time::Duration::from_millis(100),
            ..Default::default()
        },
        factory,
        home,
    )
    .await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let handle = handles.lock().unwrap()[0].clone();
    let cell = rig.gateway().lifecycle().session(&id).unwrap();
    rig.gate().pause();
    let (reply, _receipt) = tokio::sync::oneshot::channel();
    handle.send(shell::SessionCommand::Prompt {
        prompt_id: "idle-writer-timeout".into(),
        text: "real source body".repeat(1024),
        image_spans: vec![],
        route: shell::session::FollowUpRoute::Queue,
        respond_to: reply,
        accepted_to: None,
        client_submission: None,
    });
    tokio::time::timeout(std::time::Duration::from_secs(13), async {
        while cell.consumer_failure().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(rig.outbox_queued_bytes() > 0);
    assert!(
        rig.content_bytes() > rig.writer_idle_bytes(),
        "barrier timeout does not prove the source content was flushed or discarded"
    );
    let failed = tokio::time::timeout(std::time::Duration::from_secs(2), cell.close())
        .await
        .expect("close must return a bounded diagnostic")
        .expect_err("unconfirmed writer must keep its source guards");
    assert!(failed.message.contains("not confirmed"));
    assert!(rig.content_bytes() > rig.writer_idle_bytes());
    assert!(
        rig.session_count() > 0,
        "unknown shutdown retains the resident slot"
    );
    let first_close = rig
        .begin_call("session/close", json!({"sessionId":id}))
        .await;
    let first_ticket = rig.response_ticket(&first_close).await;
    assert!(rig.gateway_ticket_flush(first_ticket).is_none());
    assert!(rig.content_bytes() > rig.writer_idle_bytes());
    rig.gate().resume();
    let first = rig.wait_id(&first_close).await;
    assert!(
        first.get("error").is_some(),
        "first failed close response must really reach the SDK client: {first}"
    );
    let retry = rig
        .begin_call("session/close", json!({"sessionId":id}))
        .await;
    let closed = rig.wait_id(&retry).await;
    assert!(
        closed.get("result").is_some(),
        "retry reply must precede connection cleanup: {closed}"
    );
    let closed_connection = rig.wait_id("post-close-connection-shutdown").await;
    assert_eq!(closed_connection["error"]["message"], "connection closed");
    rig.join_agent().await;
    assert_eq!(rig.content_bytes(), 0);
}

async fn wait_for_actor_exit(handle: &shell::SessionHandle) {
    let probe = handle.actor_exit_probe();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !probe.exited() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("session actor did not exit");
}

async fn idle_consumer_fault(flavor: ProtocolFlavor, kind: &str) {
    let home = tempfile::tempdir().unwrap();
    let handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let factory = std::sync::Arc::new(CaptureFactory {
        shell: acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().into(),
        }),
        handles: handles.clone(),
    });
    let mut limits = acp::ServerLimits::default();
    if kind == "outbox" {
        limits.outbound_items = 1;
        limits.outbound_reserved_items = 0;
    }
    let mut rig = AcpTestRig::start_with_factory(flavor, limits, factory, home).await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let handle = handles.lock().unwrap()[0].clone();
    let cell = rig.gateway().lifecycle().session(&id).unwrap();
    if kind == "journal" || kind == "transient" {
        if kind == "journal" {
            std::fs::write(
                chat::projection_path(&handle.session_path()),
                b"corrupt-public-journal\n",
            )
            .unwrap();
        } else {
            acp::fail_next_journal_appends(&handle.session_path(), 1);
        }
        let (reply, _receipt) = tokio::sync::oneshot::channel();
        handle.send(shell::SessionCommand::Prompt {
            prompt_id: "idle-failure".into(),
            text: "real idle native source".into(),
            image_spans: vec![],
            route: shell::session::FollowUpRoute::Queue,
            respond_to: reply,
            accepted_to: None,
            client_submission: None,
        });
    } else {
        if kind == "config" {
            acp::reject_next_config_update_for(id.clone());
        }
        if kind == "outbox" {
            rig.gate().pause();
        }
        handle
            .submit_config(
                shell::SessionConfigChange::PermissionMode(shell::PermissionMode::AcceptEdits),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
    }
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while cell.consumer_failure().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok(),
        "idle {kind} failure must become diagnosable and close admission"
    );
    if kind == "outbox" {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while rig.queued_bytes() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(
            rig.outbox_queued_bytes() > 0,
            "first config notification must actually be queued"
        );
        let pending = rig
            .begin_call(
                "session/prompt",
                json!({"sessionId":id,"prompt":[{"type":"text","text":"must-be-refused"}]}),
            )
            .await;
        assert!(rig.session_count() > 0);
        rig.gate().resume();
        let _ = rig.wait_id(&pending).await;
    } else if kind == "transient" {
        let list = rig.call("session/list", json!({})).await;
        assert!(
            list.get("result").is_some(),
            "temporary journal failure must preserve the connection: {list}"
        );
        let closed = rig.call("session/close", json!({"sessionId":id})).await;
        assert!(
            closed.get("result").is_some(),
            "the retained journal owner must be retried: {closed}"
        );
    } else {
        let closed = rig.wait_id("connection-must-close-after-idle-fault").await;
        assert_eq!(closed["error"]["message"], "connection closed");
        // The consumer only enqueues Shutdown. Transport EOF and even the
        // serving task's exit can precede the actor's final writes.
        rig.join_agent().await;
        wait_for_actor_exit(&handle).await;
    }
    assert!(cell.consumer_failure().is_some());
}

#[tokio::test]
async fn new_load_resume_already_own_the_only_event_receiver_and_close_drops_queued_content() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let home = tempfile::tempdir().unwrap();
        let handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let factory = std::sync::Arc::new(CaptureFactory {
            shell: acp::ShellSessionFactory::new(acp::SessionStorageLayout {
                root: home.path().into(),
            })
            .with_sampler_factory(|| {
                sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
                    sampler::SamplingEvent::TextDelta {
                        request_id: String::new(),
                        text: "unread-output".repeat(4096),
                    },
                    sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant(
                            "unread-output".repeat(4096),
                            vec![],
                        ),
                    },
                ])])
                .0
            }),
            handles: handles.clone(),
        });
        let mut rig =
            AcpTestRig::start_with_factory(flavor, acp::ServerLimits::default(), factory, home)
                .await;
        rig.initialize().await;
        let id = rig.open_session().await;
        let cwd = rig.cwd().to_path_buf();
        for method in [
            "new",
            "session/resume",
            if flavor == ProtocolFlavor::V1 {
                "session/load"
            } else {
                "session/resume"
            },
        ] {
            if method != "new" {
                let response = rig
                    .call(method, json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}))
                    .await;
                assert!(response.get("result").is_some(), "{response}");
            }
            let handle = handles.lock().unwrap().last().unwrap().clone();
            assert!(
                handle.subscribe().is_err(),
                "{method} must already own one permanent event receiver"
            );
        }
        let handle = handles.lock().unwrap().last().unwrap().clone();
        handle
            .submit_config(
                shell::SessionConfigChange::PermissionMode(shell::PermissionMode::AcceptEdits),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
        let update = rig.wait_update("config_option_update").await;
        assert!(update.to_string().contains("accept-edits"));
        if flavor == ProtocolFlavor::V1 {
            rig.wait_update("current_mode_update").await;
        }
        rig.gate().pause();
        let (reply, receipt) = tokio::sync::oneshot::channel();
        handle.send(shell::SessionCommand::Prompt {
            prompt_id: "native-idle-event-producer".into(),
            text: "source content still requires a write receipt".repeat(1024),
            image_spans: vec![],
            route: shell::session::FollowUpRoute::Queue,
            respond_to: reply,
            accepted_to: None,
            client_submission: None,
        });
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while rig.queued_bytes() == 0 || rig.content_bytes() <= rig.writer_idle_bytes() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(
            rig.content_bytes() > rig.writer_idle_bytes(),
            "queued idle event must retain its content until writer receipt"
        );
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(3), receipt)
            .await
            .unwrap();
        assert!(outcome.is_ok());
        if flavor == ProtocolFlavor::V2 {
            let before = rig.outbox_queued_bytes();
            handle
                .submit_config(
                    shell::SessionConfigChange::PermissionMode(shell::PermissionMode::Default),
                    tokio_util::sync::CancellationToken::new(),
                )
                .await
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while rig.outbox_queued_bytes() <= before {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("idle configuration notification admitted behind slow writer");
        }
        handle.send(shell::SessionCommand::ReleaseTurn {
            prompt_id: "native-idle-event-producer".into(),
        });
        let (reply, _receipt) = tokio::sync::oneshot::channel();
        handle.send(shell::SessionCommand::Prompt {
            prompt_id: "queued-native-source".into(),
            text: "unread source".repeat(4096),
            image_spans: vec![],
            route: shell::session::FollowUpRoute::Queue,
            respond_to: reply,
            accepted_to: None,
            client_submission: None,
        });
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while handle.pending_event_content_bytes() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_|panic!("unread queue not established: flavor={flavor:?}, failure={:?}, content={}, queued={}",rig.gateway().lifecycle().session(&id).unwrap().consumer_failure(),rig.content_bytes(),rig.queued_bytes()));
        assert!(
            handle.pending_event_content_bytes() > 0,
            "native output must still be unread behind the blocked writer"
        );
        let cell = rig.gateway().lifecycle().session(&id).unwrap();
        let close = rig
            .begin_call("session/close", json!({"sessionId":id}))
            .await;
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !cell.consumer_shutdown_requested() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(
            handle.pending_event_content_bytes() > 0,
            "stop must have been requested before draining the unread queue"
        );
        rig.gate().resume();
        let closed = rig.wait_id(&close).await;
        assert!(closed.get("result").is_some(), "{closed}");
        assert_eq!(
            rig.content_bytes(),
            rig.writer_idle_bytes(),
            "retained handle clone must not retain receiver content after close"
        );
    }
}
#[async_trait::async_trait]
impl acp::SessionFactory for CaptureFactory {
    async fn prepare(
        &self,
        start: &acp::SessionStart,
        bindings: &acp::SessionBindings,
    ) -> acp::AcpResult<()> {
        self.shell.prepare(start, bindings).await
    }
    async fn create(
        &self,
        start: acp::SessionStart,
        bindings: acp::SessionBindings,
    ) -> acp::AcpResult<acp::RuntimeSession> {
        let runtime = acp::SessionFactory::create(&self.shell, start, bindings).await?;
        self.handles.lock().unwrap().push(runtime.handle.clone());
        Ok(runtime)
    }
    async fn catalog(
        &self,
        context: &acp::FactoryContext,
    ) -> acp::AcpResult<Vec<shell::RouteSnapshot>> {
        acp::SessionFactory::catalog(&self.shell, context).await
    }
}

#[tokio::test]
async fn close_waits_for_actor_and_keeps_failed_shutdown_diagnosable() {
    for fail in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let factory = std::sync::Arc::new(CaptureFactory {
            shell: acp::ShellSessionFactory::new(acp::SessionStorageLayout {
                root: home.path().to_path_buf(),
            })
            .with_sampler_factory(|| sampler::scripted_handle(vec![]).0),
            handles: handles.clone(),
        });
        let mut rig = AcpTestRig::start_with_factory(
            ProtocolFlavor::V1,
            acp::ServerLimits::default(),
            factory,
            home,
        )
        .await;
        rig.initialize().await;
        let id = rig.open_session().await;
        let handle = handles.lock().unwrap()[0].clone();
        let started = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        handle.set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
            started: started.clone(),
            release: release.clone(),
            fail_with: fail.then(|| "injected shutdown failure".into()),
        }));
        let close_id = rig
            .begin_call("session/close", json!({"sessionId":id}))
            .await;
        started.notified().await;
        rig.collect().await;
        assert!(
            rig.trace().matching(&close_id).next().is_none(),
            "close must wait for shutdown receipt"
        );
        assert_eq!(rig.session_count(), 1);
        let prompt = rig
            .call(
                "session/prompt",
                json!({"sessionId":id,"prompt":[{"type":"text","text":"must-not-run"}]}),
            )
            .await;
        assert!(prompt.get("error").is_some(), "{prompt}");
        release.notify_one();
        let closed = rig.wait_id(&close_id).await;
        if fail {
            assert!(closed.get("error").is_some(), "{closed}");
            assert_eq!(rig.session_count(), 1);
            let retried = rig.call("session/close", json!({"sessionId":id})).await;
            assert!(
                retried.get("error").is_some(),
                "failed receipt cannot become success: {retried}"
            );
        } else {
            assert!(closed.get("result").is_some(), "{closed}");
            assert_eq!(rig.session_count(), 0);
            assert!(chat::SessionWriteLease::acquire(&handle.session_path()).is_ok());
        }
    }
}

fn image_route_for_replay() -> shell::RouteSnapshot {
    shell::RouteSnapshot {
        route_name: "local".into(),
        model_id: "images".into(),
        endpoint: sampler::EndpointUpdate {
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: vec![],
            header_values: Default::default(),
            command_cwd: None,
            query_params: vec![],
            model: "images".into(),
            context_window: 64000,
            max_completion_tokens: 4096,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images: true,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
        },
        reasoning: false,
        parallel_tool_calls: None,
        startup_thinking: None,
        thinking_map: Default::default(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_route_resume_notice_uses_prepaid_source_and_closes() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let storage = tempfile::tempdir().unwrap();
        let cwd = storage.path().join("workspace");
        std::fs::create_dir(&cwd).unwrap();
        let first_factory = std::sync::Arc::new(
            acp::ShellSessionFactory::new(acp::SessionStorageLayout {
                root: storage.path().into(),
            })
            .with_route(image_route_for_replay())
            .with_sampler_factory(|| {
                sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
                    sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("seeded", vec![]),
                    },
                ])])
                .0
            }),
        );
        let mut first = AcpTestRig::start_with_factory(
            flavor,
            acp::ServerLimits::default(),
            first_factory,
            tempfile::tempdir().unwrap(),
        )
        .await;
        first.initialize().await;
        let opened = first
            .call("session/new", json!({"cwd":cwd,"mcpServers":[]}))
            .await;
        let id = opened["result"]["sessionId"].as_str().unwrap().to_owned();
        let begin = first.trace().frames.len();
        let submitted = first
            .call(
                "session/prompt",
                json!({"sessionId":id,"prompt":[{"type":"text","text":"persisted client input"}]}),
            )
            .await;
        assert!(submitted.get("result").is_some(), "{submitted}");
        if flavor == ProtocolFlavor::V2 {
            let message = submitted["result"]["messageId"]
                .as_str()
                .unwrap()
                .to_owned();
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let frames = &first.trace().frames[begin..];
                    let user = frames.iter().position(|frame| {
                        frame["params"]["update"]["sessionUpdate"] == "user_message"
                            && frame["params"]["update"]["messageId"] == message
                    });
                    if user.is_some_and(|user| {
                        frames[user + 1..]
                            .iter()
                            .any(|frame| frame["params"]["update"]["state"] == "idle")
                    }) {
                        return;
                    }
                    first.collect().await;
                }
            })
            .await
            .expect("real first turn reaches idle before close");
        } else {
            assert_eq!(submitted["result"]["stopReason"], "end_turn");
        }
        assert!(first
            .call("session/close", json!({"sessionId":id}))
            .await
            .get("result")
            .is_some());
        drop(first);
        let resumed_factory = std::sync::Arc::new(
            acp::ShellSessionFactory::new(acp::SessionStorageLayout {
                root: storage.path().into(),
            })
            .with_sampler_factory(|| sampler::scripted_handle(vec![]).0),
        );
        let mut resumed = AcpTestRig::start_with_factory(
            flavor,
            acp::ServerLimits::default(),
            resumed_factory,
            tempfile::tempdir().unwrap(),
        )
        .await;
        resumed.initialize().await;
        let before = resumed.trace().frames.len();
        let method = if flavor == ProtocolFlavor::V1 {
            "session/load"
        } else {
            "session/resume"
        };
        let loaded = resumed
            .call(method, json!({"cwd":cwd,"sessionId":id,"mcpServers":[]}))
            .await;
        assert!(loaded.get("result").is_some(), "{loaded}");
        let cell = resumed.gateway().lifecycle().session(&id).unwrap();
        let observed = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if resumed.trace().frames[before..].iter().any(|frame| {
                    frame
                        .to_string()
                        .contains("route not in config: local/images")
                }) {
                    return true;
                }
                if cell.consumer_failure().is_some() {
                    return false;
                }
                resumed.collect().await;
            }
        })
        .await
        .expect("resume route notice outcome");
        assert!(
            observed,
            "resume route notice failed: {:?}",
            cell.consumer_failure()
        );
        let closed = resumed.call("session/close", json!({"sessionId":id})).await;
        assert!(closed.get("result").is_some(), "{closed}");
    }
}

async fn assert_replay_in_another_process(root: &std::path::Path, id: &str, large_image: bool) {
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
    child
        .args(["--exact", "--ignored", "sessions::subprocess_resume_helper"])
        .env("TANDRIO_TEST_RESUME_ROOT", root)
        .env("TANDRIO_TEST_RESUME_ID", id)
        .env_remove("TANDRIO_TEST_LARGE_REPLAY")
        .kill_on_drop(true);
    if large_image {
        child.env("TANDRIO_TEST_LARGE_REPLAY", "1");
    }
    let output = child.output().await.unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "child replay failed: {stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
#[ignore = "launched by the parent replay tests with a stored session"]
async fn subprocess_resume_helper() {
    let Some(root) = std::env::var_os("TANDRIO_TEST_RESUME_ROOT") else {
        return;
    };
    let cwd = std::path::PathBuf::from(root.clone()).join("persistent-cwd");
    let id = std::env::var("TANDRIO_TEST_RESUME_ID").unwrap();
    let factory = std::sync::Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout { root: root.into() })
            .with_sampler_factory(|| sampler::scripted_handle(vec![]).0),
    );
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        tempfile::tempdir().unwrap(),
    )
    .await;
    rig.initialize().await;
    let before = rig.trace().frames.len();
    let load_id = rig
        .begin_call(
            "session/load",
            json!({"cwd":cwd,"sessionId":id,"mcpServers":[]}),
        )
        .await;
    let loaded = rig
        .try_wait_id(&load_id, std::time::Duration::from_secs(30))
        .await
        .expect("subprocess session/load timed out");
    assert!(loaded["result"]["configOptions"].is_array(), "{loaded}");
    if std::env::var_os("TANDRIO_TEST_LARGE_REPLAY").is_some() {
        use base64::Engine;
        let block = rig.trace().frames[before..]
            .iter()
            .find_map(|frame| {
                let content = &frame["params"]["update"]["content"];
                (content["type"] == "image").then_some(content)
            })
            .expect("32MiB image replay must be an official image content block");
        assert_eq!(block["mimeType"], "image/gif");
        assert_eq!(block["annotations"]["priority"], 0.75);
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(block["data"].as_str().unwrap())
            .unwrap();
        let header = base64::engine::general_purpose::STANDARD
            .decode("R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==")
            .unwrap();
        assert_eq!(decoded.len(), 32 * 1024 * 1024);
        assert!(decoded.starts_with(&header));
        assert!(decoded[header.len()..].iter().all(|byte| *byte == 0));
        serde_json::from_value::<agent_client_protocol::schema::v1::ContentBlock>(block.clone())
            .unwrap();
    } else {
        assert!(rig.trace().frames[before..]
            .iter()
            .any(|frame| frame["params"]["update"]["content"]["text"]
                == "persisted-across-processes"));
    }
    assert!(!rig.trace().contains_text("INTERNAL_REPLAY_SECRET"));
    assert_eq!(rig.session_count(), 1);
    let closed = rig.call("session/close", json!({"sessionId":id})).await;
    assert!(closed.get("result").is_some(), "{closed}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn legal_32mib_raw_image_loads_with_original_block_in_another_process() {
    use base64::Engine;
    let storage = tempfile::tempdir().unwrap();
    let cwd = storage.path().join("persistent-cwd");
    std::fs::create_dir(&cwd).unwrap();
    let route = image_route_for_replay();
    let factory = std::sync::Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: storage.path().into(),
        })
        .with_route(route)
        .with_sampler_factory(|| {
            sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
                sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("image saved", vec![]),
                },
            ])])
            .0
        }),
    );
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        tempfile::tempdir().unwrap(),
    )
    .await;
    rig.initialize().await;
    let created = rig
        .call("session/new", json!({"cwd":cwd,"mcpServers":[]}))
        .await;
    let id = created["result"]["sessionId"].as_str().unwrap().to_string();
    let mut bytes = base64::engine::general_purpose::STANDARD
        .decode("R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==")
        .unwrap();
    bytes.resize(32 * 1024 * 1024, 0);
    let block = json!({"type":"image","mimeType":"image/gif","data":base64::engine::general_purpose::STANDARD.encode(bytes),"annotations":{"priority":0.75}});
    let prompt_id = rig
        .begin_call("session/prompt", json!({"sessionId":id,"prompt":[block]}))
        .await;
    let prompt = rig
        .try_wait_id(&prompt_id, std::time::Duration::from_secs(30))
        .await
        .expect("32mib prompt timed out");
    assert!(prompt.get("result").is_some(), "{prompt}");
    let closed = rig.call("session/close", json!({"sessionId":id})).await;
    assert!(closed.get("result").is_some(), "{closed}");
    drop(rig);
    assert_replay_in_another_process(storage.path(), &id, true).await;
}

#[tokio::test]
async fn another_process_loads_the_same_root_logical_id() {
    let storage = tempfile::tempdir().unwrap();
    let cwd = storage.path().join("persistent-cwd");
    std::fs::create_dir(&cwd).unwrap();
    let handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let factory = std::sync::Arc::new(CaptureFactory {
        shell: acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: storage.path().to_path_buf(),
        })
        .with_sampler_factory(|| sampler::scripted_handle(vec![]).0),
        handles: handles.clone(),
    });
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        tempfile::tempdir().unwrap(),
    )
    .await;
    rig.initialize().await;
    let created = rig
        .call("session/new", json!({"cwd":cwd,"mcpServers":[]}))
        .await;
    let id = created["result"]["sessionId"].as_str().unwrap().to_string();
    let handle = handles.lock().unwrap()[0].clone();
    handle
        .push_item(protocol::ConversationItem::user(
            "persisted-across-processes",
        ))
        .await
        .unwrap();
    handle
        .push_item(protocol::ConversationItem::system(
            "INTERNAL_REPLAY_SECRET-system",
        ))
        .await
        .unwrap();
    handle
        .push_item(protocol::ConversationItem::system_reminder(
            "INTERNAL_REPLAY_SECRET-reminder",
        ))
        .await
        .unwrap();
    handle
        .push_item(protocol::ConversationItem::Reasoning(
            protocol::ReasoningItem {
                scope: protocol::ProviderScope::new(
                    protocol::ApiBackend::Responses,
                    "private-provider",
                    "private-model",
                ),
                text: Some("INTERNAL_REPLAY_SECRET-provider-text".into()),
                encrypted: Some("INTERNAL_REPLAY_SECRET-encrypted".into()),
                id: None,
                raw: None,
                duration_ms: None,
            },
        ))
        .await
        .unwrap();
    let closed = rig.call("session/close", json!({"sessionId":id})).await;
    assert!(closed.get("result").is_some(), "{closed}");
    assert_replay_in_another_process(storage.path(), &id, false).await;
}

struct RetryCleanup(std::sync::Arc<std::sync::atomic::AtomicUsize>);

struct HeldCleanup {
    started: std::sync::Arc<tokio::sync::Notify>,
    release: std::sync::Arc<tokio::sync::Notify>,
}
#[async_trait::async_trait]
impl acp::OwnedResource for HeldCleanup {
    async fn cleanup(&mut self) -> Result<(), acp::ResourceCleanupError> {
        self.started.notify_one();
        self.release.notified().await;
        Err(acp::ResourceCleanupError::unconfirmed(
            "held remote failure",
        ))
    }
}

#[tokio::test]
async fn dropped_lease_and_owner_cleanup_share_the_actual_inflight_receipt() {
    let registry = acp::ResourceRegistry::new(
        acp::ConnectionId::fresh(),
        tokio_util::sync::CancellationToken::new(),
    );
    let owner = acp::ResourceOwner::new(registry.connection(), "held-session");
    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let lease = registry
        .register(
            owner.clone(),
            Box::new(HeldCleanup {
                started: started.clone(),
                release: release.clone(),
            }),
        )
        .unwrap();
    drop(lease);
    started.notified().await;
    let first = registry.cleanup(owner.clone());
    let second = registry.cleanup(owner);
    tokio::pin!(first, second);
    assert!(
        futures::poll!(&mut first).is_pending(),
        "inflight Drop cleanup must not look empty"
    );
    assert!(
        futures::poll!(&mut second).is_pending(),
        "second explicit cleanup must wait same receipt"
    );
    release.notify_one();
    let (a, b) = tokio::join!(first, second);
    assert_eq!(a.unconfirmed.len(), 1);
    assert_eq!(b.unconfirmed, a.unconfirmed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn close_waits_for_drop_cleanup_receipt_and_retains_failed_resident() {
    let home = tempfile::tempdir().unwrap();
    let handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let factory = std::sync::Arc::new(CaptureFactory {
        shell: acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().into(),
        }),
        handles: handles.clone(),
    });
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let handle = handles.lock().unwrap()[0].clone();
    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let registry = rig.gateway().lifecycle().registry();
    let lease = registry
        .register(
            acp::ResourceOwner::new(registry.connection(), id.clone()),
            Box::new(HeldCleanup {
                started: started.clone(),
                release: release.clone(),
            }),
        )
        .unwrap();
    drop(lease);
    started.notified().await;
    let close = rig
        .begin_call("session/close", json!({"sessionId":id}))
        .await;
    wait_for_actor_exit(&handle).await;
    let rejected = rig
        .call(
            "session/prompt",
            json!({"sessionId":id,"prompt":[{"type":"text","text":"closed admission"}]}),
        )
        .await;
    assert!(rejected.get("error").is_some());
    assert_eq!(
        rig.session_count(),
        1,
        "a still-cleaning resource must keep the resident diagnostic object"
    );
    assert!(
        rig.trace().frames.iter().all(|frame| frame["id"] != close),
        "close cannot claim success before shared cleanup receipt"
    );
    let owner = acp::ResourceOwner::new(registry.connection(), id.clone());
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while registry.cleanup_waiters(&owner) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    release.notify_one();
    let response = rig.wait_id(&close).await;
    assert!(response.get("error").is_some(), "{response}");
    assert_eq!(rig.session_count(), 1);
}
#[async_trait::async_trait]
impl acp::OwnedResource for RetryCleanup {
    async fn cleanup(&mut self) -> Result<(), acp::ResourceCleanupError> {
        if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            Err(acp::ResourceCleanupError::unconfirmed(
                "injected remote cleanup failure",
            ))
        } else {
            Ok(())
        }
    }
}

#[tokio::test]
async fn close_retry_revisits_unconfirmed_resources_instead_of_inventing_success() {
    let mut rig = AcpTestRig::start(ProtocolFlavor::V1).await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let gateway = rig.gateway();
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let _lease = gateway
        .lifecycle()
        .registry()
        .register(
            acp::ResourceOwner::new(gateway.connection_id(), id.clone()),
            Box::new(RetryCleanup(attempts.clone())),
        )
        .unwrap();
    let first = rig.call("session/close", json!({"sessionId":id})).await;
    assert!(first.get("error").is_some(), "{first}");
    assert_eq!(rig.session_count(), 1);
    let second = rig.call("session/close", json!({"sessionId":id})).await;
    assert!(second.get("result").is_some(), "{second}");
    assert_eq!(rig.session_count(), 0);
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test]
async fn resume_rebuilds_actual_roots_mcp_and_permission_bindings() {
    let home = tempfile::tempdir().unwrap();
    let handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let factory = std::sync::Arc::new(CaptureFactory {
        shell: acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().to_path_buf(),
        })
        .with_sampler_factory(|| sampler::scripted_handle(vec![]).0),
        handles: handles.clone(),
    });
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V2,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    rig.initialize().await;
    let cwd = rig.cwd().to_path_buf();
    let extra = cwd.parent().unwrap().join("extra-root");
    std::fs::create_dir(&extra).unwrap();
    let created=rig.call("session/new",json!({"cwd":cwd,"additionalDirectories":[extra],"mcpServers":[{"type":"stdio","name":"old-client-mcp","command":"/usr/bin/false","args":[],"env":[]}]})).await;
    let id = created["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("{created}"))
        .to_string();
    let old = handles.lock().unwrap()[0].clone();
    assert_eq!(
        old.inheritance().unwrap().workspace.roots(),
        &[
            std::fs::canonicalize(&cwd).unwrap(),
            std::fs::canonicalize(&extra).unwrap()
        ]
    );
    assert!(old
        .mcp_snapshot()
        .unwrap()
        .statuses
        .contains_key("old-client-mcp"));
    let invalid=rig.call("session/resume",json!({"sessionId":id,"cwd":cwd,"additionalDirectories":[extra.join("missing")],"mcpServers":[]})).await;
    assert!(
        invalid.get("error").is_some(),
        "invalid new roots must fail before switch: {invalid}"
    );
    assert_eq!(handles.lock().unwrap().len(), 1);
    assert!(
        old.config_snapshot().await.is_ok(),
        "prepare failure must preserve the resident actor"
    );
    let changed = rig
        .call(
            "session/set_config_option",
            json!({"sessionId":id,"configId":"mode","type":"id","value":"accept-edits"}),
        )
        .await;
    assert!(changed.get("result").is_some(), "{changed}");
    let resumed = rig
        .call(
            "session/resume",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    assert!(resumed.get("result").is_some(), "{resumed}");
    let new = handles.lock().unwrap()[1].clone();
    assert_eq!(new.session_id(), old.session_id());
    assert_eq!(
        new.inheritance().unwrap().workspace.roots(),
        &[std::fs::canonicalize(cwd).unwrap()]
    );
    assert!(!new
        .mcp_snapshot()
        .is_some_and(|snapshot| snapshot.statuses.contains_key("old-client-mcp")));
    assert_eq!(
        new.config_snapshot().await.unwrap().mode,
        shell::PermissionMode::AcceptEdits
    );
    assert!(
        old.config_snapshot().await.is_err(),
        "old runtime must be stopped"
    );
}

struct FailedSetupFactory {
    inner: CaptureFactory,
    stop_history: bool,
}
#[async_trait::async_trait]
impl acp::SessionFactory for FailedSetupFactory {
    async fn create(
        &self,
        start: acp::SessionStart,
        bindings: acp::SessionBindings,
    ) -> acp::AcpResult<acp::RuntimeSession> {
        let runtime = acp::SessionFactory::create(&self.inner, start, bindings).await?;
        if self.stop_history {
            runtime.handle.shutdown_history().await.unwrap();
        } else {
            runtime.handle.shutdown().await.unwrap();
        }
        Ok(runtime)
    }
    async fn catalog(
        &self,
        context: &acp::FactoryContext,
    ) -> acp::AcpResult<Vec<shell::RouteSnapshot>> {
        self.inner.catalog(context).await
    }
}

#[tokio::test]
async fn failed_history_initialization_and_config_response_reclaim_unpublished_runtime() {
    for stop_history in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let factory = std::sync::Arc::new(FailedSetupFactory {
            inner: CaptureFactory {
                shell: acp::ShellSessionFactory::new(acp::SessionStorageLayout {
                    root: home.path().to_path_buf(),
                })
                .with_sampler_factory(|| sampler::scripted_handle(vec![]).0),
                handles: handles.clone(),
            },
            stop_history,
        });
        let mut rig = AcpTestRig::start_with_factory(
            ProtocolFlavor::V1,
            acp::ServerLimits::default(),
            factory,
            home,
        )
        .await;
        rig.initialize().await;
        let cwd = rig.cwd().to_path_buf();
        let failed = rig
            .call("session/new", json!({"cwd":cwd,"mcpServers":[]}))
            .await;
        assert!(failed.get("error").is_some(), "{failed}");
        assert_eq!(
            rig.session_count(),
            0,
            "unpublished runtime must be reclaimed"
        );
        let handle = handles.lock().unwrap()[0].clone();
        assert!(handle.config_snapshot().await.is_err());
        assert!(
            chat::SessionWriteLease::acquire(&handle.session_path()).is_ok(),
            "history writer must be joined despite a retained handle clone"
        );
    }
}

#[tokio::test]
async fn running_restore_rejects_before_rebinding_or_replay() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let mut rig = AcpTestRig::start(flavor).await;
        rig.initialize().await;
        let id = rig.open_session().await;
        let running = rig
            .begin_call(
                "session/prompt",
                json!({"sessionId":id,"prompt":[{"type":"text","text":"hold"}]}),
            )
            .await;
        let cell = rig.gateway().lifecycle().session(&id).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !cell.is_busy() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let cwd = rig.cwd().to_path_buf();
        let root = cwd.parent().unwrap().join("must-not-activate");
        std::fs::create_dir(&root).unwrap();
        let method = if flavor == ProtocolFlavor::V1 {
            "session/load"
        } else {
            "session/resume"
        };
        let rejected=rig.call(method,json!({"sessionId":id,"cwd":cwd,"additionalDirectories":[root],"mcpServers":[],"replayFrom":{"type":"start"}})).await;
        assert_eq!(rejected["error"]["code"], -32600, "{rejected}");
        assert_eq!(rig.session_count(), 1);
        let listed = rig.call("session/list", json!({"cwd":cwd})).await;
        assert!(listed["result"]["sessions"][0]["additionalDirectories"]
            .as_array()
            .is_none_or(|roots| roots.is_empty()));
        rig.notify("session/cancel", json!({"sessionId":id})).await;
        if flavor == ProtocolFlavor::V1 {
            assert_eq!(
                rig.wait_id(&running).await["result"]["stopReason"],
                "cancelled"
            );
        } else {
            assert!(rig.wait_id(&running).await.get("result").is_some());
        }
        rig.close_session(&id).await;
    }
}

#[tokio::test]
async fn late_shutdown_receipt_retries_after_timeout_without_freeing_the_slot() {
    let home = tempfile::tempdir().unwrap();
    let handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let factory = std::sync::Arc::new(CaptureFactory {
        shell: acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().to_path_buf(),
        })
        .with_sampler_factory(|| sampler::scripted_handle(vec![]).0),
        handles: handles.clone(),
    });
    let limits = acp::ServerLimits {
        cleanup_hard: std::time::Duration::from_millis(100),
        ..Default::default()
    };
    let mut rig = AcpTestRig::start_with_factory(ProtocolFlavor::V1, limits, factory, home).await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let handle = handles.lock().unwrap()[0].clone();
    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    handle.set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
        started: started.clone(),
        release: release.clone(),
        fail_with: None,
    }));
    let close = rig
        .begin_call("session/close", json!({"sessionId":id}))
        .await;
    started.notified().await;
    let timed_out = rig.wait_id(&close).await;
    assert!(timed_out.get("error").is_some());
    assert_eq!(rig.session_count(), 1);
    release.notify_one();
    handle.shutdown().await.unwrap();
    let retried = rig.call("session/close", json!({"sessionId":id})).await;
    assert!(retried.get("result").is_some(), "{retried}");
    assert_eq!(rig.session_count(), 0);
}

struct ReplacementGateFactory {
    inner: CaptureFactory,
    calls: std::sync::atomic::AtomicUsize,
    entered: std::sync::Arc<tokio::sync::Notify>,
    release: std::sync::Arc<tokio::sync::Notify>,
}
#[async_trait::async_trait]
impl acp::SessionFactory for ReplacementGateFactory {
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
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.inner.create(start, bindings).await
    }
    async fn catalog(
        &self,
        context: &acp::FactoryContext,
    ) -> acp::AcpResult<Vec<shell::RouteSnapshot>> {
        self.inner.catalog(context).await
    }
}

#[tokio::test]
async fn replacement_keeps_the_resident_slot_reserved_until_publish() {
    let home = tempfile::tempdir().unwrap();
    let handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let factory = std::sync::Arc::new(ReplacementGateFactory {
        inner: CaptureFactory {
            shell: acp::ShellSessionFactory::new(acp::SessionStorageLayout {
                root: home.path().to_path_buf(),
            })
            .with_sampler_factory(|| sampler::scripted_handle(vec![]).0),
            handles: handles.clone(),
        },
        calls: std::sync::atomic::AtomicUsize::new(0),
        entered: entered.clone(),
        release: release.clone(),
    });
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits {
            resident_sessions: 1,
            ..Default::default()
        },
        factory,
        home,
    )
    .await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let cwd = rig.cwd().to_path_buf();
    let resumed = rig
        .begin_call(
            "session/resume",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    entered.notified().await;
    assert_eq!(rig.session_count(), 1);
    let old = handles.lock().unwrap()[0].clone();
    assert!(old.config_snapshot().await.is_err());
    let excess = rig
        .call("session/new", json!({"cwd":cwd,"mcpServers":[]}))
        .await;
    assert!(
        excess.get("error").is_some(),
        "replacing resident slot cannot be stolen: {excess}"
    );
    release.notify_one();
    assert!(rig.wait_id(&resumed).await.get("result").is_some());
    assert_eq!(rig.session_count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn soft_close_timeout_keeps_the_actual_cleanup_running_until_writer_stops() {
    let home = tempfile::tempdir().unwrap();
    let handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let factory = std::sync::Arc::new(CaptureFactory {
        shell: acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().to_path_buf(),
        })
        .with_sampler_factory(|| sampler::scripted_handle(vec![]).0),
        handles: handles.clone(),
    });
    let limits = acp::ServerLimits {
        cleanup_soft: std::time::Duration::from_millis(100),
        cleanup_hard: std::time::Duration::from_secs(3),
        ..Default::default()
    };
    let mut rig = AcpTestRig::start_with_factory(ProtocolFlavor::V1, limits, factory, home).await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let handle = handles.lock().unwrap()[0].clone();
    let path = handle.session_path();
    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    handle.set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
        started: started.clone(),
        release: release.clone(),
        fail_with: None,
    }));
    let cell = rig.gateway().lifecycle().session(&id).unwrap();
    let close = tokio::spawn({
        let cell = cell.clone();
        async move { cell.close().await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    let error = tokio::time::timeout(std::time::Duration::from_secs(2), close)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error.message.contains("not confirmed"), "{error:?}");
    assert!(
        chat::SessionWriteLease::acquire(&path).is_err(),
        "the real writer lease remains held at the soft deadline"
    );
    release.notify_one();
    // Do not issue a second close or shutdown here: the owned cleanup must
    // progress on its own until the actual history writer has joined.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if let Ok(lease) = chat::SessionWriteLease::acquire(&path) {
                drop(lease);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the same owned cleanup must finish after the soft waiter returns");
    assert!(cell.close().await.is_ok());
}

#[tokio::test]
async fn damaged_manifest_is_diagnosed_on_list_and_repaired_on_resume() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let mut rig = AcpTestRig::start(flavor).await;
        rig.initialize().await;
        let cwd = rig.cwd().to_path_buf();
        let created = rig
            .call("session/new", json!({"cwd":cwd,"mcpServers":[]}))
            .await;
        let id = created["result"]["sessionId"].as_str().unwrap();
        let path = rig
            .startup_history_root()
            .unwrap()
            .join(chat::cwd_hash(&cwd).unwrap())
            .join(format!("{id}.jsonl"));
        let manifest = chat::session_manifest_path(&path);
        let closed = rig.call("session/close", json!({"sessionId":id})).await;
        assert!(closed.get("result").is_some(), "{closed}");
        std::fs::write(&manifest, b"{broken").unwrap();
        let page = rig.call("session/list", json!({"cwd":cwd})).await;
        assert_eq!(page["result"]["sessions"][0]["sessionId"], id, "{page}");
        let diagnostic = &page["result"]["_meta"]["tandrio"]["diagnostics"][0];
        assert!(
            diagnostic.as_str().is_some_and(|s| s.contains(id)),
            "{page}"
        );
        assert_eq!(std::fs::read(&manifest).unwrap(), b"{broken");
        let resumed = rig
            .call(
                "session/resume",
                json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
            )
            .await;
        assert!(resumed.get("result").is_some(), "{resumed}");
        let page = rig.call("session/list", json!({"cwd":cwd})).await;
        assert!(
            page["result"]["_meta"]["tandrio"]["diagnostics"].is_null(),
            "{page}"
        );
        assert_eq!(page["result"]["sessions"][0]["sessionId"], id);

        // The factory persists the client workspace again after opening chat.
        // That second write must retain metadata recovered by the first one.
        let closed = rig.call("session/close", json!({"sessionId":id})).await;
        assert!(closed.get("result").is_some(), "{closed}");
        let mut partial: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
        partial["parent_session_id"] = json!("11111111-1111-4111-8111-111111111111");
        partial["title"] = json!("Saved title");
        partial["updated_at"] = json!(42);
        std::fs::write(&manifest, serde_json::to_vec(&partial).unwrap()).unwrap();
        let resumed = rig
            .call(
                "session/resume",
                json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
            )
            .await;
        assert!(resumed.get("result").is_some(), "{resumed}");
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
        assert_eq!(saved["parent_session_id"], partial["parent_session_id"]);
        assert_eq!(saved["title"], partial["title"]);
        assert!(saved["updated_at"].is_string());
    }
}
