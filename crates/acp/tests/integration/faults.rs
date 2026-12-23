//! Fault combinations for the five review focuses. Gates order the races.

use std::path::PathBuf;
use std::sync::Arc;

use acp::{FsCaps, ProtocolFlavor, ServerLimits};
use protocol::WorkspaceIdentity;
use serde_json::json;
use tokio::sync::Notify;
use tools::{
    BackendErrorKind, BackendOperationContext, CommandSpec, ExecutionOwner, FileBackend,
    FileIntent, SandboxRequirement, WritePrecondition,
};

use crate::common;

use common::matrix::FaultScheduler;
use common::runtime::AcpTestRig;

fn op() -> BackendOperationContext {
    BackendOperationContext {
        owner: ExecutionOwner {
            session_id: "fault".into(),
            executor_id: None,
            turn_id: None,
        },
        cancel: tokio_util::sync::CancellationToken::new(),
        phase: tools::ReadGuardPhase::Preview,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_receipt_failure_does_not_claim_insert() {
    let scheduler = FaultScheduler::new();
    let probes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let home = tempfile::tempdir().unwrap();
    let probe_slot = Arc::clone(&probes);
    let factory = Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().to_path_buf(),
        })
        .with_sampler_factory(move || {
            let (handle, probe) = sampler::scripted_handle(vec![
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("should-not-run", vec![]),
                }]),
            ]);
            probe_slot.lock().expect("probes").push(probe);
            handle
        }),
    );
    let mut rig =
        AcpTestRig::start_with_factory(ProtocolFlavor::V2, ServerLimits::default(), factory, home)
            .await;
    rig.initialize().await;
    let session = rig.open_session().await;
    let path = session_file(rig.cwd().parent().expect("home"), &session);
    let body = "receipt-body-task27";
    chat::client_insert_fault::arm(&path, chat::client_insert_fault::InsertPoint::Receipt);
    let reader = {
        let scheduler = Arc::clone(&scheduler);
        let path = path.clone();
        tokio::spawn(async move {
            scheduler.wait("closed").await;
            std::fs::read_to_string(&path).unwrap_or_default()
        })
    };
    let closed = rig
        .call(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type":"text","text": body}]}),
        )
        .await;
    let rendered = closed.to_string();
    assert!(
        !rendered.contains("not inserted"),
        "a committed write with a failed receipt is not definitely absent: {closed}"
    );
    assert!(
        rig.trace().closed || rendered.contains("connection closed"),
        "uncertainty closes the connection: {closed}"
    );
    scheduler.release("closed");
    let recovered = reader.await.expect("reader");
    assert_eq!(
        recovered.lines().filter(|line| line.contains(body)).count(),
        1,
        "recovery must see the committed prompt once: {recovered}"
    );
    let submits: u32 = probes
        .lock()
        .expect("probes")
        .iter()
        .map(|probe| probe.submits.load(std::sync::atomic::Ordering::SeqCst))
        .sum();
    assert_eq!(submits, 0, "recovery must not execute the uncertain prompt");
    assert_eq!(
        std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter(|line| line.contains(body))
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_half_fs_does_not_claim_cas() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("workspace");
    std::fs::create_dir_all(&cwd).unwrap();
    let workspace = WorkspaceIdentity::new("native".into(), cwd.clone(), Vec::new()).unwrap();
    let backend = acp::select_file_backend(FsCaps::new(true, false), &workspace, None)
        .expect("one read cap still has a single backend");
    let identity = backend
        .resolve(&PathBuf::from("note.txt"), FileIntent::Write, &op())
        .await
        .expect("resolve");
    let write = backend
        .write_text(
            &identity,
            "changed-after-auth",
            WritePrecondition::AtomicRevision(tools::TextRevision {
                token: "not-a-cas".into(),
            }),
            &op(),
        )
        .await
        .expect_err("half capability must not invent CAS");
    assert_eq!(write.kind(), BackendErrorKind::Unsupported);
    assert!(!cwd.join("note.txt").exists());

    let native_root = home.path().join("native");
    std::fs::create_dir_all(&native_root).unwrap();
    let note = native_root.join("buffer.txt");
    std::fs::write(&note, "before-auth").unwrap();
    let native_workspace =
        WorkspaceIdentity::new("native".into(), native_root.clone(), Vec::new()).unwrap();
    let native = tools::NativeFileBackend::new(
        native_workspace,
        tools::SessionPolicy::default(),
        tools::FileOpLock::new(),
    );
    let identity = native
        .resolve(&note, FileIntent::Read, &op())
        .await
        .expect("resolve before");
    let before = native
        .read_text(&identity, &op())
        .await
        .expect("read before");
    let tools::TextSnapshot::Present { revision, text } = before else {
        panic!("buffer missing before auth");
    };
    assert_eq!(text, "before-auth");
    let barrier = FaultScheduler::barrier(2);
    let editor_barrier = Arc::clone(&barrier);
    let editor_note = note.clone();
    let editor = tokio::spawn(async move {
        editor_barrier.wait().await;
        std::fs::write(&editor_note, "after-auth").unwrap();
    });
    barrier.wait().await;
    editor.await.unwrap();
    let stale = native
        .write_text(
            &identity,
            "commit-source",
            WritePrecondition::CheckRevision(revision),
            &op(),
        )
        .await
        .expect_err("the post-auth buffer is a different source");
    assert_eq!(stale.kind(), BackendErrorKind::Conflict);
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "after-auth");
    assert_ne!(std::fs::read_to_string(&note).unwrap(), "commit-source");
    assert_ne!(std::fs::read_to_string(&note).unwrap(), "before-auth");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_disabled_provider_keeps_the_turn_snapshot() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let child_routes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let probes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let handles = Arc::new(std::sync::Mutex::new(Vec::new()));
    let catalogs = Arc::new(std::sync::Mutex::new(Vec::new()));
    let home = tempfile::tempdir().unwrap();
    let started_gate = Arc::clone(&started);
    let release_gate = Arc::clone(&release);
    let recorded = Arc::clone(&child_routes);
    let probe_slot = Arc::clone(&probes);
    let handle_slot = Arc::clone(&handles);
    let catalog_slot = Arc::clone(&catalogs);
    let mut provider_b = committed().route.clone();
    provider_b.route_name = "provider/b".into();
    provider_b.model_id = "other/model".into();
    provider_b.endpoint.model = "other/model".into();
    provider_b.endpoint.base_url = "https://provider-b.test/v1".into();
    let inner = acp::ShellSessionFactory::new(acp::SessionStorageLayout {
        root: home.path().to_path_buf(),
    })
    .with_route(committed().route)
    .with_extra_routes(vec![provider_b])
    .with_subagents()
    .with_sampler_factory(move || {
        let (handle, probe) = sampler::scripted_handle(vec![
            sampler::ScriptedResponse::Gated {
                started: Arc::clone(&started_gate),
                release: Arc::clone(&release_gate),
                events: vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("selected-b", vec![]),
                }],
            },
            sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("must-not-sample-b", vec![]),
            }]),
        ]);
        probe_slot.lock().expect("probes").push(probe);
        handle
    })
    .with_child_sampler_factory(move |config| {
        recorded
            .lock()
            .expect("child routes")
            .push(config.route.route_name.clone());
        sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
            sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("child-same-provider", vec![]),
            },
        ])])
        .0
    });
    let factory = Arc::new(RecordingFactory {
        inner,
        handles: handle_slot,
        catalogs: catalog_slot,
    });
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        ServerLimits::default(),
        factory.clone(),
        home,
    )
    .await;
    rig.set_client_capabilities(
        json!({"_meta":{"tandrio":{"version":1,"legacyModelSelection":{}}},"subagents":{}}),
    );
    rig.initialize().await;
    let session = rig.open_session().await;
    let path = session_file(rig.cwd().parent().expect("home"), &session);
    let written = written_routes(&path);
    assert_eq!(
        written,
        vec![("provider/a".to_string(), "same/model".to_string())]
    );
    let rejected = rig
        .call(
            "session/set_model",
            json!({"sessionId": session, "modelId": "not-a-legacy-id"}),
        )
        .await;
    assert_eq!(rejected["error"]["code"], -32602, "{rejected}");
    assert!(rejected.get("result").is_none(), "{rejected}");
    assert_eq!(written_routes(&path), written);
    let handle = factory.handles.lock().expect("handles")[0].clone();
    handle
        .set_route("provider/b".into(), "other/model".into())
        .await
        .expect("provider/b is selectable before it is disabled");
    assert_eq!(
        written_routes(&path).last().cloned(),
        Some(("provider/b".to_string(), "other/model".to_string())),
        "provider/b must be the route that was selected"
    );
    let selected_prompt = rig
        .begin_call(
            "session/prompt",
            json!({"sessionId": &session, "prompt": [{"type":"text","text":"use-b"}]}),
        )
        .await;
    started.notified().await;
    let selected_requests = probes.lock().expect("probes")[0].captured_requests();
    assert!(
        selected_requests.iter().any(|request| {
            request.items.iter().any(|item| {
                matches!(
                    item,
                    protocol::ConversationItem::Route(route)
                        if route.provider == "provider/b" && route.model == "other/model"
                )
            })
        }),
        "the selected route was not submitted: {selected_requests:?}"
    );
    factory.catalogs.lock().expect("catalogs")[0].set_provider_disabled("provider/b", true);
    let rechecked = handle
        .set_route("provider/b".into(), "other/model".into())
        .await
        .expect_err("a submit after disable must recheck provider/b");
    assert!(
        rechecked.contains("disabled"),
        "disabled route was accepted again: {rechecked}"
    );
    let control = handle.subagent_control().expect("subagents");
    let child = control
        .spawn_agent(
            "worker",
            "child task".into(),
            None,
            Some(tools::ForkTurns::None),
            None,
            None,
            None,
            "call-disabled-route",
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect_err("a child must not start on the disabled route");
    let tools::SubagentError::Runtime(message) = child else {
        panic!("child submit did not recheck provider/b: {child:?}");
    };
    assert!(
        message.contains("disabled"),
        "child submit did not recheck provider/b: {message}"
    );
    assert!(
        child_routes.lock().expect("child routes").is_empty(),
        "child sampler ran on the disabled route"
    );
    release.notify_one();
    let selected_done = rig.wait_id(&selected_prompt).await;
    assert_eq!(
        selected_done["result"]["stopReason"], "end_turn",
        "the turn that started before disable keeps its snapshot: {selected_done}"
    );
    let submits_after_selected: u32 = probes
        .lock()
        .expect("probes")
        .iter()
        .map(|probe| probe.submits.load(std::sync::atomic::Ordering::SeqCst))
        .sum();
    assert_eq!(submits_after_selected, 1);
    let prompted = rig
        .call(
            "session/prompt",
            json!({"sessionId": &session, "prompt": [{"type":"text","text":"after-disable"}]}),
        )
        .await;
    assert_eq!(prompted["error"]["code"], -32603, "{prompted}");
    assert_eq!(
        prompted["error"]["message"], "provider is disabled",
        "{prompted}"
    );
    assert!(prompted.get("result").is_none(), "{prompted}");
    let submits_after_recheck: u32 = probes
        .lock()
        .expect("probes")
        .iter()
        .map(|probe| probe.submits.load(std::sync::atomic::Ordering::SeqCst))
        .sum();
    assert_eq!(
        submits_after_recheck, 1,
        "the later submit sampled the disabled route"
    );
    assert!(
        !prompted.to_string().contains("must-not-sample-b"),
        "{prompted}"
    );
    assert_eq!(
        written_routes(&path).last().map(|route| route.0.as_str()),
        Some("provider/b"),
        "recheck must not forward the session onto another provider"
    );
    handle.shutdown_subagents().await.expect("shutdown child");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_duplicate_chunk_and_late_event_stay_on_one_turn() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let scheduler = FaultScheduler::new();
    let home = tempfile::tempdir().unwrap();
    let started_gate = Arc::clone(&started);
    let release_gate = Arc::clone(&release);
    let factory = Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().to_path_buf(),
        })
        .with_sampler_factory(move || {
            sampler::scripted_handle(vec![
                sampler::ScriptedResponse::PreludeGate(sampler::PreludeGate {
                    started: Arc::clone(&started_gate),
                    release: Arc::clone(&release_gate),
                    prelude: vec![
                        sampler::SamplingEvent::TextDelta {
                            request_id: String::new(),
                            text: "owned-body".into(),
                        },
                        sampler::SamplingEvent::TextDelta {
                            request_id: "dup-call".into(),
                            text: "owned-body".into(),
                        },
                        sampler::SamplingEvent::TextDelta {
                            request_id: String::new(),
                            text: "你".into(),
                        },
                        sampler::SamplingEvent::TextDelta {
                            request_id: String::new(),
                            text: "好".into(),
                        },
                        sampler::SamplingEvent::StreamStarted {
                            request_id: String::new(),
                        },
                    ],
                    events: vec![
                        sampler::SamplingEvent::TextDelta {
                            request_id: String::new(),
                            text: "LATE-EVENT".into(),
                        },
                        sampler::SamplingEvent::StreamStarted {
                            request_id: String::new(),
                        },
                    ],
                }),
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant(
                        "",
                        vec![
                            protocol::ToolCall {
                                id: "dup-call".into(),
                                name: "bash".into(),
                                arguments: serde_json::json!({"command": "touch dup-a.ran"})
                                    .to_string(),
                            },
                            protocol::ToolCall {
                                id: "dup-call".into(),
                                name: "bash".into(),
                                arguments: serde_json::json!({"command": "touch dup-b.ran"})
                                    .to_string(),
                            },
                        ],
                    ),
                }]),
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("next-turn", vec![]),
                }]),
            ])
            .0
        }),
    );
    let mut rig =
        AcpTestRig::start_with_factory(ProtocolFlavor::V1, ServerLimits::default(), factory, home)
            .await;
    rig.initialize().await;
    let session = rig.open_session().await;
    let prompt = rig
        .begin_call(
            "session/prompt",
            json!({"sessionId": &session, "prompt": [{"type":"text","text":"hi"}]}),
        )
        .await;
    let barrier = FaultScheduler::barrier(2);
    let waiter = {
        let scheduler = Arc::clone(&scheduler);
        let barrier = Arc::clone(&barrier);
        tokio::spawn(async move {
            scheduler.wait("body").await;
            barrier.wait().await;
        })
    };
    tokio::time::timeout(std::time::Duration::from_secs(8), started.notified())
        .await
        .expect("sampler gate did not open");
    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        loop {
            let wire = serde_json::to_string(&rig.trace().frames).unwrap_or_default();
            if wire.contains("owned-body") && wire.contains(&session) {
                return;
            }
            rig.collect().await;
        }
    })
    .await
    .expect("owning turn did not publish its body");
    scheduler.release("body");
    barrier.wait().await;
    waiter.await.unwrap();
    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        loop {
            let wire = serde_json::to_string(&rig.trace().frames).unwrap_or_default();
            if wire.contains("LATE-EVENT") && wire.contains(&session) {
                return;
            }
            rig.collect().await;
        }
    })
    .await
    .expect("late event was not delivered on the owning turn");
    rig.notify("session/cancel", json!({"sessionId": &session}))
        .await;
    let done = rig.wait_id(&prompt).await;
    assert_eq!(done["result"]["stopReason"], "cancelled", "{done}");
    let owned = frames_for_session(&rig.trace().frames, &session);
    assert_eq!(
        owned.matches("owned-body").count(),
        1,
        "duplicate chunk must be one body: {owned}"
    );
    assert!(
        owned.contains("你好"),
        "utf-8 chunks were corrupted: {owned}"
    );
    assert!(!owned.contains('\u{FFFD}'), "{owned}");
    assert_eq!(
        owned.matches("LATE-EVENT").count(),
        1,
        "the late event must stay on the turn that owns the body: {owned}"
    );
    let before_next = rig.trace().frames.len();
    let next = rig
        .begin_call(
            "session/prompt",
            json!({"sessionId": &session, "prompt": [{"type":"text","text":"again"}]}),
        )
        .await;
    let permission = tokio::time::timeout(std::time::Duration::from_secs(8), async {
        loop {
            if let Some(frame) = rig
                .trace()
                .frames
                .iter()
                .find(|frame| frame["method"] == "session/request_permission")
            {
                return frame["id"].as_str().unwrap().to_string();
            }
            rig.collect().await;
        }
    })
    .await
    .expect("duplicate call id still asked once");
    rig.reply(
        &permission,
        json!({"outcome":{"outcome":"selected","optionId":"allow-once"}}),
    )
    .await;
    let second = rig.wait_id(&next).await;
    assert_eq!(second["result"]["stopReason"], "end_turn", "{second}");
    let next_turn = frames_for_session(&rig.trace().frames[before_next..], &session);
    assert!(
        !next_turn.contains("LATE-EVENT"),
        "a late event from the first turn polluted the next body: {next_turn}"
    );
    assert!(
        next_turn.contains("dup-a.ran"),
        "the next turn did not run its own call: {next_turn}"
    );
    assert!(
        rig.cwd().join("dup-a.ran").exists(),
        "first duplicate call did not run"
    );
    assert!(
        !rig.cwd().join("dup-b.ran").exists(),
        "duplicate provider call id ran twice"
    );
    assert_eq!(
        rig.trace()
            .frames
            .iter()
            .filter(|frame| frame["method"] == "session/request_permission")
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_cursor_from_another_connection_is_rejected() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("workspace");
    std::fs::create_dir_all(&cwd).unwrap();
    let workspace = WorkspaceIdentity::new("native".into(), cwd.clone(), Vec::new()).unwrap();
    let layout = acp::SessionStorageLayout {
        root: home.path().to_path_buf(),
    };
    for _ in 0..101 {
        chat::create_session(&layout, &workspace).unwrap();
    }
    let catalog = acp::SessionCatalogService::new(layout.clone());
    let owner = acp::ConnectionId::fresh();
    let other = acp::ConnectionId::fresh();
    let first = catalog.list(Some(&cwd), None, owner).unwrap();
    let cursor = first.next_cursor.expect("page must continue");
    let foreign = catalog.list(Some(&cwd), Some(&cursor), other);
    assert!(foreign.is_err(), "cursor is connection-owned");
    let continued = catalog.list(Some(&cwd), Some(&cursor), owner).unwrap();
    assert!(!continued.items.is_empty());
    assert!(first.items.iter().all(|item| {
        continued
            .items
            .iter()
            .all(|next| next.session_id != item.session_id)
    }));
    let removed = first.items[0].session_id.clone();
    let removed_path = layout
        .session_dir(&first.items[0].workspace)
        .unwrap()
        .join(format!("{removed}.jsonl"));
    let barrier = FaultScheduler::barrier(2);
    let rename_barrier = Arc::clone(&barrier);
    let rename_path = removed_path.clone();
    let renamer = tokio::spawn(async move {
        rename_barrier.wait().await;
        std::fs::rename(&rename_path, rename_path.with_extension("jsonl.renamed")).unwrap();
    });
    barrier.wait().await;
    renamer.await.unwrap();
    let fresh = catalog.list(Some(&cwd), None, owner).unwrap();
    assert!(
        fresh.items.iter().all(|item| item.session_id != removed),
        "a renamed session must leave the new index"
    );
    assert!(
        first.items.iter().any(|item| item.session_id == removed),
        "the cursor snapshot keeps the id from before the rename"
    );
    assert_eq!(
        fresh.items.len() + 1,
        first.items.len() + continued.items.len()
    );
    assert!(continued
        .items
        .iter()
        .all(|item| item.session_id != removed));

    let url_home = tempfile::tempdir().unwrap();
    let url_factory = Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: url_home.path().to_path_buf(),
        })
        .with_sampler_factory(move || {
            sampler::scripted_handle(vec![
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant(
                        "",
                        vec![protocol::ToolCall {
                            id: "ask-url".into(),
                            name: "ask_user".into(),
                            arguments: serde_json::json!({
                                "questions": [{
                                    "header": "API key",
                                    "question": "Please enter your API key to sign in.",
                                    "options": [
                                        {"label": "Enter", "description": "Provide credential"},
                                        {"label": "Skip", "description": "Cancel sign-in"}
                                    ]
                                }]
                            })
                            .to_string(),
                        }],
                    ),
                }]),
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("url-consent", vec![]),
                }]),
            ])
            .0
        }),
    );
    let mut url_rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        ServerLimits::default(),
        url_factory,
        url_home,
    )
    .await;
    url_rig.gateway().set_secure_entry_url(Some(
        acp::SecureEntryUrl::parse("https://auth.example.test/sign-in").unwrap(),
    ));
    url_rig.set_client_capabilities(json!({"elicitation": {"url": {}}}));
    url_rig.initialize().await;
    let url_session = url_rig.open_session().await;
    url_rig
        .begin_call_id(
            "url",
            "session/prompt",
            json!({"sessionId": url_session, "prompt": [{"type":"text","text":"url"}]}),
        )
        .await;
    let asked = tokio::time::timeout(std::time::Duration::from_secs(8), async {
        loop {
            if let Some(frame) = url_rig
                .trace()
                .frames
                .iter()
                .find(|frame| frame["method"] == "elicitation/create")
            {
                return frame.clone();
            }
            url_rig.collect().await;
        }
    })
    .await
    .expect("url elicitation was not created");
    let elicitation_id = asked["params"]["elicitationId"]
        .as_str()
        .unwrap_or("")
        .to_string();
    assert!(!elicitation_id.is_empty(), "{asked}");
    url_rig
        .reply(
            asked["id"].as_str().unwrap(),
            json!({"action": "accept", "content": {"apiKey": "not-a-wire-secret"}}),
        )
        .await;
    let url_done = url_rig.wait_id("url").await;
    assert_eq!(url_done["result"]["stopReason"], "end_turn", "{url_done}");
    let gateway = url_rig.gateway();
    let owner = gateway.connection_id();
    let other = gateway.host_connection();
    assert_ne!(other, owner);
    assert!(
        !gateway.complete_elicitation_as(other, &elicitation_id),
        "after consent, the other connection on this gateway must not complete the elicitation"
    );
    assert!(
        !url_rig
            .trace()
            .frames
            .iter()
            .any(|frame| frame["method"] == "elicitation/complete"),
        "the foreign connection wrote elicitation/complete"
    );
    assert!(
        gateway.complete_elicitation_as(owner, &elicitation_id),
        "after consent, this connection must complete its own URL elicitation"
    );
    url_rig.collect().await;
    assert!(
        url_rig.trace().frames.iter().any(|frame| {
            frame["method"] == "elicitation/complete"
                && frame["params"]["elicitationId"] == elicitation_id
        }),
        "this connection did not write elicitation/complete"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn actor_panic_yields_one_error_outcome() {
    if crate::run_isolated_child_if_parent(
        "TANDRIO_ISOLATED_ACP_TURN_PANIC",
        "faults::actor_panic_yields_one_error_outcome",
    )
    .await
    {
        return;
    }
    shell::session::turn::arm_next_turn_panic();
    let home = tempfile::tempdir().unwrap();
    let factory = Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().to_path_buf(),
        })
        .with_sampler_factory(|| sampler::scripted_handle(Vec::new()).0),
    );
    let mut rig =
        AcpTestRig::start_with_factory(ProtocolFlavor::V2, ServerLimits::default(), factory, home)
            .await;
    rig.initialize().await;
    let session = rig.open_session().await;
    let prompted = rig
        .call(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type":"text","text":"__task27_panic__"}]}),
        )
        .await;
    assert!(
        prompted.get("result").is_some() || prompted.get("error").is_some(),
        "{prompted}"
    );
    let idles = tokio::time::timeout(std::time::Duration::from_secs(8), async {
        loop {
            let idles = rig
                .trace()
                .frames
                .iter()
                .filter(|frame| frame["params"]["update"]["state"] == "idle")
                .count();
            if idles > 0 {
                return idles;
            }
            rig.collect().await;
        }
    })
    .await
    .expect("panic turn did not publish an idle outcome");
    assert_eq!(idles, 1, "{:?}", rig.trace().frames);
}

