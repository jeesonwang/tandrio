use crate::common;
use acp::ProtocolFlavor;
use common::runtime::AcpTestRig;
use serde_json::json;
#[tokio::test]
async fn stable_delete_and_experimental_fork_use_real_sdk_routes() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let mut rig = AcpTestRig::start(flavor).await;
        rig.initialize().await;
        let cwd = rig.cwd().to_path_buf();
        let extra = cwd.parent().unwrap().join("fork-extra");
        std::fs::create_dir_all(&extra).unwrap();
        let created = rig
            .call(
                "session/new",
                json!({"cwd":cwd,"additionalDirectories":[extra],"mcpServers":[]}),
            )
            .await;
        let id = created["result"]["sessionId"].as_str().unwrap();
        let forked = rig
            .call(
                "session/fork",
                json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
            )
            .await;
        assert!(forked["result"]["sessionId"].is_string(), "{forked}");
        let forkid = forked["result"]["sessionId"].as_str().unwrap();
        assert_ne!(forkid, id);
        let listed = rig.call("session/list", json!({"cwd":cwd})).await;
        let branch = listed["result"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["sessionId"] == forkid)
            .unwrap();
        assert!(
            branch["additionalDirectories"]
                .as_array()
                .is_none_or(|r| r.is_empty()),
            "{branch}"
        );
        let deleted = rig.call("session/delete", json!({"sessionId":id})).await;
        assert!(deleted.get("result").is_some(), "{deleted}");
        let listed = rig.call("session/list", json!({"cwd":cwd})).await;
        assert_eq!(listed["result"]["sessions"].as_array().unwrap().len(), 1);
        let unknown = rig.call("session/delete", json!({"sessionId":id})).await;
        assert!(unknown.get("error").is_some(), "{unknown}");
        let invalid = rig
            .call(
                "session/fork",
                json!({"sessionId":"../bad","cwd":cwd,"mcpServers":[]}),
            )
            .await;
        assert!(invalid.get("error").is_some());
    }
}

use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex,
};
struct TransactionFactory {
    shell: acp::ShellSessionFactory,
    storage: chat::SessionStorageLayout,
    handles: Mutex<Vec<Arc<shell::SessionHandle>>>,
    mcp: Mutex<Vec<Vec<String>>>,
    gate_fork: AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    samples: Arc<AtomicUsize>,
    probes: Arc<Mutex<Vec<sampler::ScriptedProbe>>>,
    fork_cancel: Mutex<Option<tokio_util::sync::CancellationToken>>,
    turn_started: Arc<tokio::sync::Notify>,
    turn_release: Arc<tokio::sync::Notify>,
}
#[async_trait::async_trait]
impl acp::SessionFactory for TransactionFactory {
    fn storage(&self) -> Option<chat::SessionStorageLayout> {
        Some(self.storage.clone())
    }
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
        let fork = start.resume_path.is_some();
        if fork {
            *self.fork_cancel.lock().unwrap() = Some(bindings.cancel.clone());
        }
        self.mcp
            .lock()
            .unwrap()
            .push(start.mcp_servers.keys().cloned().collect());
        let runtime = self.shell.create(start, bindings).await?;
        self.handles.lock().unwrap().push(runtime.handle.clone());
        if fork && self.gate_fork.load(Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(runtime)
    }
    async fn catalog(
        &self,
        context: &acp::FactoryContext,
    ) -> acp::AcpResult<Vec<shell::RouteSnapshot>> {
        self.shell.catalog(context).await
    }
}
async fn transaction_rig(
    flavor: ProtocolFlavor,
    children: bool,
) -> (AcpTestRig, Arc<TransactionFactory>) {
    transaction_rig_with_gate(flavor, children, None).await
}

async fn transaction_rig_with_gate(
    flavor: ProtocolFlavor,
    children: bool,
    gate: Option<Arc<common::write_gate::FinalGate>>,
) -> (AcpTestRig, Arc<TransactionFactory>) {
    let home = tempfile::tempdir().unwrap();
    let storage = chat::SessionStorageLayout {
        root: home.path().into(),
    };
    let samples = Arc::new(AtomicUsize::new(0));
    let calls = samples.clone();
    let probes = Arc::new(Mutex::new(Vec::new()));
    let observed = probes.clone();
    let turn_started = Arc::new(tokio::sync::Notify::new());
    let turn_release = Arc::new(tokio::sync::Notify::new());
    let started = turn_started.clone();
    let release = turn_release.clone();
    let mut shell =
        acp::ShellSessionFactory::new(storage.clone()).with_sampler_factory(move || {
            let first = calls.fetch_add(1, Ordering::SeqCst) == 0;
            let events = vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("historical answer", vec![]),
            }];
            let response = if children && first {
                sampler::ScriptedResponse::Gated {
                    started: started.clone(),
                    release: release.clone(),
                    events,
                }
            } else {
                sampler::ScriptedResponse::Events(events)
            };
            let (handle, probe) = sampler::scripted_handle(vec![response]);
            observed.lock().unwrap().push(probe);
            handle
        });
    if children {
        shell = shell.with_subagents();
    }
    let factory = Arc::new(TransactionFactory {
        shell,
        storage,
        handles: Mutex::new(vec![]),
        mcp: Mutex::new(vec![]),
        gate_fork: AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        samples,
        probes,
        fork_cancel: Mutex::new(None),
        turn_started,
        turn_release,
    });
    let mut rig = AcpTestRig::start_with_write_gate(
        flavor,
        acp::ServerLimits::default(),
        factory.clone(),
        home,
        "local",
        gate,
    )
    .await;
    let init = rig.initialize().await;
    let caps = if flavor == ProtocolFlavor::V1 {
        &init["result"]["agentCapabilities"]["sessionCapabilities"]
    } else {
        &init["result"]["capabilities"]["session"]
    };
    assert!(
        caps["delete"].is_object() && caps["fork"].is_object(),
        "{init}"
    );
    (rig, factory)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_fork_uses_connection_namespace_target_cwd_and_fresh_configuration() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let (mut rig, factory) = transaction_rig(flavor, false).await;
        let cwd = rig.cwd().to_path_buf();
        let target_cwd = cwd.parent().unwrap().join("other-workspace");
        std::fs::create_dir(&target_cwd).unwrap();
        let created=rig.call("session/new",json!({"cwd":cwd,"additionalDirectories":[target_cwd],"mcpServers":[{"type":"stdio","name":"source-only","command":"/usr/bin/false","args":[],"env":[]}]})).await;
        let id = created["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("{created}"))
            .to_string();
        let mode = rig
            .call(
                "session/set_config_option",
                json!({"sessionId":id,"configId":"mode","type":"id","value":"accept-edits"}),
            )
            .await;
        assert!(mode["result"].is_object(), "{mode}");
        let source = factory.handles.lock().unwrap()[0].clone();
        let grant = tools::PermissionGrant::Command {
            command: "source-only-command".into(),
        };
        source.permission().grant(grant.clone());
        assert!(source.permission().is_granted(&grant));
        let fork=rig.call("session/fork",json!({"sessionId":id,"cwd":target_cwd,"mcpServers":[{"type":"stdio","name":"target-only","command":"/usr/bin/false","args":[],"env":[]}]})).await;
        let branch_id = fork["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("{fork}"))
            .to_string();
        let branch = factory.handles.lock().unwrap()[1].clone();
        let canonical_target_cwd = std::fs::canonicalize(&target_cwd).unwrap();
        assert_eq!(branch.cwd(), canonical_target_cwd);
        assert_eq!(
            branch.inheritance().unwrap().workspace.roots(),
            &[canonical_target_cwd]
        );
        let actual_mcp = branch.mcp_snapshot().unwrap();
        assert!(actual_mcp.statuses.contains_key("target-only"));
        assert!(!actual_mcp.statuses.contains_key("source-only"));
        assert!(!branch.permission().is_granted(&grant));
        assert!(!branch.permission().accept_edits());
        assert_eq!(
            *factory.mcp.lock().unwrap(),
            vec![
                vec!["source-only".to_string()],
                vec!["target-only".to_string()]
            ]
        );
        let options = fork["result"]["configOptions"].as_array().unwrap();
        let key = if flavor == ProtocolFlavor::V1 {
            "id"
        } else {
            "configId"
        };
        assert_eq!(
            options.iter().find(|o| o[key] == "mode").unwrap()["currentValue"],
            "default"
        );
        let listed = rig.call("session/list", json!({"cwd":target_cwd})).await;
        let listed = listed["result"]["sessions"].as_array().unwrap();
        let row = listed.iter().find(|s| s["sessionId"] == branch_id).unwrap();
        assert!(row["additionalDirectories"]
            .as_array()
            .is_none_or(|a| a.is_empty()));
        let foreign_workspace =
            protocol::WorkspaceIdentity::new("foreign".into(), cwd.clone(), vec![]).unwrap();
        let (foreign_id, foreign_path) =
            chat::create_session(&factory.storage, &foreign_workspace).unwrap();
        let writer = chat::ChatStateHandle::spawn(foreign_path.clone(), "sys".into())
            .await
            .unwrap();
        writer.shutdown_history().await.unwrap();
        for operation in ["session/delete", "session/fork"] {
            let response = rig
                .call(
                    operation,
                    json!({"sessionId":foreign_id,"cwd":target_cwd,"mcpServers":[]}),
                )
                .await;
            assert_eq!(response["error"]["code"], -32002, "{response}");
        }
        assert!(foreign_path.exists());
        for operation in ["session/delete", "session/fork"] {
            let response = rig
                .call(
                    operation,
                    json!({"sessionId":"../bad","cwd":target_cwd,"mcpServers":[]}),
                )
                .await;
            assert_eq!(response["error"]["code"], -32602, "{response}");
        }
        assert!(rig.call("session/delete", json!({"sessionId":id})).await["result"].is_object());
        assert!(!source.session_path().exists());
        assert!(branch.session_path().exists());
        let unknown = rig.call("session/delete", json!({"sessionId":id})).await;
        assert_eq!(unknown["error"]["code"], -32002);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_fork_preserves_resident_and_offline_child_history_without_reexecution() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let (mut rig, factory) = transaction_rig(flavor, true).await;
        let id = rig.open_session().await;
        let cwd = rig.cwd().to_path_buf();
        let source = factory.handles.lock().unwrap()[0].clone();
        rig.begin_call_id(
            "parent-checkpoint",
            "session/prompt",
            json!({"sessionId":id,"prompt":[{"type":"text","text":"hold parent checkpoint"}]}),
        )
        .await;
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            factory.turn_started.notified(),
        )
        .await
        .unwrap();
        let control = source.subagent_control().unwrap();
        let child = control
            .spawn_agent(
                "worker",
                "child source input".into(),
                None,
                Some(tools::ForkTurns::None),
                None,
                None,
                None,
                "call-tx-1",
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
        let child_id = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if let Some(found) = control.snapshots().await.unwrap().into_iter().find(|a| {
                    a.canonical_path == child.task_name && a.status == tools::AgentStatus::Completed
                }) {
                    break found.session_id;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(control.read_transcript(&child.task_name).unwrap().iter().any(|i|matches!(i,protocol::ConversationItem::Assistant(a) if a.content=="historical answer")));
        factory.turn_release.notify_one();
        let parent = rig.wait_id("parent-checkpoint").await;
        assert!(parent["result"].is_object(), "{parent}");
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while rig.gateway().lifecycle().session(&id).unwrap().is_busy() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let samples = factory.samples.load(Ordering::SeqCst);
        let mut copied_ids = vec![];
        for offline in [false, true] {
            if offline {
                let close = rig.call("session/close", json!({"sessionId":id})).await;
                assert!(close["result"].is_object(), "{close}");
            }
            let fork = rig
                .call(
                    "session/fork",
                    json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
                )
                .await;
            assert!(
                fork["result"]["sessionId"].is_string(),
                "offline={offline}, {fork}"
            );
            let branch = factory.handles.lock().unwrap().last().unwrap().clone();
            let copied = branch.subagent_control().unwrap();
            let rows: Vec<_> = copied
                .snapshots()
                .await
                .unwrap()
                .into_iter()
                .filter(|row| row.session_id != row.root_session_id)
                .collect();
            assert_eq!(rows.len(), 1);
            let row = &rows[0];
            assert!(!row.resident && !row.resumable);
            assert_ne!(row.session_id, child_id);
            assert!(!copied_ids.contains(&row.session_id));
            copied_ids.push(row.session_id.clone());
            assert!(copied.read_transcript(&row.canonical_path).unwrap().iter().any(|i|matches!(i,protocol::ConversationItem::Assistant(a) if a.content=="historical answer")));
            assert!(copied
                .send_agent_message(
                    &row.canonical_path,
                    "forbidden resume".into(),
                    tools::AgentMessageMode::Queue,
                    None,
                    "call-tx-msg",
                    &tokio_util::sync::CancellationToken::new()
                )
                .await
                .is_err());
        }
        assert_eq!(
            factory.samples.load(Ordering::SeqCst),
            samples + 2,
            "only two new root samplers; historical children never execute"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_cancel_after_publication_confirms_new_writer_shutdown_before_compensation() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let (mut rig, factory) = transaction_rig(flavor, false).await;
        let id = rig.open_session().await;
        let cwd = rig.cwd().to_path_buf();
        factory.gate_fork.store(true, Ordering::SeqCst);
        rig.begin_call_id(
            "fork-cancel",
            "session/fork",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            factory.entered.notified(),
        )
        .await
        .unwrap();
        let branch = factory.handles.lock().unwrap()[1].clone();
        assert!(branch.session_path().exists());
        assert!(matches!(
            chat::SessionWriteLease::acquire(&branch.session_path()),
            Err(chat::ChatError::WriterActive)
        ));
        // Long target setup must not retain the source operation gate.
        let configured = rig
            .call(
                "session/set_config_option",
                json!({"sessionId":id,"configId":"mode","type":"id","value":"accept-edits"}),
            )
            .await;
        assert!(configured["result"].is_object(), "{configured}");
        rig.notify("$/cancel_request", json!({"requestId":"fork-cancel"}))
            .await;
        let cancel = factory.fork_cancel.lock().unwrap().clone().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), cancel.cancelled())
            .await
            .unwrap();
        factory.release.notify_one();
        let response = rig.wait_id("fork-cancel").await;
        assert_eq!(response["error"]["code"], -32800, "{response}");
        assert!(!branch.session_path().exists());
        assert!(chat::SessionWriteLease::acquire(&branch.session_path()).is_ok());
        assert_eq!(rig.session_count(), 1);
        assert!(rig.gateway().lifecycle().contains(&id));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_fork_response_must_be_written_before_target_mutation_admission() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let gate = Arc::new(common::write_gate::FinalGate {
            text: None,
            update: None,
            idle: false,
            blocked: AtomicBool::new(true),
            failed: AtomicBool::new(false),
            entered: tokio::sync::Notify::new(),
            waker: futures::task::AtomicWaker::new(),
        });
        let (mut rig, factory) = transaction_rig_with_gate(flavor, false, Some(gate.clone())).await;
        let id = rig.open_session().await;
        let cwd = rig.cwd().to_path_buf();
        rig.begin_call_id(
            "held-final",
            "session/fork",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(3), gate.entered.notified())
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if factory.handles.lock().unwrap().len() == 2 && rig.session_count() == 2 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let target = factory.handles.lock().unwrap()[1].session_id();
        rig.begin_call_id("early-prompt","session/prompt",json!({"sessionId":target,"prompt":[{"type":"text","text":"must not run before response"}]})).await;
        let fork_ticket = rig.response_ticket("held-final").await;
        assert!(rig.gateway_ticket_flush(fork_ticket).is_none());
        let _queued = rig.response_ticket("early-prompt").await;
        let target_handle = factory.handles.lock().unwrap()[1].clone();
        assert!(target_handle.running_turn().is_none());
        assert!(target_handle.queued_previews().is_empty());
        assert_eq!(
            factory.probes.lock().unwrap()[1]
                .submits
                .load(Ordering::SeqCst),
            0
        );
        assert!(!std::fs::read_to_string(target_handle.session_path())
            .unwrap()
            .contains("must not run before response"));
        gate.blocked.store(false, Ordering::SeqCst);
        gate.waker.wake();
        let fork = rig.wait_id("held-final").await;
        assert_eq!(fork["result"]["sessionId"], target);
        let early = rig.wait_id("early-prompt").await;
        assert!(early["error"].is_object(), "{early}");
        let later = rig
            .call(
                "session/prompt",
                json!({"sessionId":target,"prompt":[{"type":"text","text":"after response"}]}),
            )
            .await;
        assert!(later["result"].is_object(), "{later}");
        let frames = &rig.trace().frames;
        let response = frames.iter().position(|f| f["id"] == "held-final").unwrap();
        for frame in frames
            .iter()
            .take(response)
            .filter(|f| f["method"] == "session/update" && f["params"]["sessionId"] == target)
        {
            assert!(
                matches!(
                    frame["params"]["update"]["sessionUpdate"].as_str(),
                    Some("available_commands_update" | "usage_update")
                ),
                "only non-executing startup updates may precede the fork response: {frame}"
            );
        }
        rig.close_session(&target).await;
        rig.close_session(&id).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_fork_partial_native_projection_replays_twice_with_stable_order_and_ids() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let home = tempfile::tempdir().unwrap();
        let storage = chat::SessionStorageLayout {
            root: home.path().into(),
        };
        let shell=acp::ShellSessionFactory::new(storage.clone()).with_sampler_factory(|| {
            let mut scripts=vec![];
            for ordinal in 0..2 {
                let calls=if ordinal==0 {vec![protocol::ToolCall{id:"same-provider-call".into(),name:"todo_write".into(),arguments:r#"{"todos":[{"id":"1","content":"fork ordered plan","status":"pending"}]}"#.into()}]}else{vec![]};
                let mut response=protocol::ConversationResponse::assistant("same native body",calls);
                if ordinal==1 {response.stop_reason=Some(protocol::StopReason::Stop);}
                scripts.push(sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::ReasoningDelta{request_id:String::new(),text:format!("fork-thought-{ordinal}")},sampler::SamplingEvent::TextDelta{request_id:String::new(),text:"same native body".into()},sampler::SamplingEvent::Completed{request_id:String::new(),response}]));
            }
            sampler::scripted_handle(scripts).0
        });
        let factory = Arc::new(TransactionFactory {
            shell,
            storage,
            handles: Mutex::new(vec![]),
            mcp: Mutex::new(vec![]),
            gate_fork: AtomicBool::new(false),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            samples: Arc::new(AtomicUsize::new(0)),
            probes: Arc::new(Mutex::new(Vec::new())),
            fork_cancel: Mutex::new(None),
            turn_started: Arc::new(tokio::sync::Notify::new()),
            turn_release: Arc::new(tokio::sync::Notify::new()),
        });
        let mut rig = AcpTestRig::start_with_factory(
            flavor,
            acp::ServerLimits::default(),
            factory.clone(),
            home,
        )
        .await;
        rig.initialize().await;
        let source_id = rig.open_session().await;
        let cwd = rig.cwd().to_path_buf();
        let result=rig.call("session/prompt",json!({"sessionId":source_id,"prompt":[{"type":"text","text":"produce native and public ordered history"}]})).await;
        assert!(result["result"].is_object(), "{result}");
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while rig
                .gateway()
                .lifecycle()
                .session(&source_id)
                .unwrap()
                .is_busy()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let closed = rig
            .call("session/close", json!({"sessionId":source_id}))
            .await;
        assert!(closed["result"].is_object(), "{closed}");
        let source_path = factory.handles.lock().unwrap()[0].session_path();
        let projection = chat::projection_path(&source_path);
        let original = std::fs::read_to_string(&projection).unwrap();
        let mut removed = 0;
        let native = std::fs::read_to_string(&source_path)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|row| row["type"] == "assistant" && row["display"]["id"].is_string())
            .count();
        let rows = original
            .lines()
            .filter_map(|line| {
                let row: serde_json::Value = serde_json::from_str(line).unwrap();
                if matches!(
                    row["payload"]["update"]["sessionUpdate"].as_str(),
                    Some("agent_message_chunk" | "agent_message")
                ) {
                    removed += 1;
                    None
                } else if row["payload"]["acpTurnComplete"] == 1 {
                    None
                } else {
                    Some(line.to_owned())
                }
            })
            .collect::<Vec<_>>();
        assert!(
            removed >= 2 && native == 2,
            "actual producer bindings required: removed={removed} native={native}"
        );
        std::fs::write(&projection, rows.join("\n") + "\n").unwrap();
        let before = std::fs::read(&projection).unwrap();
        let fork = rig
            .call(
                "session/fork",
                json!({"sessionId":source_id,"cwd":cwd,"mcpServers":[]}),
            )
            .await;
        let target_id = fork["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("{fork}"))
            .to_owned();
        assert_eq!(std::fs::read(&projection).unwrap(), before);
        let target_path = factory.handles.lock().unwrap()[1].session_path();
        let target_native = std::fs::read_to_string(&target_path)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|row| row["type"] == "assistant")
            .collect::<Vec<_>>();
        assert_eq!(target_native.len(), 2);
        assert!(target_native
            .iter()
            .all(|row| row["display"]["id"].is_string()
                && row["display"]["source"]["owner"]["session_id"] == target_id));
        let mut previous = None;
        for _ in 0..2 {
            let close = rig
                .call("session/close", json!({"sessionId":target_id}))
                .await;
            assert!(close["result"].is_object(), "{close}");
            let start = rig.trace().frames.len();
            let replay=rig.call(if flavor==ProtocolFlavor::V1 {"session/load"}else{"session/resume"},json!({"sessionId":target_id,"cwd":cwd,"mcpServers":[],"replayFrom":{"type":"start"}})).await;
            assert!(replay["result"].is_object(), "{replay}");
            let updates = rig.trace().frames[start..]
                .iter()
                .filter(|frame| frame["method"] == "session/update")
                .map(|frame| frame["params"]["update"].clone())
                .collect::<Vec<_>>();
            let positions = |text: &str| {
                updates
                    .iter()
                    .enumerate()
                    .filter(|(_, u)| u.to_string().contains(text))
                    .map(|(i, _)| i)
                    .collect::<Vec<_>>()
            };
            let bodies = positions("same native body");
            assert_eq!(bodies.len(), 2, "{updates:?}");
            let thought0 = positions("fork-thought-0");
            let thought1 = positions("fork-thought-1");
            let plan = positions("fork ordered plan");
            assert_eq!(thought0.len(), 1);
            assert_eq!(thought1.len(), 1);
            assert!(!plan.is_empty());
            assert!(
                thought0[0] < bodies[0] && bodies[0] < thought1[0] && thought1[0] < bodies[1],
                "{updates:?}"
            );
            assert!(
                plan.iter().any(|p| bodies[0] < *p && *p < bodies[1]),
                "{updates:?}"
            );
            if let Some(previous) = previous {
                assert_eq!(
                    updates, previous,
                    "fork replay must retain remapped identity and source position"
                );
            }
            previous = Some(updates);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_delete_confirms_running_root_and_resident_child_writers() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let (mut rig, factory) = transaction_rig(flavor, true).await;
        let id = rig.open_session().await;
        let source = factory.handles.lock().unwrap()[0].clone();
        rig.begin_call_id(
            "running-delete",
            "session/prompt",
            json!({"sessionId":id,"prompt":[{"type":"text","text":"hold a real running parent"}]}),
        )
        .await;
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            factory.turn_started.notified(),
        )
        .await
        .unwrap();
        let control = source.subagent_control().unwrap();
        let child = control
            .spawn_agent(
                "worker",
                "resident child before delete".into(),
                None,
                Some(tools::ForkTurns::None),
                None,
                None,
                None,
                "call-tx-del",
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !control.snapshots().await.unwrap().iter().any(|row| {
                row.canonical_path == child.task_name && row.status == tools::AgentStatus::Completed
            }) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let child_path = std::path::PathBuf::from(
            control
                .snapshots()
                .await
                .unwrap()
                .into_iter()
                .find(|row| row.canonical_path == child.task_name)
                .unwrap()
                .session_path
                .clone()
                .unwrap(),
        );
        assert!(rig.gateway().lifecycle().session(&id).unwrap().is_busy());
        let deleted = rig.call("session/delete", json!({"sessionId":id})).await;
        assert!(deleted["result"].is_object(), "{deleted}");
        assert!(!source.session_path().exists());
        assert!(!child_path.exists());
        assert!(chat::SessionWriteLease::acquire(&source.session_path()).is_ok());
        assert!(chat::SessionWriteLease::acquire(&child_path).is_ok());
        assert_eq!(rig.session_count(), 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_fork_history_only_child_stays_non_resumable_even_when_route_available() {
    let home = tempfile::tempdir().unwrap();
    let storage = chat::SessionStorageLayout {
        root: home.path().into(),
    };
    let route = shell::RouteSnapshot {
        route_name: "fixture".into(),
        model_id: "model-a".into(),
        endpoint: sampler::EndpointUpdate {
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: "model-a".into(),
            context_window: 32_000,
            max_completion_tokens: 4_000,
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
    };
    let handles = Arc::new(Mutex::new(Vec::<Arc<shell::SessionHandle>>::new()));
    let turn_started = Arc::new(tokio::sync::Notify::new());
    let turn_release = Arc::new(tokio::sync::Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));

    struct RoutedFactory {
        shell: acp::ShellSessionFactory,
        storage: chat::SessionStorageLayout,
        handles: Arc<Mutex<Vec<Arc<shell::SessionHandle>>>>,
    }
    #[async_trait::async_trait]
    impl acp::SessionFactory for RoutedFactory {
        fn storage(&self) -> Option<chat::SessionStorageLayout> {
            Some(self.storage.clone())
        }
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
            let runtime = self.shell.create(start, bindings).await?;
            self.handles.lock().unwrap().push(runtime.handle.clone());
            Ok(runtime)
        }
        async fn catalog(
            &self,
            context: &acp::FactoryContext,
        ) -> acp::AcpResult<Vec<shell::RouteSnapshot>> {
            self.shell.catalog(context).await
        }
    }

    let calls_ref = Arc::clone(&calls);
    let started_ref = Arc::clone(&turn_started);
    let release_ref = Arc::clone(&turn_release);
    let shell = acp::ShellSessionFactory::new(storage.clone())
        .with_route(route)
        .with_subagents()
        .with_sampler_factory(move || {
            let first = calls_ref.fetch_add(1, Ordering::SeqCst) == 0;
            let events = vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("historical answer", vec![]),
            }];
            let response = if first {
                sampler::ScriptedResponse::Gated {
                    started: started_ref.clone(),
                    release: release_ref.clone(),
                    events,
                }
            } else {
                sampler::ScriptedResponse::Events(events)
            };
            sampler::scripted_handle(vec![response]).0
        });
    let factory = Arc::new(RoutedFactory {
        shell,
        storage,
        handles: Arc::clone(&handles),
    });
    let mut rig = AcpTestRig::start_with_write_gate(
        ProtocolFlavor::V2,
        acp::ServerLimits::default(),
        factory,
        home,
        "test",
        None,
    )
    .await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let cwd = rig.cwd().to_path_buf();
    let source = handles.lock().unwrap()[0].clone();
    rig.begin_call_id(
        "parent-checkpoint",
        "session/prompt",
        json!({"sessionId":id,"prompt":[{"type":"text","text":"hold"}]}),
    )
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(3), turn_started.notified())
        .await
        .unwrap();
    let control = source.subagent_control().unwrap();
    let child = control
        .spawn_agent(
            "worker",
            "child source".into(),
            None,
            Some(tools::ForkTurns::None),
            None,
            None,
            None,
            "call-tx-hist",
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !control.snapshots().await.unwrap().iter().any(|a| {
            a.canonical_path == child.task_name && a.status == tools::AgentStatus::Completed
        }) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    turn_release.notify_one();
    assert!(rig.wait_id("parent-checkpoint").await["result"].is_object());
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while rig.gateway().lifecycle().session(&id).unwrap().is_busy() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let fork = rig
        .call(
            "session/fork",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    let fork_id = fork["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("{fork}"))
        .to_string();
    let close = rig
        .call("session/close", json!({"sessionId":fork_id}))
        .await;
    assert!(close.get("result").is_some(), "{close}");

    let resumed = rig
        .call(
            "session/resume",
            json!({"sessionId":fork_id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    assert!(resumed.get("result").is_some(), "{resumed}");
    let resumed_handle = handles.lock().unwrap().last().unwrap().clone();
    let resumed_ctrl = resumed_handle.subagent_control().unwrap();
    let rows: Vec<_> = resumed_ctrl
        .snapshots()
        .await
        .unwrap()
        .into_iter()
        .filter(|row| row.session_id != row.root_session_id)
        .collect();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert!(!row.resident && !row.resumable && row.reload_failure.is_none());
    let send_err = resumed_ctrl
        .send_agent_message(
            &row.canonical_path,
            "must stay read-only".into(),
            tools::AgentMessageMode::Queue,
            None,
            "call-tx-hist-send",
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect_err("history_only fork child must not become resumable even with available route");
    assert!(matches!(send_err, tools::SubagentError::NotResumable(_)));
}