struct RecordingFactory {
    inner: acp::ShellSessionFactory,
    handles: Arc<std::sync::Mutex<Vec<Arc<shell::SessionHandle>>>>,
    catalogs: Arc<std::sync::Mutex<Vec<Arc<acp::CatalogAccess>>>>,
}

#[async_trait::async_trait]
impl acp::SessionFactory for RecordingFactory {
    fn storage(&self) -> Option<acp::SessionStorageLayout> {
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
        let catalog = Arc::clone(&bindings.catalog);
        let created = self.inner.create(start, bindings).await?;
        self.handles
            .lock()
            .expect("handles")
            .push(created.handle.clone());
        self.catalogs.lock().expect("catalogs").push(catalog);
        Ok(created)
    }

    async fn catalog(
        &self,
        context: &acp::FactoryContext,
    ) -> acp::AcpResult<Vec<shell::RouteSnapshot>> {
        self.inner.catalog(context).await
    }
}

fn session_file(root: &std::path::Path, id: &str) -> std::path::PathBuf {
    let mut pending = vec![root.to_path_buf()];
    let name = format!("{id}.jsonl");
    while let Some(dir) = pending.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.file_name().and_then(|name| name.to_str()) == Some(name.as_str()) {
                return path;
            }
        }
    }
    panic!("session {id} was not stored under {}", root.display());
}

fn written_routes(path: &std::path::Path) -> Vec<(String, String)> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut routes = Vec::new();
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if value["type"] == "route" {
            routes.push((
                value["provider"].as_str().unwrap_or("").to_string(),
                value["model"].as_str().unwrap_or("").to_string(),
            ));
        }
    }
    if routes.is_empty() {
        panic!("route was not written to {}: {text}", path.display());
    }
    routes
}

fn frames_for_session(frames: &[serde_json::Value], session: &str) -> String {
    frames
        .iter()
        .filter(|frame| frame.to_string().contains(session))
        .map(|frame| frame.to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn decode_cancel_late_rpc_and_terminal_lifecycle() {
    let home = tempfile::tempdir().unwrap();
    let session = home.path().join("s.jsonl");
    let store = chat::ClientContentStore::open(&session).unwrap();
    let budget = acp::ContentBudget::new(8, 1024 * 1024);
    let normalizer = acp::ContentNormalizer::new(
        ServerLimits::default(),
        budget.clone(),
        Some(Arc::new(chat::SessionImageStore::open(&session).unwrap())),
        "decode".into(),
    );
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    let decoded = normalizer
        .prepare(
            vec![acp::WireContent::Unknown(
                json!({"type":"text","text":"decode-body"}),
            )],
            &acp::InputCapabilities {
                images: false,
                embedded_text: true,
                embedded_images: false,
                audio: false,
            },
            &store,
            cancel,
        )
        .await;
    let Err(decoded) = decoded else {
        panic!("cancelled preparation must not succeed");
    };
    assert_eq!(decoded.code, acp::ProtocolError::REQUEST_CANCELLED);
    assert_eq!(budget.snapshot().bytes, 0);

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let started_gate = Arc::clone(&started);
    let release_gate = Arc::clone(&release);
    let turn_home = tempfile::tempdir().unwrap();
    let factory = Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: turn_home.path().to_path_buf(),
        })
        .with_sampler_factory(move || {
            sampler::scripted_handle(vec![sampler::ScriptedResponse::Gated {
                started: Arc::clone(&started_gate),
                release: Arc::clone(&release_gate),
                events: vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("once", vec![]),
                }],
            }])
            .0
        }),
    );
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V2,
        ServerLimits::default(),
        factory,
        turn_home,
    )
    .await;
    rig.initialize().await;
    let session_id = rig.open_session().await;
    let prompt = rig
        .begin_call(
            "session/prompt",
            json!({"sessionId": &session_id, "prompt": [{"type":"text","text":"late"}]}),
        )
        .await;
    started.notified().await;
    release.notify_one();
    let first = rig.wait_id(&prompt).await;
    assert!(first["result"]["messageId"].as_str().is_some(), "{first}");
    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        loop {
            let idles = rig
                .trace()
                .frames
                .iter()
                .filter(|frame| frame["params"]["update"]["state"] == "idle")
                .count();
            if idles == 1 {
                return;
            }
            rig.collect().await;
        }
    })
    .await
    .expect("the finished turn did not publish one idle");
    rig.notify("$/cancel_request", json!({"requestId": &prompt}))
        .await;
    rig.collect().await;
    let still = rig
        .trace()
        .frames
        .iter()
        .filter(|frame| frame.get("id").and_then(|id| id.as_str()) == Some(prompt.as_str()))
        .filter(|frame| frame.get("error").is_some())
        .count();
    assert_eq!(
        still, 0,
        "a late cancel must not replace the finished result"
    );
    assert_eq!(
        rig.trace()
            .frames
            .iter()
            .filter(|frame| frame["params"]["update"]["state"] == "idle")
            .count(),
        1,
        "{:?}",
        rig.trace().frames
    );
    let before_mcp = rig.trace().frames.len();
    rig.notify(
        "mcp/message",
        json!({"serverId": "srv", "requestId": "req", "method": "tools/list"}),
    )
    .await;
    rig.notify(
        "mcp/message",
        json!({"serverId": "srv", "requestId": "req", "method": "tools/list"}),
    )
    .await;
    let listed = rig.call("session/list", json!({})).await;
    assert!(listed.get("result").is_some(), "{listed}");
    assert!(
        rig.trace().frames[before_mcp..]
            .iter()
            .all(|frame| frame["method"] != "mcp/message" || frame.get("result").is_none()),
        "mcp notifications have no RPC result"
    );

    let registry = rig.gateway().lifecycle().registry();
    let backend = acp::select_command_backend(acp::TerminalCaps::new(false), registry)
        .expect("native terminal");
    let owner = ExecutionOwner {
        session_id: session_id.clone(),
        executor_id: None,
        turn_id: None,
    };
    let scheduler = FaultScheduler::new();
    let barrier = FaultScheduler::barrier(2);
    let failed = backend
        .spawn(
            CommandSpec::new(
                "false".into(),
                rig.cwd().to_path_buf(),
                std::collections::BTreeMap::new(),
                std::time::Duration::from_secs(5),
                owner.clone(),
                SandboxRequirement::NotRequired,
            ),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("failed command still creates a terminal");
    let fail_barrier = Arc::clone(&barrier);
    let waiter = tokio::spawn(async move {
        fail_barrier.wait().await;
    });
    let exit = failed.wait().await.expect("wait");
    assert_ne!(exit.code, Some(0), "the first terminal command must fail");
    scheduler.release("failed");
    barrier.wait().await;
    waiter.await.unwrap();
    failed.release().await.expect("release after failure");
    let retried = backend
        .spawn(
            CommandSpec::new(
                "printf hi".into(),
                rig.cwd().to_path_buf(),
                std::collections::BTreeMap::new(),
                std::time::Duration::from_secs(5),
                owner,
                SandboxRequirement::NotRequired,
            ),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("retry creates a new terminal");
    let retry_exit = retried.wait().await.expect("retry wait");
    assert_eq!(retry_exit.code, Some(0), "{retry_exit:?}");
    let output = retried.output(None).await.expect("output");
    assert_eq!(output.stdout, b"hi");
    retried.release().await.expect("release");
    retried.release().await.expect("second release");
}

fn committed() -> shell::CommittedConfig {
    use protocol::{ApiBackend, AuthScheme, ThinkingLevel};
    use sampler::EndpointUpdate;
    use shell::{PermissionMode, RouteSnapshot};
    use std::collections::BTreeMap;
    let endpoint = EndpointUpdate {
        base_url: "https://example.test/v1".into(),
        api_key: None,
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::None,
        headers: vec![],
        header_values: Default::default(),
        command_cwd: None,
        query_params: vec![],
        model: "same/model".into(),
        context_window: 32000,
        max_completion_tokens: 4000,
        context_window_overridden: true,
        max_completion_tokens_overridden: true,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: true,
        accepts_images: false,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: false,
    };
    let route = RouteSnapshot {
        route_name: "provider/a".into(),
        model_id: "same/model".into(),
        endpoint,
        reasoning: true,
        parallel_tool_calls: None,
        startup_thinking: Some(ThinkingLevel::High),
        thinking_map: BTreeMap::new(),
    };
    shell::CommittedConfig {
        revision: 0,
        active_turn: None,
        route: route.clone(),
        routes: vec![route],
        effort: Some(ThinkingLevel::High),
        effort_auto: false,
        mode: PermissionMode::Default,
        context_window: 32000,
        context_window_known: true,
        max_output: 4000,
        compact_threshold: 85,
        unavailable_providers: std::collections::BTreeSet::new(),
    }
}
