use crate::common;
use acp::{ProtocolFlavor, SessionFactory};
use common::runtime::AcpTestRig;
use serde_json::json;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};

#[derive(Debug)]
struct SpawnedRef {
    agent_id: String,
    canonical_path: String,
    resident: bool,
    submission_id: String,
}

fn next_worker_name() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    format!("worker_{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

fn next_call_id() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    format!("call-acp-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

async fn spawn_v2(
    control: &Arc<dyn tools::AgentControl>,
    prompt: String,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<SpawnedRef, tools::SubagentError> {
    let spawned = control
        .spawn_agent(
            &next_worker_name(),
            prompt,
            None,
            Some(tools::ForkTurns::None),
            None,
            None,
            None,
            &next_call_id(),
            cancel,
        )
        .await?;
    let snaps = control.snapshots().await?;
    let snap = snaps
        .into_iter()
        .find(|s| s.canonical_path == spawned.task_name)
        .ok_or_else(|| {
            tools::SubagentError::Runtime(format!("missing snapshot for {}", spawned.task_name))
        })?;
    Ok(SpawnedRef {
        agent_id: snap.session_id,
        canonical_path: spawned.task_name,
        resident: snap.resident,
        submission_id: snap.last_turn_id.unwrap_or_default(),
    })
}

async fn send_v2(
    control: &Arc<dyn tools::AgentControl>,
    target_path: &str,
    text: String,
    mode: tools::AgentMessageMode,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<tools::AgentSendResult, tools::SubagentError> {
    control
        .send_agent_message(target_path, text, mode, None, &next_call_id(), cancel)
        .await
}

fn test_correlation(agent_id: &str) -> shell::AgentEventCorrelation {
    shell::AgentEventCorrelation {
        root_session_id: String::new(),
        parent_session_id: None,
        session_id: agent_id.to_string(),
        agent_path: format!("/root/{agent_id}"),
        turn_id: None,
        tool_call_id: None,
    }
}

struct Factory {
    catalogs: Mutex<Vec<Arc<acp::CatalogAccess>>>,
    inner: acp::ShellSessionFactory,
    handles: Mutex<Vec<Arc<shell::SessionHandle>>>,
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}
#[async_trait::async_trait]
impl SessionFactory for Factory {
    fn storage(&self) -> Option<chat::SessionStorageLayout> {
        self.inner.storage()
    }
    async fn prepare(&self, s: &acp::SessionStart, b: &acp::SessionBindings) -> acp::AcpResult<()> {
        self.inner.prepare(s, b).await
    }
    async fn create(
        &self,
        s: acp::SessionStart,
        b: acp::SessionBindings,
    ) -> acp::AcpResult<acp::RuntimeSession> {
        self.catalogs.lock().unwrap().push(b.catalog.clone());
        let r = self.inner.create(s, b).await?;
        self.handles.lock().unwrap().push(r.handle.clone());
        Ok(r)
    }
    async fn catalog(&self, c: &acp::FactoryContext) -> acp::AcpResult<Vec<shell::RouteSnapshot>> {
        self.inner.catalog(c).await
    }
}
async fn rig(flavor: ProtocolFlavor, native: bool) -> (AcpTestRig, Arc<Factory>) {
    rig_limited(flavor, native, acp::ServerLimits::default()).await
}
async fn rig_limited(
    flavor: ProtocolFlavor,
    native: bool,
    limits: acp::ServerLimits,
) -> (AcpTestRig, Arc<Factory>) {
    let home = tempfile::tempdir().unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let st = started.clone();
    let rel = release.clone();
    let count = std::sync::atomic::AtomicUsize::new(0);
    let f = Arc::new(Factory {
        catalogs: Mutex::new(vec![]),
        inner: acp::ShellSessionFactory::new(chat::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_subagents()
        .with_route(test_route())
        .with_sampler_factory(move || {
            if count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                return sampler::scripted_handle(vec![sampler::ScriptedResponse::Gated {
                    started: st.clone(),
                    release: rel.clone(),
                    events: vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("ROOT ONLY", vec![]),
                    }],
                }])
                .0;
            }
            sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
                sampler::SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: "CHILD ONLY".into(),
                },
                sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("CHILD ONLY", vec![]),
                },
            ])])
            .0
        }),
        handles: Mutex::new(vec![]),
        started,
        release,
    });
    let mut r = AcpTestRig::start_with_factory(flavor, limits, f.clone(), home).await;
    if native {
        r.set_client_capabilities(json!({"subagents":{}}));
    } else {
        r.set_client_capabilities(json!({"session":{"subagents":{}}}));
    }
    r.initialize().await;
    (r, f)
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_announcement_and_idle_transcript_routing() {
    for (flavor, native) in [
        (ProtocolFlavor::V1, true),
        (ProtocolFlavor::V1, false),
        (ProtocolFlavor::V2, true),
        (ProtocolFlavor::V2, false),
    ] {
        let (mut r, f) = rig(flavor, native).await;
        let root = r.open_session().await;
        let prompt = r
            .begin_call(
                "session/prompt",
                json!({"sessionId":root,"prompt":[{"type":"text","text":"root task"}]}),
            )
            .await;
        f.started.notified().await;
        let h = f.handles.lock().unwrap()[0].clone();
        let control = h.subagent_control().unwrap();
        let spawned = spawn_v2(
            &control,
            "child task".into(),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let rows = control.snapshots().await.unwrap();
                if rows.iter().any(|s| {
                    s.session_id == spawned.agent_id && s.status == tools::AgentStatus::Completed
                }) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await
            }
        })
        .await
        .unwrap();
        f.release.notify_one();
        let resp = r.wait_id(&prompt).await;
        assert!(resp.get("result").is_some(), "prompt failed: {resp}");
        let expect_native_chunk = native || flavor == ProtocolFlavor::V2;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let found = r.trace().frames.iter().any(|v| {
                    v["method"] == "session/update"
                        && v.to_string().contains("CHILD ONLY")
                        && v["params"]["update"]["sessionUpdate"]
                            .as_str()
                            .is_some_and(|kind| {
                                if expect_native_chunk {
                                    kind == "session_message_chunk"
                                } else {
                                    kind.starts_with("tool_call")
                                }
                            })
                });
                if found {
                    break;
                }
                assert!(!r.trace().closed, "EOF before child transcript arrived");
                let _ = r.collect().await;
            }
        })
        .await;
        let rows = &r.trace().frames;
        let updates: Vec<_> = rows
            .iter()
            .filter(|v| v["method"] == "session/update")
            .collect();
        assert!(
            updates.iter().any(|v| v.to_string().contains("CHILD ONLY")),
            "child transcript missing: {updates:?}"
        );
        if native || flavor == ProtocolFlavor::V2 {
            let pos = updates
                .iter()
                .position(|v| v["params"]["update"]["sessionUpdate"] == "subagent_update")
                .expect("direct parent declaration");
            assert_eq!(updates[pos]["params"]["sessionId"], root);
            let child = updates[pos]["params"]["update"]["sessionId"]
                .as_str()
                .unwrap();
            let text = updates
                .iter()
                .position(|v| {
                    v["params"]["update"]["sessionUpdate"] == "session_message_chunk"
                        && v.to_string().contains("CHILD ONLY")
                })
                .unwrap();
            assert!(pos < text);
            assert_eq!(updates[text]["params"]["sessionId"], child);
            assert!(updates
                .iter()
                .filter(|v| {
                    v["params"]["update"]["sessionUpdate"] == "session_message_chunk"
                        && v.to_string().contains("CHILD ONLY")
                })
                .all(|v| v["params"]["sessionId"] == child));
        } else {
            assert!(updates
                .iter()
                .filter(|v| v.to_string().contains("CHILD ONLY"))
                .all(|v| v["params"]["update"]["sessionUpdate"]
                    .as_str()
                    .unwrap()
                    .starts_with("tool_call")));
        }
        h.shutdown_subagents().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resident_limit_includes_roots_and_child_actors() {
    let limits = acp::ServerLimits {
        resident_sessions: 2,
        ..Default::default()
    };
    let (mut r, f) = rig_limited(ProtocolFlavor::V1, true, limits).await;
    let root = r.open_session().await;
    let second = r.open_session().await;
    let prompt = r
        .begin_call(
            "session/prompt",
            json!({"sessionId":root,"prompt":[{"type":"text","text":"hold parent"}]}),
        )
        .await;
    f.started.notified().await;
    let h = f.handles.lock().unwrap()[0].clone();
    let c = h.subagent_control().unwrap();
    let result = spawn_v2(
        &c,
        "exceeds actual residency".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await;
    assert!(
        result.is_err(),
        "root plus root already exhaust resident budget; got {result:?}"
    );
    r.close_session(&second).await;
    let child = spawn_v2(
        &c,
        "released slot".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(child.resident);
    f.release.notify_one();
    r.wait_id(&prompt).await;
    r.close_session(&root).await;
    assert_eq!(r.session_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fork_load_preserves_child_identity_and_never_reexecutes() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let (mut r, f) = rig(flavor, true).await;
        let root = r.open_session().await;
        let prompt = r
            .begin_call(
                "session/prompt",
                json!({"sessionId":root,"prompt":[{"type":"text","text":"parent"}]}),
            )
            .await;
        f.started.notified().await;
        let h = f.handles.lock().unwrap()[0].clone();
        let c = h.subagent_control().unwrap();
        spawn_v2(
            &c,
            "historical child".into(),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if c.snapshots()
                    .await
                    .unwrap()
                    .iter()
                    .filter(|s| s.session_id != s.root_session_id)
                    .all(|s| s.status == tools::AgentStatus::Completed)
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await
            }
        })
        .await
        .unwrap();
        f.release.notify_one();
        r.wait_id(&prompt).await;
        let cell = r.gateway().lifecycle().session(&root).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let _ = r.collect().await;
                let idle_seen = flavor != ProtocolFlavor::V2
                    || r.trace().frames.iter().any(|frame| {
                        frame["method"] == "session/update"
                            && frame["params"]["sessionId"] == root
                            && frame["params"]["update"]["sessionUpdate"] == "state_update"
                            && frame["params"]["update"]["state"] == "idle"
                    });
                if idle_seen && !cell.is_busy() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("root turn must finish before session/fork");
        let source_child = r
            .trace()
            .frames
            .iter()
            .find(|v| v["params"]["update"]["sessionUpdate"] == "subagent_update")
            .unwrap()["params"]["update"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        let cwd = r.cwd().to_path_buf();
        let mut branch_children = std::collections::HashSet::new();
        for _branch in 0..2 {
            let branch = r
                .call(
                    "session/fork",
                    json!({"sessionId":root,"cwd":cwd,"mcpServers":[]}),
                )
                .await;
            assert!(
                branch["result"]["sessionId"].is_string(),
                "fork response: {branch}"
            );
            let branch = branch["result"]["sessionId"].as_str().unwrap().to_string();
            let mut previous = None;
            for replay in [true, false, true] {
                let method = if replay && flavor == ProtocolFlavor::V1 {
                    "session/load"
                } else {
                    "session/resume"
                };
                let mut params = json!({"sessionId":branch,"cwd":cwd,"mcpServers":[]});
                if replay && flavor == ProtocolFlavor::V2 {
                    params["replayFrom"] = json!({"type":"start"});
                }
                let begin = r.trace().frames.len();
                let loaded = r.call(method, params).await;
                assert!(loaded.get("result").is_some(), "{loaded}");
                if !replay {
                    let handle = f.handles.lock().unwrap().last().unwrap().clone();
                    assert!(handle
                        .agent_snapshots()
                        .await
                        .unwrap()
                        .iter()
                        .filter(|s| s.session_id != s.root_session_id)
                        .all(|s| !s.resident && !s.resumable));
                    continue;
                }
                let trace = &r.trace().frames[begin..];
                let declared = trace
                    .iter()
                    .find(|v| v["params"]["update"]["sessionUpdate"] == "subagent_update")
                    .expect("fork must replay child association");
                let id = declared["params"]["update"]["sessionId"]
                    .as_str()
                    .unwrap()
                    .to_string();
                assert_ne!(id, source_child);
                assert!(declared["params"]["update"]["capabilities"]["cancel"].is_null());
                if let Some(old) = previous {
                    assert_eq!(id, old)
                } else {
                    assert!(
                        branch_children.insert(id.clone()),
                        "fork branches must have distinct child identities"
                    );
                }
                previous = Some(id.clone());
                assert!(trace.iter().any(
                    |v| v["params"]["sessionId"] == id && v.to_string().contains("CHILD ONLY")
                ));
                let loaded_handle = f.handles.lock().unwrap().last().unwrap().clone();
                assert!(loaded_handle
                    .agent_snapshots()
                    .await
                    .unwrap()
                    .iter()
                    .filter(|s| s.session_id != s.root_session_id)
                    .all(|s| !s.resident && !s.resumable));
            }
        }
    }
}

async fn rig_scripts(
    flavor: ProtocolFlavor,
    native: bool,
    children: Vec<Vec<sampler::ScriptedResponse>>,
) -> (AcpTestRig, Arc<Factory>) {
    rig_scripts_with_gate(flavor, native, children, None).await
}

async fn rig_scripts_with_gate(
    flavor: ProtocolFlavor,
    native: bool,
    children: Vec<Vec<sampler::ScriptedResponse>>,
    gate: Option<Arc<common::write_gate::FinalGate>>,
) -> (AcpTestRig, Arc<Factory>) {
    let home = tempfile::tempdir().unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let st = started.clone();
    let rel = release.clone();
    let count = std::sync::atomic::AtomicUsize::new(0);
    let scripts = Mutex::new(std::collections::VecDeque::from(children));
    let f = Arc::new(Factory {
        catalogs: Mutex::new(vec![]),
        inner: acp::ShellSessionFactory::new(chat::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_subagents()
        .with_route(test_route())
        .with_sampler_factory(move || {
            let scripts = if count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                vec![
                    sampler::ScriptedResponse::Gated {
                        started: st.clone(),
                        release: rel.clone(),
                        events: vec![sampler::SamplingEvent::Completed {
                            request_id: String::new(),
                            response: protocol::ConversationResponse::assistant(
                                "ROOT ONLY",
                                vec![],
                            ),
                        }],
                    },
                    sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant(
                            "ROOT CONTINUES",
                            vec![],
                        ),
                    }]),
                ]
            } else {
                scripts.lock().unwrap().pop_front().unwrap_or_default()
            };
            sampler::scripted_handle(scripts).0
        }),
        handles: Mutex::new(vec![]),
        started,
        release,
    });
    let mut r = AcpTestRig::start_with_write_gate(
        flavor,
        acp::ServerLimits::default(),
        f.clone(),
        home,
        "native",
        gate,
    )
    .await;
    if native {
        r.set_client_capabilities(json!({"subagents":{}}));
    }
    r.initialize().await;
    (r, f)
}
fn tool_response() -> Vec<sampler::SamplingEvent> {
    vec![sampler::SamplingEvent::Completed {
        request_id: String::new(),
        response: protocol::ConversationResponse::assistant(
            "",
            vec![protocol::ToolCall {
                id: "same-provider-call".into(),
                name: "bash".into(),
                arguments: json!({"command":"touch child-permission-executed"}).to_string(),
            }],
        ),
    }]
}
async fn permission_frame(r: &mut AcpTestRig) -> serde_json::Value {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(v) = r
                .trace()
                .frames
                .iter()
                .find(|v| v["method"] == "session/request_permission")
            {
                return v.clone();
            }
            r.receive_frames().await;
        }
    })
    .await
    .unwrap()
}

async fn wait_for_file_tool_completed(rig: &mut AcpTestRig, call: &str) {
    loop {
        if rig.trace().frames.iter().any(|frame| {
            let update = &frame["params"]["update"];
            update["toolCallId"] == call
                && update["sessionUpdate"] == "tool_call_update"
                && update["status"] == "completed"
        }) {
            return;
        }
        rig.receive_frames().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn child_live_file_edits_preserve_paths_and_observed_hunks() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use tokio::time::timeout;
    use tokio_util::sync::CancellationToken;

    for (flavor, native) in [
        (ProtocolFlavor::V1, true),
        (ProtocolFlavor::V1, false),
        (ProtocolFlavor::V2, true),
        (ProtocolFlavor::V2, false),
    ] {
        for write in [false, true] {
            let relative = if write {
                "child-write.txt"
            } else {
                "child-edit.txt"
            };
            let original = (0..20).map(|i| format!("line-{i}\n")).collect::<String>();
            let (name, args) = if write {
                (
                    "write_file",
                    json!({"file_path":relative,"content":"child-write-content\n"}),
                )
            } else {
                (
                    "edit_file",
                    json!({"file_path":relative,"old_string":"line-10","new_string":"replaced-child"}),
                )
            };
            let started = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let tool = sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant(
                    "",
                    vec![protocol::ToolCall {
                        id: "child-file-operation".into(),
                        name: name.into(),
                        arguments: args.to_string(),
                    }],
                ),
            };
            let done = sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("child done", vec![]),
            };
            // Exercise the observer with an actual delayed completed frame in
            // one case; the remaining cases run without an artificial gate.
            let gate = (flavor == ProtocolFlavor::V1 && native && !write).then(|| {
                Arc::new(common::write_gate::FinalGate {
                    idle: false,
                    text: Some("\"status\":\"completed\""),
                    update: Some("tool_call_update"),
                    blocked: AtomicBool::new(false),
                    failed: AtomicBool::new(false),
                    entered: tokio::sync::Notify::new(),
                    waker: futures::task::AtomicWaker::new(),
                })
            });
            let read = sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant(
                    "",
                    vec![protocol::ToolCall {
                        id: "child-file-read".into(),
                        name: "read_file".into(),
                        arguments: json!({"file_path":relative}).to_string(),
                    }],
                ),
            };
            let first = if write { tool.clone() } else { read };
            let mut script = vec![sampler::ScriptedResponse::Gated {
                started: started.clone(),
                release: release.clone(),
                events: vec![first],
            }];
            if !write {
                script.push(sampler::ScriptedResponse::Events(vec![tool]));
            }
            script.push(sampler::ScriptedResponse::Events(vec![done]));
            let (mut rig, factory) =
                rig_scripts_with_gate(flavor, native, vec![script], gate.clone()).await;
            let path = std::fs::canonicalize(rig.cwd()).unwrap().join(relative);
            if !write {
                std::fs::write(&path, &original).unwrap();
            }
            let root = rig.open_session().await;
            let prompt = rig
                .begin_call(
                    "session/prompt",
                    json!({"sessionId":root,"prompt":[{"type":"text","text":"parent"}]}),
                )
                .await;
            timeout(Duration::from_secs(10), factory.started.notified())
                .await
                .expect("root start");
            let handle = factory.handles.lock().unwrap()[0].clone();
            let control = handle.subagent_control().unwrap();
            let child = spawn_v2(
                &control,
                "child file operation".into(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            timeout(Duration::from_secs(10), started.notified())
                .await
                .expect("child start");
            release.notify_one();
            let permission = permission_frame(&mut rig).await;
            // A pending permission must leave the file untouched.
            rig.collect().await;
            let subject = if flavor == ProtocolFlavor::V1 {
                &permission["params"]["toolCall"]
            } else {
                &permission["params"]["subject"]["toolCall"]
            };
            let permission_call = subject["toolCallId"]
                .as_str()
                .expect("permission has a tool call ID")
                .to_owned();
            if !write {
                assert_eq!(
                    subject["locations"][0]["path"],
                    path.to_str().unwrap(),
                    "permission path {flavor:?} native={native}"
                );
                let observed = subject["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|c| c.pointer("/content/text").and_then(|v| v.as_str()))
                    .find(|s| s.starts_with("@@"))
                    .expect("observed edit hunk");
                assert!(observed.contains("-line-10\n+replaced-child"));
                assert!(
                    !observed.contains("line-0\n"),
                    "partial hunk must remain partial"
                );
                assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
            } else {
                assert!(!path.exists());
            }
            if let Some(gate) = &gate {
                gate.blocked.store(true, Ordering::SeqCst);
            }
            rig.reply(
                permission["id"].as_str().unwrap(),
                json!({"outcome":{"outcome":"selected","optionId":"allow-once"}}),
            )
            .await;
            timeout(Duration::from_secs(20), async {
                if let Some(gate) = &gate {
                    gate.entered.notified().await;
                    assert!(
                        timeout(
                            Duration::from_millis(300),
                            wait_for_file_tool_completed(&mut rig, &permission_call)
                        )
                        .await
                        .is_err(),
                        "a held completed frame must not be observed"
                    );
                    gate.blocked.store(false, Ordering::SeqCst);
                    gate.waker.wake();
                }
                wait_for_file_tool_completed(&mut rig, &permission_call).await;
                loop {
                    if control.snapshots().await.unwrap().iter().any(|s| {
                        s.session_id == child.agent_id && s.status == tools::AgentStatus::Completed
                    }) {
                        break;
                    }
                    rig.collect().await;
                }
            })
            .await
            .expect("child completion and completed frame");
            if !write {
                // Include any late diff or full-file disclosure in the checks below.
                rig.collect().await;
            }
            let expected = if write {
                "child-write-content\n".to_string()
            } else {
                original.replace("line-10", "replaced-child")
            };
            assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
            let updates: Vec<_> = rig
                .trace()
                .frames
                .iter()
                .filter_map(|frame| {
                    let update = &frame["params"]["update"];
                    (update["name"] == name
                        && matches!(
                            update["sessionUpdate"].as_str(),
                            Some("tool_call" | "tool_call_update")
                        ))
                    .then_some(update)
                })
                .collect();
            let first = updates.first().expect("child file tool declaration");
            let call = first["toolCallId"].as_str().expect("child tool id");
            assert_eq!(call, permission_call);
            assert_eq!(
                first["sessionUpdate"],
                if flavor == ProtocolFlavor::V1 {
                    "tool_call"
                } else {
                    "tool_call_update"
                }
            );
            assert_eq!(first["locations"][0]["path"], path.to_str().unwrap());
            assert!(
                updates
                    .iter()
                    .any(|u| u["toolCallId"] == call && u["status"] == "completed"),
                "child file tool completed"
            );
            if !write {
                let content: Vec<_> = updates
                    .iter()
                    .filter(|u| u["toolCallId"] == call)
                    .filter_map(|u| u["content"].as_array())
                    .flatten()
                    .collect();
                assert!(
                    content.iter().any(|c| c
                        .pointer("/content/text")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| s.contains("-line-10\n+replaced-child"))),
                    "partial hunk observed"
                );
                if flavor == ProtocolFlavor::V2 {
                    let diff = content
                        .iter()
                        .find(|c| c["type"] == "diff")
                        .expect("v2 structured diff");
                    assert_eq!(diff["changes"][0]["path"], path.to_str().unwrap());
                    assert_eq!(diff["changes"][0]["operation"], "modify");
                    assert!(diff.get("gitPatch").is_none() && diff.get("git_patch").is_none());
                } else {
                    assert!(content.iter().all(|c| c["type"] != "diff"));
                    assert!(
                        content.iter().all(|c| {
                            c.pointer("/content/text")
                                .and_then(|v| v.as_str())
                                .is_none_or(|s| !s.contains(&original) && !s.contains(&expected))
                        }),
                        "v1 must not fabricate complete old/new file content"
                    );
                }
            }
            factory.release.notify_one();
            timeout(Duration::from_secs(20), rig.wait_id(&prompt))
                .await
                .expect("root completes");
            handle.shutdown_subagents().await.unwrap();
            rig.gateway().lifecycle().close(&root).await.unwrap();
        }
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parent_idle_child_permission_has_same_display_id_and_cancel_is_targeted() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let child_start = Arc::new(tokio::sync::Notify::new());
        let child_release = Arc::new(tokio::sync::Notify::new());
        let (mut r, f) = rig_scripts(
            flavor,
            true,
            vec![
                vec![sampler::ScriptedResponse::Gated {
                    started: child_start.clone(),
                    release: child_release.clone(),
                    events: tool_response(),
                }],
                vec![sampler::ScriptedResponse::HangUntilCancel],
            ],
        )
        .await;
        let root = r.open_session().await;
        let prompt = r
            .begin_call(
                "session/prompt",
                json!({"sessionId":root,"prompt":[{"type":"text","text":"parent"}]}),
            )
            .await;
        f.started.notified().await;
        let h = f.handles.lock().unwrap()[0].clone();
        let c = h.subagent_control().unwrap();
        let target = spawn_v2(
            &c,
            "target".into(),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        let sibling = spawn_v2(
            &c,
            "sibling".into(),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        child_start.notified().await;
        f.release.notify_one();
        r.wait_id(&prompt).await;
        child_release.notify_one();
        let permission = permission_frame(&mut r).await;
        let id = permission["params"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(id, root);
        let frames = &r.trace().frames;
        let announce = frames
            .iter()
            .position(|v| {
                v["params"]["update"]["sessionUpdate"] == "subagent_update"
                    && v["params"]["update"]["sessionId"] == id
            })
            .unwrap();
        let request = frames.iter().position(|v| v == &permission).unwrap();
        assert!(announce < request);
        let call = if flavor == ProtocolFlavor::V1 {
            &permission["params"]["toolCall"]["toolCallId"]
        } else {
            &permission["params"]["subject"]["toolCall"]["toolCallId"]
        };
        assert!(call.is_string(), "{permission}");
        assert_ne!(call, "same-provider-call");
        let call = call.clone();
        let matched = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if r.trace().frames.iter().any(|v| {
                    v["params"]["sessionId"] == id && v["params"]["update"]["toolCallId"] == call
                }) {
                    break;
                }
                r.receive_frames().await;
            }
        })
        .await;
        assert!(
            matched.is_ok(),
            "permission/tool display id mismatch {flavor:?} {permission} {:?}",
            r.trace().frames
        );
        for method in [
            "session/prompt",
            "session/set_config_option",
            "session/close",
        ] {
            let result=r.call(method,json!({"sessionId":id,"prompt":[{"type":"text","text":"forbidden"}],"configId":"mode","type":"id","value":"bypass"})).await;
            assert!(
                result.get("error").is_some(),
                "child operation unexpectedly permitted: {result}"
            );
        }
        r.notify("session/cancel", json!({"sessionId":id})).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let rows = c.snapshots().await.unwrap();
                if rows.iter().any(|s| {
                    s.session_id == target.agent_id && s.status == tools::AgentStatus::Interrupted
                }) {
                    assert!(rows.iter().any(|s| s.session_id == sibling.agent_id
                        && s.status == tools::AgentStatus::Running));
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await
            }
        })
        .await
        .unwrap();
        let late = json!({"outcome":{"outcome":"selected","optionId":"allow-once"}});
        r.reply(permission["id"].as_str().unwrap(), late).await;
        assert!(!r.cwd().join("child-permission-executed").exists());
        assert!(r
            .call(
                "session/prompt",
                json!({"sessionId":root,"prompt":[{"type":"text","text":"root continues"}]})
            )
            .await
            .get("result")
            .is_some());
        h.shutdown_subagents().await.unwrap();
        r.close_session(&root).await;
    }
}

fn test_route() -> shell::RouteSnapshot {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn catalog_disable_rechecks_reused_child_and_queued_turn_without_changing_running_snapshot() {
    let start = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let done = || {
        vec![
            sampler::SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "CHILD OWN SNAPSHOT".into(),
            },
            sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("CHILD OWN SNAPSHOT", vec![]),
            },
        ]
    };
    let (mut r, f) = rig_scripts(
        ProtocolFlavor::V1,
        true,
        vec![vec![
            sampler::ScriptedResponse::Gated {
                started: start.clone(),
                release: release.clone(),
                events: done(),
            },
            sampler::ScriptedResponse::Events(done()),
        ]],
    )
    .await;
    let root = r.open_session().await;
    let prompt = r
        .begin_call(
            "session/prompt",
            json!({"sessionId":root,"prompt":[{"type":"text","text":"parent"}]}),
        )
        .await;
    f.started.notified().await;
    let h = f.handles.lock().unwrap()[0].clone();
    let c = h.subagent_control().unwrap();
    let child = spawn_v2(
        &c,
        "first".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    start.notified().await;
    let catalog = f.catalogs.lock().unwrap()[0].clone();
    catalog.set_provider_disabled("local", true);
    send_v2(
        &c,
        &child.canonical_path,
        "queued after disable".into(),
        tools::AgentMessageMode::Queue,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let rows = c.snapshots().await.unwrap();
            r.collect().await;
            if rows
                .iter()
                .any(|s| s.session_id == child.agent_id && s.status == tools::AgentStatus::Errored)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await
        }
    })
    .await
    .unwrap_or_else(|error| {
        panic!(
            "disabled queued turn must fail without sampling: {error:?}; consumer={:?}",
            r.gateway()
                .lifecycle()
                .session(&root)
                .unwrap()
                .consumer_failure()
        )
    });
    let _ = r.collect().await;
    assert!(
        r.trace()
            .frames
            .iter()
            .any(|v| v.to_string().contains("CHILD OWN SNAPSHOT")),
        "running child retains its snapshot"
    );
    let declared = r
        .trace()
        .frames
        .iter()
        .find(|v| v["params"]["update"]["sessionUpdate"] == "subagent_update")
        .unwrap()["params"]["update"]["sessionId"]
        .clone();
    let mut enabled = catalog.snapshot();
    enabled.disabled.clear();
    catalog.replace(enabled);
    send_v2(
        &c,
        &child.canonical_path,
        "reuse same actor".into(),
        tools::AgentMessageMode::Queue,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if c.snapshots().await.unwrap().iter().any(|s| {
                s.session_id == child.agent_id && s.status == tools::AgentStatus::Completed
            }) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await
        }
    })
    .await
    .unwrap();
    let _ = r.collect().await;
    assert!(r
        .trace()
        .frames
        .iter()
        .filter(|v| v["params"]["update"]["sessionUpdate"] == "subagent_update")
        .all(|v| v["params"]["update"]["sessionId"] == declared));
    f.release.notify_one();
    r.wait_id(&prompt).await;
    h.shutdown_subagents().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn four_foreground_roots_reject_fifth_while_parent_waits_for_background_child() {
    use std::time::Duration;
    use tokio::time::timeout;

    let home = tempfile::tempdir().unwrap();
    // Keep the tool schemas and child result in context. A compaction request
    // would consume the scripted final response before the parent can use it.
    let mut route = test_route();
    route.endpoint.context_window = 64_000;
    let child_started = Arc::new(tokio::sync::Notify::new());
    let child_release = Arc::new(tokio::sync::Notify::new());
    let child_st = child_started.clone();
    let child_rel = child_release.clone();
    let count = std::sync::atomic::AtomicUsize::new(0);
    let tool = |name: &str, args: serde_json::Value| {
        sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant(
                "",
                vec![protocol::ToolCall {
                    id: format!("call-{name}"),
                    name: name.into(),
                    arguments: args.to_string(),
                }],
            ),
        }])
    };
    let root_script = Mutex::new(Some(vec![
        tool(
            "spawn_agent",
            json!({"task_name":"worker","message":"background"}),
        ),
        tool("wait_agent", json!({"timeout_ms":30000})),
        sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant("PARENT CHILD DONE", vec![]),
        }]),
    ]));
    let f = Arc::new(Factory {
        catalogs: Mutex::new(vec![]),
        handles: Mutex::new(vec![]),
        started: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
        inner: acp::ShellSessionFactory::new(chat::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_subagents()
        .with_route(route)
        .with_sampler_factory(move || {
            let scripts = if count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                root_script.lock().unwrap().take().unwrap()
            } else {
                vec![sampler::ScriptedResponse::HangUntilCancel]
            };
            sampler::scripted_handle(scripts).0
        })
        .with_child_sampler_factory(move |config| {
            assert_eq!(config.route.route_name, "local");
            sampler::scripted_handle(vec![sampler::ScriptedResponse::Gated {
                started: child_st.clone(),
                release: child_rel.clone(),
                events: vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("BACKGROUND DONE", vec![]),
                }],
            }])
            .0
        }),
    });
    let mut r = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        f.clone(),
        home,
    )
    .await;
    r.set_client_capabilities(json!({"subagents":{}}));
    r.initialize().await;
    let mut roots = Vec::new();
    for _ in 0..5 {
        roots.push(r.open_session().await);
    }
    let mut prompts = Vec::new();
    for root in roots.iter().take(4) {
        prompts.push(
            r.begin_call(
                "session/prompt",
                json!({"sessionId":root,"prompt":[{"type":"text","text":"hold foreground"}]}),
            )
            .await,
        );
    }
    // The parent is blocked on a gated child. Observe its tool call as soon as
    // it arrives, without waiting for all four sessions' traffic to go idle.
    timeout(Duration::from_secs(15), async {
        child_started.notified().await;
        while !r.trace().frames.iter().any(|frame| {
            frame["params"]["sessionId"] == roots[0]
                && frame["params"]["update"]["title"]
                    .as_str()
                    .is_some_and(|s| s.contains("wait_agent"))
        }) {
            assert!(r.peer_mut().receive_one().await, "EOF before wait_agent");
        }
        let sessions = r.gateway().lifecycle();
        for root in &roots[..4] {
            let cell = sessions.session(root).unwrap();
            while !cell.is_busy() {
                tokio::task::yield_now().await;
            }
        }
    })
    .await
    .expect("four active foreground roots including the parent waiting on its child");
    let fifth = r
        .call(
            "session/prompt",
            json!({"sessionId":roots[4],"prompt":[{"type":"text","text":"must reject"}]}),
        )
        .await;
    assert_eq!(
        fifth["error"]["message"], "foreground turn limit",
        "{fifth}"
    );
    child_release.notify_one();
    let finished = r.wait_id(&prompts[0]).await;
    assert!(finished.get("result").is_some(), "{finished}");
    for root in roots.iter().skip(1).take(3) {
        r.notify("session/cancel", json!({"sessionId":root})).await;
    }
    for prompt in prompts.iter().skip(1) {
        r.wait_id(prompt).await;
    }
    for root in roots {
        r.close_session(&root).await;
    }
    assert_eq!(r.session_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn completed_child_keeps_resident_slot_until_actor_and_writer_stop() {
    let (mut r, f) = rig_limited(
        ProtocolFlavor::V1,
        true,
        acp::ServerLimits {
            resident_sessions: 2,
            ..Default::default()
        },
    )
    .await;
    let root = r.open_session().await;
    let prompt = r
        .begin_call(
            "session/prompt",
            json!({"sessionId":root,"prompt":[{"type":"text","text":"parent"}]}),
        )
        .await;
    f.started.notified().await;
    let h = f.handles.lock().unwrap()[0].clone();
    let c = h.subagent_control().unwrap();
    spawn_v2(
        &c,
        "child".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if c.snapshots()
                .await
                .unwrap()
                .iter()
                .filter(|s| s.session_id != s.root_session_id)
                .all(|s| s.status == tools::AgentStatus::Completed)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await
        }
    })
    .await
    .unwrap();
    f.release.notify_one();
    r.wait_id(&prompt).await;
    let denied = r
        .call("session/new", json!({"cwd":r.cwd(),"mcpServers":[]}))
        .await;
    assert!(
        denied.get("error").is_some(),
        "completed actor still occupies residency {denied}"
    );
    h.shutdown_subagents().await.unwrap();
    let admitted = r.open_session().await;
    assert_ne!(admitted, root, "confirmed child stop frees its slot");
    r.close_session(&root).await;
    r.close_session(&admitted).await;
    assert_eq!(r.session_count(), 0);
}

#[test]
fn official_subagent_patches_preserve_absent_null_and_replacement() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        for patch in [
            json!({"sessionUpdate":"subagent_update","sessionId":"child"}),
            json!({"sessionUpdate":"subagent_update","sessionId":"child","capabilities":null,"state":null}),
            json!({"sessionUpdate":"subagent_update","sessionId":"child","capabilities":{"cancel":{}},"state":{"state":"running"}}),
        ] {
            let encoded = if flavor == ProtocolFlavor::V1 {
                serde_json::to_value(
                    serde_json::from_value::<agent_client_protocol::schema::v1::SessionUpdate>(
                        patch.clone(),
                    )
                    .unwrap(),
                )
                .unwrap()
            } else {
                serde_json::to_value(
                    serde_json::from_value::<agent_client_protocol::schema::v2::SessionUpdate>(
                        patch.clone(),
                    )
                    .unwrap(),
                )
                .unwrap()
            };
            assert_eq!(
                encoded, patch,
                "official optional fields must preserve three distinct patch states"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn load_large_legacy_tree_declares_direct_parents_without_resident_children() {
    let (mut r, f) = rig_limited(
        ProtocolFlavor::V1,
        true,
        acp::ServerLimits {
            resident_sessions: 2,
            ..Default::default()
        },
    )
    .await;
    let root = r.open_session().await;
    let prompt = r
        .begin_call(
            "session/prompt",
            json!({"sessionId":root,"prompt":[{"type":"text","text":"parent"}]}),
        )
        .await;
    f.started.notified().await;
    let h = f.handles.lock().unwrap()[0].clone();
    let c = h.subagent_control().unwrap();
    let child = spawn_v2(
        &c,
        "seed child".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if c.snapshots()
                .await
                .unwrap()
                .iter()
                .filter(|s| s.session_id != s.root_session_id)
                .all(|s| s.status == tools::AgentStatus::Completed)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await
        }
    })
    .await
    .unwrap();
    f.release.notify_one();
    r.wait_id(&prompt).await;
    let rootpath = h.session_path();
    let childpath = std::path::PathBuf::from(
        c.snapshots()
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.session_id == child.agent_id)
            .unwrap()
            .session_path
            .clone()
            .unwrap(),
    );
    let directory = childpath.parent().unwrap().to_path_buf();
    assert!(r
        .call("session/close", json!({"sessionId":root}))
        .await
        .get("result")
        .is_some());
    let mut template: serde_json::Value = serde_json::from_slice(
        &std::fs::read(directory.join(format!("{}.meta.json", child.agent_id))).unwrap(),
    )
    .unwrap();
    let bytes = std::fs::read(&childpath).unwrap();
    template["history_only"] = json!(true);
    template["resumable"] = json!(false);
    template["snapshot"]["resident"] = json!(false);
    template["snapshot"]["resumable"] = json!(false);
    for n in 0..70 {
        let (native, path) = chat::create_session_file(&directory).unwrap();
        let agent = format!("{n:032x}");
        let canonical = format!("/root/history_{n}");
        std::fs::write(&path, &bytes).unwrap();
        let mut record = template.clone();
        record["session_id"] = json!(agent);
        record["parent_session_id"] = json!(root);
        record["canonical_path"] = json!(canonical);
        record["task_name"] = json!(format!("history_{n}"));
        record["snapshot"]["session_id"] = json!(agent);
        record["snapshot"]["parent_session_id"] = json!(root);
        record["snapshot"]["canonical_path"] = json!(canonical);
        record["snapshot"]["task_name"] = json!(format!("history_{n}"));
        record["snapshot"]["session_path"] = json!(path);
        record["snapshot"]["task_line"] = json!(format!("history-{n}"));
        std::fs::write(
            directory.join(format!("{agent}.meta.json")),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        if n == 0 {
            let grand_dir = directory.join("subagents").join(&native);
            std::fs::create_dir_all(&grand_dir).unwrap();
            let grand_path = grand_dir.join(format!("{native}.jsonl"));
            let grand_canonical = format!("{canonical}/grandchild");
            std::fs::write(&grand_path, &bytes).unwrap();
            record["session_id"] = json!(agent);
            record["parent_session_id"] = json!(native);
            record["canonical_path"] = json!(grand_canonical);
            record["task_name"] = json!("grandchild");
            record["snapshot"]["session_id"] = json!(agent);
            record["snapshot"]["parent_session_id"] = json!(native);
            record["snapshot"]["canonical_path"] = json!(grand_canonical);
            record["snapshot"]["task_name"] = json!("grandchild");
            record["snapshot"]["session_path"] = json!(grand_path);
            record["snapshot"]["task_line"] = json!("grandchild duplicate native and manager ids");
            std::fs::write(
                grand_dir.join(format!("{agent}.meta.json")),
                serde_json::to_vec(&record).unwrap(),
            )
            .unwrap();
        }
    }
    let begin = r.trace().frames.len();
    let load_request = r
        .begin_call(
            "session/load",
            json!({"sessionId":root,"cwd":r.cwd(),"mcpServers":[]}),
        )
        .await;
    let loaded = r
        .try_wait_id(&load_request, std::time::Duration::from_secs(10))
        .await;
    let frames = &r.trace().frames[begin..];
    let declarations: Vec<_> = frames
        .iter()
        .filter(|v| v["params"]["update"]["sessionUpdate"] == "subagent_update")
        .collect();
    let loaded = loaded.unwrap_or_else(|| {
        panic!(
            "legacy tree load timed out after receiving {} declarations",
            declarations.len()
        )
    });
    assert!(
        loaded.get("result").is_some(),
        "legacy tree load did not return a result"
    );
    assert_eq!(
        declarations.len(),
        72,
        "must read beyond display snapshot's 64 limit"
    );
    let parent = declarations
        .iter()
        .find(|v| v["params"]["update"]["title"] == "history-0")
        .unwrap()["params"]["update"]["sessionId"]
        .clone();
    let grand = declarations
        .iter()
        .find(|v| v["params"]["update"]["title"] == "grandchild duplicate native and manager ids")
        .unwrap();
    assert!(
        grand["params"]["sessionId"] == parent,
        "grandchild declaration must be attached to its direct parent"
    );
    assert!(
        grand["params"]["update"]["sessionId"] != parent,
        "grandchild and parent must have distinct session IDs"
    );
    let grand_id = &grand["params"]["update"]["sessionId"];
    assert!(frames
        .iter()
        .any(|v| v["params"]["sessionId"] == *grand_id && v.to_string().contains("CHILD ONLY")));
    assert!(declarations
        .iter()
        .all(|v| v["params"]["update"]["capabilities"].is_null()));
    let restored = f.handles.lock().unwrap().last().unwrap().clone();
    assert!(restored
        .agent_snapshots()
        .await
        .unwrap()
        .iter()
        .filter(|s| s.session_id != s.root_session_id)
        .all(|s| !s.resident && !s.resumable));
    assert!(
        r.call("session/new", json!({"cwd":r.cwd(),"mcpServers":[]}))
            .await
            .get("result")
            .is_some(),
        "72 history children must consume no actor slots"
    );
    assert!(rootpath.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn child_reuse_waits_for_real_outer_writer_receipt() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let first = Arc::new(tokio::sync::Notify::new());
        let first_release = Arc::new(tokio::sync::Notify::new());
        let second = Arc::new(tokio::sync::Notify::new());
        let second_release = Arc::new(tokio::sync::Notify::new());
        let done = || {
            vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("child finished", vec![]),
            }]
        };
        let (mut r, f) = rig_scripts(
            flavor,
            true,
            vec![vec![
                sampler::ScriptedResponse::Gated {
                    started: first.clone(),
                    release: first_release.clone(),
                    events: done(),
                },
                sampler::ScriptedResponse::Gated {
                    started: second.clone(),
                    release: second_release.clone(),
                    events: done(),
                },
            ]],
        )
        .await;
        let root = r.open_session().await;
        let prompt = r
            .begin_call(
                "session/prompt",
                json!({"sessionId":root,"prompt":[{"type":"text","text":"parent"}]}),
            )
            .await;
        f.started.notified().await;
        let h = f.handles.lock().unwrap()[0].clone();
        let c = h.subagent_control().unwrap();
        let child = spawn_v2(
            &c,
            "first turn".into(),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        first.notified().await;
        let _ = r.collect().await;
        let gate = r.gate();
        gate.pause();
        send_v2(
            &c,
            &child.canonical_path,
            "second turn".into(),
            tools::AgentMessageMode::Queue,
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        first_release.notify_one();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), second.notified())
                .await
                .is_err(),
            "child must not reuse before outer bytes written"
        );
        assert!(
            r.content_bytes() > r.writer_idle_bytes(),
            "unwritten child content remains charged"
        );
        gate.resume();
        tokio::time::timeout(std::time::Duration::from_secs(5), second.notified())
            .await
            .expect("written terminal releases next child turn");
        second_release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if c.snapshots()
                    .await
                    .unwrap()
                    .iter()
                    .filter(|s| s.session_id != s.root_session_id)
                    .all(|s| s.status == tools::AgentStatus::Completed)
                {
                    break;
                }
                let _ = r.collect().await;
            }
        })
        .await
        .unwrap();
        f.release.notify_one();
        r.wait_id(&prompt).await;
        h.shutdown_subagents().await.unwrap();
        r.close_session(&root).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn generic_client_child_permission_uses_known_root_and_child_tool_display_id() {
    let start = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (mut r, f) = rig_scripts(
        ProtocolFlavor::V1,
        false,
        vec![vec![sampler::ScriptedResponse::Gated {
            started: start.clone(),
            release: release.clone(),
            events: tool_response(),
        }]],
    )
    .await;
    let root = r.open_session().await;
    let prompt = r
        .begin_call(
            "session/prompt",
            json!({"sessionId":root,"prompt":[{"type":"text","text":"parent"}]}),
        )
        .await;
    f.started.notified().await;
    let h = f.handles.lock().unwrap()[0].clone();
    let c = h.subagent_control().unwrap();
    let child = spawn_v2(
        &c,
        "generic child".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    start.notified().await;
    f.release.notify_one();
    r.wait_id(&prompt).await;
    release.notify_one();
    let permission = permission_frame(&mut r).await;
    assert_eq!(permission["params"]["sessionId"], root);
    let call = permission["params"]["toolCall"]["toolCallId"].clone();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let _ = r.collect().await;
            if r.trace().frames.iter().any(|v| {
                v["params"]["sessionId"] == root && v["params"]["update"]["toolCallId"] == call
            }) {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert!(r
        .trace()
        .frames
        .iter()
        .all(|v| v["params"]["update"]["sessionUpdate"] != "subagent_update"));
    assert_ne!(call, "same-provider-call");
    c.cancel_agent(&child.canonical_path).await.unwrap();
    h.shutdown_subagents().await.unwrap();
    assert!(r
        .call("session/close", json!({"sessionId":root}))
        .await
        .get("result")
        .is_some());
}

#[test]
fn provider_overlay_debug_redacts_endpoint_credentials() {
    let overlay = acp::ProviderEndpointOverride {
        api_type: "responses".into(),
        base_url: "https://user:URL_CANARY@host.invalid/?token=QUERY_CANARY".into(),
        headers: acp::SecretHeaders::from_pairs(vec![(
            "Authorization".into(),
            "HEADER_CANARY".into(),
        )]),
    };
    let text = format!("{overlay:?}");
    for secret in [
        "URL_CANARY",
        "QUERY_CANARY",
        "HEADER_CANARY",
        "host.invalid",
    ] {
        assert!(!text.contains(secret), "Debug exposed {secret}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn child_writer_failure_retains_credit_and_close_retry_retires_owner() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let first = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let next = Arc::new(tokio::sync::Notify::new());
        let (mut r, f) = rig_scripts(
            flavor,
            true,
            vec![vec![
                sampler::ScriptedResponse::Gated {
                    started: first.clone(),
                    release: release.clone(),
                    events: vec![
                        sampler::SamplingEvent::TextDelta {
                            request_id: String::new(),
                            text: "pending child bytes".repeat(1024),
                        },
                        sampler::SamplingEvent::Completed {
                            request_id: String::new(),
                            response: protocol::ConversationResponse::assistant("done", vec![]),
                        },
                    ],
                },
                sampler::ScriptedResponse::Gated {
                    started: next.clone(),
                    release: Arc::new(tokio::sync::Notify::new()),
                    events: vec![],
                },
            ]],
        )
        .await;
        let root = r.open_session().await;
        let prompt = r
            .begin_call(
                "session/prompt",
                json!({"sessionId":root,"prompt":[{"type":"text","text":"parent"}]}),
            )
            .await;
        f.started.notified().await;
        let h = f.handles.lock().unwrap()[0].clone();
        let c = h.subagent_control().unwrap();
        let child = spawn_v2(
            &c,
            "first".into(),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        first.notified().await;
        send_v2(
            &c,
            &child.canonical_path,
            "must never run".into(),
            tools::AgentMessageMode::Queue,
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        f.release.notify_one();
        r.wait_id(&prompt).await;
        let cell = r.gateway().lifecycle().session(&root).unwrap();
        r.gate().pause();
        release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(13), async {
            while cell.consumer_failure().is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await
            }
        })
        .await
        .expect("real child barrier must time out");
        assert!(r.content_bytes() > r.writer_idle_bytes());
        assert!(r.outbox_queued_bytes() > 0);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), next.notified())
                .await
                .is_err()
        );
        let error = tokio::time::timeout(std::time::Duration::from_secs(12), cell.close())
            .await
            .expect("bounded close")
            .expect_err("unconfirmed bytes cannot retire owner");
        assert!(error.message.contains("not confirmed"), "{error:?}");
        assert!(r.content_bytes() > r.writer_idle_bytes());
        assert_eq!(r.session_count(), 1);
        r.gate().resume();
        let closed = cell.close().await;
        assert!(closed.is_ok(), "{closed:?}");
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while r.content_bytes() != r.writer_idle_bytes() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await
            }
        })
        .await
        .expect(
            "confirmed close releases projection and child source guards even with retained handle",
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn identical_provider_call_ids_are_scoped_to_root_and_each_child() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let home = tempfile::tempdir().unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let st = started.clone();
        let rel = release.clone();
        let count = std::sync::atomic::AtomicUsize::new(0);
        let f = Arc::new(Factory {
            catalogs: Mutex::new(vec![]),
            handles: Mutex::new(vec![]),
            started,
            release,
            inner: acp::ShellSessionFactory::new(chat::SessionStorageLayout {
                root: home.path().into(),
            })
            .with_subagents()
            .with_route(test_route())
            .with_sampler_factory(move || {
                let first = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
                sampler::scripted_handle(vec![if first {
                    sampler::ScriptedResponse::Gated {
                        started: st.clone(),
                        release: rel.clone(),
                        events: tool_response(),
                    }
                } else {
                    sampler::ScriptedResponse::Events(tool_response())
                }])
                .0
            }),
        });
        let mut r =
            AcpTestRig::start_with_factory(flavor, acp::ServerLimits::default(), f.clone(), home)
                .await;
        r.set_client_capabilities(json!({"subagents":{}}));
        r.initialize().await;
        let root = r.open_session().await;
        let prompt = r
            .begin_call(
                "session/prompt",
                json!({"sessionId":root,"prompt":[{"type":"text","text":"parent"}]}),
            )
            .await;
        f.started.notified().await;
        let h = f.handles.lock().unwrap()[0].clone();
        let c = h.subagent_control().unwrap();
        for n in 0..2 {
            spawn_v2(
                &c,
                format!("child {n}"),
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
        }
        f.release.notify_one();
        let requests = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let _ = r.collect().await;
                let requests: Vec<_> = r
                    .trace()
                    .frames
                    .iter()
                    .filter(|v| v["method"] == "session/request_permission")
                    .cloned()
                    .collect();
                if requests.len() == 3 {
                    break requests;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{flavor:?}: expected three real permission requests, frames={:?}, pending_reverse={}, outbox_bytes={}", r.trace().frames, r.pending_reverse_requests(), r.outbox_queued_bytes()));
        let mut ids = std::collections::HashSet::new();
        let mut sessions = std::collections::HashSet::new();
        for request in requests {
            let session = request["params"]["sessionId"].clone();
            let call = if flavor == ProtocolFlavor::V1 {
                request["params"]["toolCall"]["toolCallId"].clone()
            } else {
                request["params"]["subject"]["toolCall"]["toolCallId"].clone()
            };
            assert!(ids.insert(call.as_str().unwrap().to_string()));
            sessions.insert(session.as_str().unwrap().to_string());
            assert_ne!(call, "same-provider-call");
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if r.trace().frames.iter().any(|v| {
                        v["params"]["sessionId"] == session
                            && v["params"]["update"]["toolCallId"] == call
                    }) {
                        break;
                    }
                    r.receive_frames().await;
                }
            })
            .await
            .unwrap();
        }
        assert_eq!(sessions.len(), 3);
        assert!(sessions.contains(&root));
        h.shutdown_subagents().await.unwrap();
        r.notify("session/cancel", json!({"sessionId":root})).await;
        r.wait_id(&prompt).await;
        r.close_session(&root).await;
        assert!(!r.cwd().join("child-permission-executed").exists());
        assert_eq!(r.session_count(), 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disabled_new_child_is_rejected_before_sampler_construction() {
    let home = tempfile::tempdir().unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let st = started.clone();
    let rel = release.clone();
    let made = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let probe = made.clone();
    let f = Arc::new(Factory {
        catalogs: Mutex::new(vec![]),
        handles: Mutex::new(vec![]),
        started,
        release,
        inner: acp::ShellSessionFactory::new(chat::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_subagents()
        .with_route(test_route())
        .with_sampler_factory(move || {
            sampler::scripted_handle(vec![sampler::ScriptedResponse::Gated {
                started: st.clone(),
                release: rel.clone(),
                events: vec![],
            }])
            .0
        })
        .with_child_sampler_factory(move |config| {
            assert_eq!(config.route.route_name, "local");
            probe.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            sampler::scripted_handle(vec![sampler::ScriptedResponse::HangUntilCancel]).0
        }),
    });
    let mut r = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        f.clone(),
        home,
    )
    .await;
    r.set_client_capabilities(json!({"subagents":{}}));
    r.initialize().await;
    let root = r.open_session().await;
    let prompt = r
        .begin_call(
            "session/prompt",
            json!({"sessionId":root,"prompt":[{"type":"text","text":"parent"}]}),
        )
        .await;
    f.started.notified().await;
    let h = f.handles.lock().unwrap()[0].clone();
    let c = h.subagent_control().unwrap();
    let catalog = f.catalogs.lock().unwrap()[0].clone();
    catalog.set_provider_disabled("local", true);
    let result = spawn_v2(
        &c,
        "disabled child".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await;
    assert!(result.is_err(), "{result:?}");
    assert_eq!(
        made.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "disabled directory must prevent discovery/sampler construction"
    );
    catalog.set_provider_disabled("local", false);
    spawn_v2(
        &c,
        "enabled child".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(made.load(std::sync::atomic::Ordering::SeqCst), 1);
    h.shutdown_subagents().await.unwrap();
    r.notify("session/cancel", json!({"sessionId":root})).await;
    r.wait_id(&prompt).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn default_sixteen_resident_slots_count_actual_roots_and_completed_child() {
    let (mut r, f) = rig(ProtocolFlavor::V1, true).await;
    let root = r.open_session().await;
    let mut other_roots = Vec::new();
    for _ in 0..14 {
        other_roots.push(r.open_session().await);
    }
    let prompt = r
        .begin_call(
            "session/prompt",
            json!({"sessionId":root,"prompt":[{"type":"text","text":"parent"}]}),
        )
        .await;
    f.started.notified().await;
    let h = f.handles.lock().unwrap()[0].clone();
    let c = h.subagent_control().unwrap();
    spawn_v2(
        &c,
        "sixteenth resident".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if c.snapshots()
                .await
                .unwrap()
                .iter()
                .filter(|s| s.session_id != s.root_session_id)
                .all(|s| s.status == tools::AgentStatus::Completed)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await
        }
    })
    .await
    .unwrap();
    assert!(spawn_v2(
        &c,
        "seventeenth child".into(),
        &tokio_util::sync::CancellationToken::new()
    )
    .await
    .is_err());
    assert!(r
        .call("session/new", json!({"cwd":r.cwd(),"mcpServers":[]}))
        .await
        .get("error")
        .is_some());
    h.shutdown_subagents().await.unwrap();
    other_roots.push(r.open_session().await);
    f.release.notify_one();
    r.wait_id(&prompt).await;
    r.close_session(&root).await;
    for id in other_roots {
        r.close_session(&id).await;
    }
    assert_eq!(r.session_count(), 0);
}

async fn completed_child_history(
    flavor: ProtocolFlavor,
    native: bool,
) -> (AcpTestRig, Arc<Factory>, String, std::path::PathBuf) {
    let (mut origin, f) = rig_scripts(
        flavor,
        native,
        vec![vec![sampler::ScriptedResponse::Events(vec![
            sampler::SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "child first ".into(),
            },
            sampler::SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "child second".into(),
            },
            sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant(
                    "child first child second",
                    vec![],
                ),
            },
        ])]],
    )
    .await;
    let root = origin.open_session().await;
    let prompt = origin
        .begin_call(
            "session/prompt",
            json!({"sessionId":root,"prompt":[{"type":"text","text":"parent"}]}),
        )
        .await;
    f.started.notified().await;
    let h = f.handles.lock().unwrap()[0].clone();
    let c = h.subagent_control().unwrap();
    spawn_v2(
        &c,
        "historical child".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if c.snapshots()
                .await
                .unwrap()
                .iter()
                .filter(|s| s.session_id != s.root_session_id)
                .all(|s| s.status == tools::AgentStatus::Completed)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await
        }
    })
    .await
    .unwrap();
    f.release.notify_one();
    origin.wait_id(&prompt).await;
    let cwd = origin.cwd().to_path_buf();
    assert!(origin
        .call("session/close", json!({"sessionId":root}))
        .await
        .get("result")
        .is_some());
    (origin, f, root, cwd)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn generic_child_load_preserves_single_declaration() {
    let (origin, factory, root, cwd) = completed_child_history(ProtocolFlavor::V1, false).await;
    let original = origin
        .trace()
        .frames
        .iter()
        .map(|v| &v["params"]["update"])
        .find(|u| {
            u["sessionUpdate"] == "tool_call_update"
                && u["content"]
                    .to_string()
                    .contains("child first child second")
        })
        .unwrap()
        .clone();
    let mut restored = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        tempfile::tempdir().unwrap(),
    )
    .await;
    restored.set_client_capabilities(json!({}));
    restored.initialize().await;
    let result = restored
        .call(
            "session/load",
            json!({"sessionId":root,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    assert!(result.get("result").is_some());
    let updates: Vec<_> = restored
        .trace()
        .frames
        .iter()
        .map(|v| &v["params"]["update"])
        .filter(|u| u["toolCallId"] == original["toolCallId"])
        .collect();
    let declarations: Vec<_> = updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "tool_call")
        .collect();
    assert_eq!(declarations.len(), 1);
    let original_title = origin
        .trace()
        .frames
        .iter()
        .map(|v| &v["params"]["update"])
        .rev()
        .filter(|u| u["toolCallId"] == original["toolCallId"])
        .find_map(|u| u["title"].as_str())
        .unwrap();
    assert_eq!(
        updates.iter().rev().find_map(|u| u["title"].as_str()),
        Some(original_title)
    );
    assert!(updates.iter().any(|u| u["content"]
        .to_string()
        .contains("child first child second")));
    assert_eq!(
        updates.iter().rev().find_map(|u| u["status"].as_str()),
        Some("completed")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mixed_child_history_declares_tree_before_body_and_preserves_later_patches() {
    check_mixed_child_history(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn generic_load_rejects_shared_root_and_child_id_before_replay() {
    check_mixed_child_history(true).await;
}

async fn check_mixed_child_history(shared_id: bool) {
    let (mut origin, factory, root, cwd) = completed_child_history(ProtocolFlavor::V1, true).await;
    let history = factory.handles.lock().unwrap()[0].session_path();
    let root_store = shell::SubagentStore::open(&history).unwrap();
    let meta = std::fs::read_dir(root_store.directory())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| {
            p.to_string_lossy().ends_with(".meta.json")
                && !p.to_string_lossy().ends_with(".jsonl.meta.json")
        })
        .unwrap();
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(meta).unwrap()).unwrap();
    let parent_path =
        std::path::PathBuf::from(record["snapshot"]["session_path"].as_str().unwrap());
    let leaf_store = shell::SubagentStore::open(&parent_path).unwrap();
    let (_, leaf_path) = chat::create_session_file(leaf_store.directory()).unwrap();
    let leaf_chat = chat::ChatStateHandle::spawn(leaf_path.clone(), "leaf history".into())
        .await
        .unwrap();
    leaf_chat
        .push_user_message("leaf input".into())
        .await
        .unwrap();
    async fn append_history_tool(chat: &chat::ChatStateHandle, name: &str) {
        chat.push_item(protocol::ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: format!("{name}-call"),
                name: name.into(),
                arguments: "{}".into(),
            }],
        ))
        .await
        .unwrap();
        chat.push_item(protocol::ConversationItem::tool_result(
            format!("{name}-call"),
            format!("{name}-result"),
        ))
        .await
        .unwrap();
    }
    append_history_tool(&leaf_chat, "leaf history tool").await;
    leaf_chat.shutdown_history().await.unwrap();
    let leaf_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let parent_sid = parent_path.file_stem().unwrap().to_str().unwrap();
    let canonical = format!(
        "{}/leaf",
        record["canonical_path"].as_str().unwrap_or("/root/child")
    );
    record["session_id"] = json!(leaf_id);
    record["parent_session_id"] = json!(parent_sid);
    record["canonical_path"] = json!(canonical);
    record["task_name"] = json!("leaf");
    record["depth"] = json!(2);
    record["history_only"] = json!(true);
    record["resumable"] = json!(false);
    record["snapshot"]["session_id"] = json!(leaf_id);
    record["snapshot"]["parent_session_id"] = json!(parent_sid);
    record["snapshot"]["canonical_path"] = json!(canonical);
    record["snapshot"]["task_name"] = json!("leaf");
    record["snapshot"]["session_path"] = json!(leaf_path);
    record["snapshot"]["task_line"] = json!("history-only leaf");
    record["snapshot"]["resident"] = json!(false);
    record["snapshot"]["resumable"] = json!(false);
    std::fs::write(
        leaf_store.directory().join(format!("{leaf_id}.meta.json")),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();

    // An ordinary tool inside the parent may reuse a wire ID from another child.
    let load = origin
        .call(
            "session/load",
            json!({"sessionId":root,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    assert!(load.get("result").is_some());
    let leaf_wire = origin
        .trace()
        .frames
        .iter()
        .map(|f| &f["params"]["update"])
        .find(|u| u["sessionUpdate"] == "subagent_update" && u["title"] == "history-only leaf")
        .unwrap()["sessionId"]
        .clone();
    assert!(origin
        .call("session/close", json!({"sessionId":root}))
        .await
        .get("result")
        .is_some());

    // Model a generic writer reopening the native history. Keep its real owner
    // and wire identity, and append through the same durable journal API.
    let budget = protocol::ContentBudget::new(10000, 512 * 1024 * 1024);
    let (rows, _guard) = chat::ProjectionJournal::snapshot_reserved(&history, &budget).unwrap();
    let native = rows
        .iter()
        .find(|r| {
            r.payload["acpChild"] == 1 && r.payload["update"]["sessionUpdate"] == "subagent_update"
        })
        .unwrap();
    let child = &native.payload["childSessionId"];
    let journal = chat::ProjectionJournal::open(&history).unwrap();
    let first = json!({"sessionUpdate":"tool_call","toolCallId":child,"title":"first declaration","kind":"other","status":"in_progress","content":[{"type":"content","content":{"type":"text","text":"first body"}}]});
    let ordinary = json!({"sessionUpdate":"tool_call","toolCallId":leaf_wire,"title":"ordinary tool","kind":"read","status":"completed"});
    let later = json!({"sessionUpdate":"tool_call","toolCallId":child,"title":"updated title","kind":"other","status":"completed","content":[{"type":"content","content":{"type":"text","text":"last body"}}]});
    let ordinary_update = json!({"sessionUpdate":"tool_call_update","toolCallId":leaf_wire,"status":"completed","title":"ordinary result"});
    // The root's tool has an ordinal binding, with no public tool_call row.
    let root_chat = chat::ChatStateHandle::load(history.clone(), "root".into())
        .await
        .unwrap();
    let items = root_chat.items().await.unwrap();
    let turn = items
        .iter()
        .find_map(|item| match item {
            protocol::ConversationItem::User(user) => {
                user.client_message.as_ref().map(|m| m.message_id.clone())
            }
            _ => None,
        })
        .expect("the original ACP prompt has a durable client identity");
    append_history_tool(&root_chat, "root native tool").await;
    root_chat.shutdown_history().await.unwrap();
    let mut source = native.source.clone();
    source.owner.turn_id = Some(turn);
    let bound_id = if shared_id {
        leaf_wire.as_str().unwrap()
    } else {
        "root-native-bound-id"
    };
    journal
        .append_public(
            protocol::DisplayKind::Tool,
            source,
            json!({"nativeProjection":{"kind":"tool","ordinal":0,"displayId":bound_id}}),
        )
        .unwrap();
    let leaf_history_id = format!("{}-history-tool-0", leaf_wire.as_str().unwrap());
    let journal_at_root_id = json!({"sessionUpdate":"tool_call","toolCallId":bound_id,"title":"journal at root ID","kind":"other","status":"completed"});
    let journal_at_leaf_id = json!({"sessionUpdate":"tool_call","toolCallId":leaf_history_id,"title":"journal at leaf ID","kind":"other","status":"completed"});
    for update in [
        &first,
        &ordinary,
        &ordinary_update,
        &later,
        &journal_at_root_id,
        &journal_at_leaf_id,
    ] {
        let mut payload = native.payload.clone();
        payload["update"] = update.clone();
        journal
            .append_public(
                protocol::DisplayKind::ChildSession,
                native.source.clone(),
                payload,
            )
            .unwrap();
    }
    let mut restored = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory.clone(),
        tempfile::tempdir().unwrap(),
    )
    .await;
    restored.set_client_capabilities(json!({}));
    restored.initialize().await;
    let result = restored
        .call(
            "session/load",
            json!({"sessionId":root,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    if shared_id {
        assert!(
            result["error"].to_string().contains(
                "generic replay cannot represent a shared root tool and child session ID"
            ),
            "{result}"
        );
        assert!(restored
            .trace()
            .frames
            .iter()
            .all(|frame| frame["method"] != "session/update"));
        // An unsuccessful history replay follows the existing load lifecycle:
        // the restored session remains closeable and holds its history writer.
        let close = restored
            .call("session/close", json!({"sessionId":root}))
            .await;
        assert!(close.get("result").is_some(), "{close}");
        let mut v2 = AcpTestRig::start_with_factory(
            ProtocolFlavor::V2,
            acp::ServerLimits::default(),
            factory,
            tempfile::tempdir().unwrap(),
        )
        .await;
        v2.set_client_capabilities(json!({}));
        v2.initialize().await;
        let resumed = v2
            .call(
                "session/resume",
                json!({"sessionId":root,"cwd":cwd,"mcpServers":[],"replayFrom":{"type":"start"}}),
            )
            .await;
        // V2 has native subagent sessions even with empty client capabilities.
        assert!(resumed.get("result").is_some());
        let frames = &v2.trace().frames;
        assert!(frames.iter().any(|frame| {
            let update = &frame["params"]["update"];
            frame["params"]["sessionId"] == *child
                && update["sessionUpdate"] == "subagent_update"
                && update["sessionId"] == leaf_wire
        }));
        assert!(frames.iter().any(|frame| {
            let update = &frame["params"]["update"];
            frame["params"]["sessionId"] == root
                && update["toolCallId"] == bound_id
                && update["title"] == "root native tool"
        }));
        let close = v2.call("session/close", json!({"sessionId":root})).await;
        assert!(close.get("result").is_some(), "{close}");
        let native = origin
            .call(
                "session/load",
                json!({"sessionId":root,"cwd":cwd,"mcpServers":[]}),
            )
            .await;
        assert!(native.get("result").is_some(), "{native}");
        return;
    }
    assert!(
        result.get("result").is_some(),
        "load error: {:?}",
        result.get("error")
    );
    let updates: Vec<_> = restored
        .trace()
        .frames
        .iter()
        .map(|f| &f["params"]["update"])
        .collect();
    let parent = updates
        .iter()
        .position(|u| u["toolCallId"] == *child && u["sessionUpdate"] == "tool_call")
        .unwrap();
    let leaf = updates
        .iter()
        .position(|u| u["title"] == "history-only leaf")
        .unwrap();
    let body = updates
        .iter()
        .position(|u| u["toolCallId"] == *child && u["content"].to_string().contains("child first"))
        .unwrap();
    let count = updates
        .iter()
        .filter(|u| u["toolCallId"] == *child && u["sessionUpdate"] == "tool_call")
        .count();
    assert_eq!((parent < leaf, leaf < body, count), (true, true, 1));
    let mut first_patch = first;
    first_patch["sessionUpdate"] = json!("tool_call_update");
    let first_position = updates.iter().position(|u| **u == first_patch);
    let ids: Vec<_> = updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "tool_call")
        .map(|u| u["toolCallId"].as_str().unwrap())
        .collect();
    let tool_id = |title| {
        updates
            .iter()
            .find(|u| u["sessionUpdate"] == "tool_call" && u["title"] == title)
            .expect("expected projected tool declaration")["toolCallId"]
            .clone()
    };
    let root_tool = tool_id("root native tool");
    let leaf_tool = tool_id("leaf history tool");
    assert_eq!(root_tool, bound_id);
    assert_eq!(
        (
            root_tool != tool_id("journal at root ID"),
            leaf_tool != tool_id("journal at leaf ID")
        ),
        (true, true)
    );
    for (id, text) in [
        (root_tool, "root native tool-result"),
        (leaf_tool, "leaf history tool-result"),
    ] {
        assert!(updates.iter().any(|u| u["toolCallId"] == id
            && u["sessionUpdate"] == "tool_call_update"
            && u["content"].to_string().contains(text)));
    }
    let unique = ids.iter().collect::<std::collections::HashSet<_>>().len() == ids.len();
    assert_eq!(
        (first_position.is_some_and(|p| body < p), unique),
        (true, true)
    );
    assert!(updates[parent].get("content").is_none() && updates[parent].get("status").is_none());
    let regular = updates
        .iter()
        .position(|u| u["title"] == "ordinary tool")
        .unwrap();
    let alias = updates[regular]["toolCallId"].clone();
    assert_ne!(alias, leaf_wire);
    let mut expected_ordinary = ordinary;
    expected_ordinary["toolCallId"] = alias.clone();
    assert_eq!(*updates[regular], expected_ordinary);
    let mut expected_result = ordinary_update;
    expected_result["toolCallId"] = alias;
    let result_position = updates.iter().position(|u| **u == expected_result).unwrap();
    let mut expected_patch = later;
    expected_patch["sessionUpdate"] = json!("tool_call_update");
    let patch = updates.iter().position(|u| **u == expected_patch).unwrap();
    assert!(
        first_position.unwrap() < regular && regular < result_position && result_position < patch
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_child_replay_preserves_terminal_description() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let (origin, factory, root, cwd) = completed_child_history(flavor, true).await;
        let final_patch = origin
            .trace()
            .frames
            .iter()
            .map(|v| &v["params"]["update"])
            .rev()
            .find(|u| {
                u["sessionUpdate"] == "subagent_update"
                    && u["description"] == "child first child second"
            })
            .expect("live terminal description")
            .clone();
        let mut restored = AcpTestRig::start_with_factory(
            flavor,
            acp::ServerLimits::default(),
            factory,
            tempfile::tempdir().unwrap(),
        )
        .await;
        restored.set_client_capabilities(json!({"subagents":{}}));
        restored.initialize().await;
        let mut params = json!({"sessionId":root,"cwd":cwd,"mcpServers":[]});
        let method = if flavor == ProtocolFlavor::V2 {
            params["replayFrom"] = json!({"type":"start"});
            "session/resume"
        } else {
            "session/load"
        };
        assert!(restored.call(method, params).await.get("result").is_some());
        let replay = restored
            .trace()
            .frames
            .iter()
            .map(|v| &v["params"])
            .rev()
            .find(|p| {
                p["sessionId"] == root
                    && p["update"]["sessionId"] == final_patch["sessionId"]
                    && p["update"]["sessionUpdate"] == "subagent_update"
            })
            .unwrap();
        assert_eq!(replay["update"]["state"]["state"], "idle");
        assert_eq!(replay["update"]["description"], final_patch["description"]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn generic_child_history_reopens_as_native_child_without_root_text() {
    let (_origin, f, root, cwd) = completed_child_history(ProtocolFlavor::V1, false).await;
    let mut restored = AcpTestRig::start_with_factory(
        ProtocolFlavor::V2,
        acp::ServerLimits::default(),
        f.clone(),
        tempfile::tempdir().unwrap(),
    )
    .await;
    restored.initialize().await;
    let result = restored
        .call(
            "session/resume",
            json!({"sessionId":root,"cwd":cwd,"mcpServers":[],"replayFrom":{"type":"start"}}),
        )
        .await;
    assert!(result.get("result").is_some(), "{result}");
    let frames = &restored.trace().frames;
    let child = frames
        .iter()
        .find(|v| v["params"]["update"]["sessionUpdate"] == "subagent_update")
        .unwrap()["params"]["update"]["sessionId"]
        .clone();
    assert!(
        frames.iter().any(|v| v["params"]["sessionId"] == child
            && v["params"]["update"]["sessionUpdate"] == "session_message"
            && v.to_string().contains("child first child second")),
        "generic history must restore its real native child scope: {frames:?}"
    );
    assert!(!frames.iter().any(|v| v["params"]["sessionId"] == root
        && v["params"]["update"]["sessionUpdate"]
            .as_str()
            .is_some_and(|s| s.starts_with("agent_message"))
        && v.to_string().contains("child first")));
}

async fn fix1_generic_history(
    chunks: usize,
) -> (AcpTestRig, Arc<Factory>, String, std::path::PathBuf, usize) {
    let events = (0..2)
        .map(|_| sampler::SamplingEvent::TextDelta {
            request_id: String::new(),
            text: "x".into(),
        })
        .chain(std::iter::once(sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant("x".repeat(chunks), vec![]),
        }))
        .collect();
    let (mut origin, f) = rig_scripts(
        ProtocolFlavor::V1,
        false,
        vec![vec![sampler::ScriptedResponse::Events(events)]],
    )
    .await;
    let root = origin.open_session().await;
    let prompt = origin
        .begin_call(
            "session/prompt",
            json!({"sessionId":root,"prompt":[{"type":"text","text":"parent"}]}),
        )
        .await;
    f.started.notified().await;
    let h = f.handles.lock().unwrap()[0].clone();
    let c = h.subagent_control().unwrap();
    spawn_v2(
        &c,
        "many small child chunks".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            if c.snapshots()
                .await
                .unwrap()
                .iter()
                .filter(|s| s.session_id != s.root_session_id)
                .all(|s| s.status == tools::AgentStatus::Completed)
            {
                break;
            }
            let _ = origin.collect().await;
        }
    })
    .await
    .unwrap();
    f.release.notify_one();
    origin.wait_id(&prompt).await;
    let cwd = origin.cwd().to_path_buf();
    let history = h.session_path();
    let _ = origin.collect().await;
    assert!(origin
        .call("session/close", json!({"sessionId":root}))
        .await
        .get("result")
        .is_some());
    let journal = chat::ProjectionJournal::open(&history).unwrap();
    let budget = protocol::ContentBudget::new(10000, 512 * 1024 * 1024);
    let (rows, _guard) = chat::ProjectionJournal::snapshot_reserved(&history, &budget).unwrap();
    let row = rows
        .iter()
        .find(|r| {
            r.payload["acpChild"] == 1
                && r.payload["update"]["sessionUpdate"] == "tool_call_update"
                && r.payload["update"]["content"].is_array()
        })
        .unwrap();
    // Synthesize a valid long persisted generic transcript through the real journal API.
    // Each replacement has the same real child association and 1 additional byte.
    let original_replacements = rows
        .iter()
        .filter(|r| {
            r.payload["acpChild"] == 1
                && r.payload["update"]["toolCallId"] == row.payload["update"]["toolCallId"]
                && r.payload["update"]["content"]
                    .as_array()
                    .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "content"))
        })
        .count();
    let synth_budget = Arc::new(protocol::ContentBudget::new(10000, 512 * 1024 * 1024));
    let mut workspace = None;
    let mut n = 1usize;
    while n <= chunks {
        let end = if n == 1 { 1 } else { (n + 31).min(chunks) };
        let mut items = Vec::with_capacity(end - n + 1);
        for k in n..=end {
            let id = format!("acp-public-synth-{k}");
            let mut payload = row.payload.clone();
            payload["update"]["content"] =
                json!([{"type":"content","content":{"type":"text","text":"x".repeat(k)}}]);
            workspace = Some(
                journal
                    .prepare_public_append(
                        &id,
                        protocol::DisplayKind::ChildSession,
                        &row.source,
                        &payload,
                        &synth_budget,
                        workspace,
                    )
                    .unwrap(),
            );
            items.push((id, payload));
        }
        let ws = workspace.as_ref().unwrap();
        let batch: Vec<_> = items
            .iter()
            .map(|(id, payload)| chat::PreparedPublicAppend {
                id,
                kind: protocol::DisplayKind::ChildSession,
                source: &row.source,
                payload,
                packed: false,
            })
            .collect();
        if !journal
            .try_append_public_batch_prepared(&batch, ws)
            .unwrap()
        {
            for (id, payload) in &items {
                journal
                    .append_public_once_prepared(
                        id,
                        protocol::DisplayKind::ChildSession,
                        &row.source,
                        payload,
                        ws,
                    )
                    .unwrap();
            }
        }
        n = end + 1;
        tokio::task::yield_now().await;
    }
    (origin, f, root, cwd, original_replacements)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fix1_generic_to_native_replay_over_one_outbox_window() {
    let (_origin, f, root, cwd, original_replacements) = fix1_generic_history(1200).await;
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let mut restored = AcpTestRig::start_with_factory(
            flavor,
            acp::ServerLimits::default(),
            f.clone(),
            tempfile::tempdir().unwrap(),
        )
        .await;
        restored.set_client_capabilities(json!({"subagents":{}}));
        restored.initialize().await;
        let gate = restored.gate();
        gate.pause();
        let response = restored
            .begin_call(
                if flavor == ProtocolFlavor::V1 {
                    "session/load"
                } else {
                    "session/resume"
                },
                json!({"sessionId":root,"cwd":cwd,"mcpServers":[],"replayFrom":{"type":"start"}}),
            )
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        gate.resume();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            restored.wait_id(&response),
        )
        .await
        .unwrap();
        println!("1200 one-byte child chunks, paused then resumed replay: {result}");
        assert!(
            result.get("result").is_some(),
            "bounded replay must resume successfully: {result}"
        );
        let _ = restored.collect().await;
        let messages: Vec<_> = restored
            .trace()
            .frames
            .iter()
            .filter(|frame| {
                frame["params"]["update"]["sessionUpdate"] == "session_message"
                    && frame["params"]["update"]["messageId"]
                        .as_str()
                        .is_some_and(|id| id.ends_with("-transcript"))
            })
            .collect();
        assert_eq!(
            messages.len(),
            original_replacements + 1200,
            "all persisted replacements replayed"
        );
        assert_eq!(
            messages.last().unwrap()["params"]["update"]["content"][0]["text"],
            "x".repeat(1200)
        );
        assert!(restored
            .call("session/close", json!({"sessionId":root}))
            .await
            .get("result")
            .is_some());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fix1_partial_replay_retains_snapshot_until_written_close_retry() {
    let (_origin, f, root, cwd, _) = fix1_generic_history(24).await;
    // Admission fails after a real prefix has entered a deliberately small
    // outbox. That prefix and the child snapshot stay owned until retry close.
    let limits = acp::ServerLimits {
        outbound_items: 40,
        outbound_reserved_items: 32,
        ..acp::ServerLimits::default()
    };
    let gate = Arc::new(common::write_gate::FinalGate {
        text: None,
        update: Some("subagent_update"),
        idle: false,
        blocked: std::sync::atomic::AtomicBool::new(true),
        failed: std::sync::atomic::AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        waker: futures::task::AtomicWaker::new(),
    });
    let mut partial = AcpTestRig::start_with_write_gate(
        ProtocolFlavor::V2,
        limits,
        f.clone(),
        tempfile::tempdir().unwrap(),
        "native",
        Some(gate.clone()),
    )
    .await;
    partial.set_client_capabilities(json!({"subagents":{}}));
    partial.initialize().await;
    let response = partial
        .begin_call(
            "session/resume",
            json!({"sessionId":root,"cwd":cwd,"mcpServers":[],"replayFrom":{"type":"start"}}),
        )
        .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("actual child replay declaration reached physical writer");
    let cell = partial.gateway().lifecycle().session(&root).unwrap();
    assert!(partial.outbox_queued_bytes() > 0);
    let error = tokio::time::timeout(std::time::Duration::from_secs(12), cell.close())
        .await
        .unwrap()
        .expect_err("partial child replay cannot retire before the actual prefix is written");
    assert!(
        error.message.contains("write")
            || error.message.contains("barrier")
            || error.message.contains("not confirmed"),
        "{error:?}"
    );
    assert!(
        partial.content_bytes() > partial.writer_idle_bytes(),
        "partial child snapshot remains charged after failed close"
    );
    gate.blocked
        .store(false, std::sync::atomic::Ordering::SeqCst);
    gate.waker.wake();
    cell.close().await.unwrap();
    let failed = partial.wait_id(&response).await;
    assert!(
        failed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("outbound budget exceeded"),
        "{failed}"
    );
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while partial.content_bytes() != partial.writer_idle_bytes() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

struct Fix1QuiesceGate {
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}
#[async_trait::async_trait]
impl acp::OwnedResource for Fix1QuiesceGate {
    async fn cleanup(&mut self) -> Result<(), acp::ResourceCleanupError> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fix1_restore_slot_stolen_by_real_child_preserves_registry_and_admission() {
    let limits = acp::ServerLimits {
        resident_sessions: 2,
        ..acp::ServerLimits::default()
    };
    let (mut r, f) = rig_limited(ProtocolFlavor::V2, true, limits).await;
    let second = r.open_session().await;
    let first = r.open_session().await;
    assert_eq!(r.session_count(), 2);
    let other = f.handles.lock().unwrap()[0].clone();
    let prompt = r
        .begin_call(
            "session/prompt",
            json!({"sessionId":second,"prompt":[{"type":"text","text":"parent"}]}),
        )
        .await;
    f.started.notified().await;
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let registry = r.gateway().lifecycle().registry();
    let lease = registry
        .register(
            acp::ResourceOwner::new(registry.connection(), first.clone()),
            Box::new(Fix1QuiesceGate {
                started: started.clone(),
                release: release.clone(),
            }),
        )
        .unwrap();
    let resume = r
        .begin_call(
            "session/resume",
            json!({"sessionId":first,"cwd":r.cwd(),"mcpServers":[]}),
        )
        .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .expect("old actor and writer stopped before resource cleanup gate");
    let control = other.subagent_control().unwrap();
    spawn_v2(
        &control,
        "steal released resident slot".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(
        spawn_v2(
            &control,
            "over limit".into(),
            &tokio_util::sync::CancellationToken::new()
        )
        .await
        .is_err(),
        "actual root plus child exhaust the two real slots"
    );
    release.notify_one();
    let failed = r.wait_id(&resume).await;
    assert!(
        failed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("resident session limit"),
        "{failed}"
    );
    assert!(
        r.gateway().lifecycle().session(&first).is_some(),
        "failed reserve must retain the quiesced registry entry"
    );
    assert!(r.gateway().lifecycle().session(&second).is_some());
    assert_eq!(
        r.session_count(),
        2,
        "two live registry entries imply zero inflight admissions"
    );
    println!("restore rejected after child stole slot: registry=2, registry+inflight=2; resident root+child=2 and next child denied");
    drop(lease);
    f.release.notify_one();
    r.wait_id(&prompt).await;
    assert!(r
        .call("session/close", json!({"sessionId":second}))
        .await
        .get("result")
        .is_some());
    assert!(r
        .call("session/close", json!({"sessionId":first}))
        .await
        .get("result")
        .is_some());
    assert_eq!(
        r.session_count(),
        0,
        "all actual owners retired, no permanent inflight count"
    );
    println!("after both owners close: registry+inflight=0; reclaim verified by two subsequent root admissions");
    let _ = r.open_session().await;
    let _ = r.open_session().await;
    assert!(r
        .call("session/new", json!({"cwd":r.cwd(),"mcpServers":[]}))
        .await
        .get("error")
        .is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fix1_child_discard_cannot_refund_unwritten_root_source() {
    for (flavor, native) in [
        (ProtocolFlavor::V1, true),
        (ProtocolFlavor::V1, false),
        (ProtocolFlavor::V2, true),
    ] {
        fix1_child_discard_case(flavor, native, false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fix1_root_writer_failure_keeps_tokens_until_close_retry() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        fix1_child_discard_case(flavor, true, true).await;
    }
}

async fn fix1_child_discard_case(flavor: ProtocolFlavor, native: bool, fail_writer: bool) {
    use std::sync::atomic::{AtomicBool, Ordering};

    const CHILD_MARKER: &str = "CHILD_SAMPLE_READY";
    const ROOT_MARKER: &str = "ROOT_UNWRITTEN";
    let writer = Arc::new(common::write_gate::FinalGate {
        idle: false,
        text: Some(ROOT_MARKER),
        update: Some(match flavor {
            ProtocolFlavor::V1 => "agent_message_chunk",
            ProtocolFlavor::V2 => "agent_message",
        }),
        blocked: AtomicBool::new(true),
        failed: AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        waker: futures::task::AtomicWaker::new(),
    });
    let release = Arc::new(tokio::sync::Notify::new());
    let child_sample = sampler::PreludeGate {
        started: Arc::new(tokio::sync::Notify::new()),
        release: release.clone(),
        prelude: vec![
            sampler::SamplingEvent::TextDelta {
                request_id: String::new(),
                text: CHILD_MARKER.into(),
            },
            // A non-text event flushes the child's pending text batch.
            sampler::SamplingEvent::StreamStarted {
                request_id: String::new(),
            },
        ],
        events: vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant("done", vec![]),
        }],
    };
    let (mut r, f) = rig_scripts_with_gate(
        flavor,
        native,
        vec![vec![sampler::ScriptedResponse::PreludeGate(child_sample)]],
        Some(writer.clone()),
    )
    .await;
    let root = r.open_session().await;
    let prompt = r
        .begin_call(
            "session/prompt",
            json!({"sessionId":root,"prompt":[{"type":"text","text":"parent"}]}),
        )
        .await;
    f.started.notified().await;
    let h = f.handles.lock().unwrap()[0].clone();
    let control = h.subagent_control().unwrap();
    let child = spawn_v2(
        &control,
        "child held".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    let sender = h.frozen_event_sender_for_test().unwrap();
    // The child supervisor processes PromptStarted before forwarding this text.
    // Its root declaration is now in the prefix covered by the pump checkpoint.
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if r.collect().await.iter().any(|frame| {
                let update = &frame["params"]["update"];
                if native {
                    update["sessionUpdate"] == "session_message_chunk"
                        && update["content"]["text"] == CHILD_MARKER
                } else {
                    update["sessionUpdate"] == "tool_call_update"
                        && update["content"][0]["content"]["text"] == CHILD_MARKER
                }
            }) {
                break;
            }
        }
    })
    .await
    .expect("client receives the child sample before holding the root");
    pump_checkpoint(&h).await;
    let budget = protocol::ContentBudget::new(10000, 512 * 1024 * 1024);
    let (rows, _hold) =
        chat::ProjectionJournal::snapshot_reserved(&h.session_path(), &budget).unwrap();
    let row = rows
        .iter()
        .rev()
        .find(|row| {
            row.payload["acpChildAssociation"] == 1 && row.payload["agentId"] == child.agent_id
        })
        .expect("actual frozen child association");
    let source = protocol::DisplaySource {
        owner: protocol::ExecutionOwner {
            session_id: row.payload["nativeId"].as_str().unwrap().into(),
            executor_id: Some(row.payload["executorId"].as_str().unwrap().into()),
            turn_id: Some(row.payload["turnId"].as_str().unwrap().into()),
        },
        history_epoch: row.payload["historyEpoch"].as_u64().unwrap(),
    };
    let generation = row.payload["generation"].as_u64().unwrap();
    if native {
        let wire_id = row.payload["wireId"].as_str().unwrap();
        settle_live_native_child(&mut r, &h, &source, generation, &child.agent_id, wire_id).await;
    }
    let root_text = ROOT_MARKER.repeat(1000);
    sender
        .send(shell::SessionEvent::TextDelta {
            text: root_text.clone(),
        })
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        writer.entered.notified().await;
        while r.outbox_queued_bytes() < root_text.len() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("unwritten root reaches the physical writer at its charged size");
    // The wire pause does not freeze the independently owned journal row.
    // A real no-output child receipt passes the shared journal flush before
    // measuring source credit, without waiting for the unwritten root ticket.
    child_discard_checkpoint(&h, &source, generation, &child.agent_id).await;
    assert_eq!(count_journal(&h.session_path(), ROOT_MARKER), 1);
    r.collect().await;
    assert_eq!(count_wire(&r.trace().frames, ROOT_MARKER), 0);
    let before = r.content_bytes();
    assert!(before >= root_text.len());
    // Both accepted auxiliary events (no wire output) and stale sources
    // receive a local discard receipt, but none owns the root reservation.
    for stale in [false, true] {
        for _ in 0..32 {
            let mut source = source.clone();
            if stale {
                source.owner.turn_id = Some("old-child-turn".into());
            }
            sender
                .send(shell::SessionEvent::SubagentTranscript {
                    written: None,
                    source: Some(source),
                    generation,
                    agent_id: child.agent_id.clone(),
                    correlation: test_correlation(&child.agent_id),
                    event: Box::new(shell::SessionEvent::HistoryPosition {
                        before_assistant_ordinal: 0,
                    }),
                })
                .unwrap();
        }
        let (done, ack) = tokio::sync::oneshot::channel();
        sender
            .send(shell::SessionEvent::ForkBarrier {
                done: Arc::new(Mutex::new(Some(done))),
            })
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), ack)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            r.content_bytes(),
            before,
            "{flavor:?}/{native} stale={stale}: unrelated child ack refunded unwritten root source"
        );
    }
    if fail_writer {
        let cell = r.gateway().lifecycle().session(&root).unwrap();
        f.release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(13), async {
            while cell.consumer_failure().is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("root barrier failure observed");
        assert!(
            r.content_bytes() >= root_text.len(),
            "root failure cannot confirm source token"
        );
        let error = tokio::time::timeout(std::time::Duration::from_secs(12), cell.close())
            .await
            .unwrap()
            .expect_err("failed writer cannot retire source owner");
        assert!(error.message.contains("not confirmed"), "{error:?}");
        assert!(r.content_bytes() >= root_text.len());
        writer.blocked.store(false, Ordering::SeqCst);
        writer.waker.wake();
        cell.close().await.unwrap();
        r.wait_id(&prompt).await;
    } else {
        writer.blocked.store(false, Ordering::SeqCst);
        writer.waker.wake();
        release.notify_one();
        f.release.notify_one();
        r.wait_id(&prompt).await;
        assert!(r
            .call("session/close", json!({"sessionId":root}))
            .await
            .get("result")
            .is_some());
    }
    assert!(
        r.content_bytes() > r.writer_idle_bytes(),
        "the explicit frozen sender still owns paid source identity after close"
    );
    drop(sender);
    assert_eq!(r.content_bytes(), r.writer_idle_bytes());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fix1_v1_unread_root_survives_failure_exit() {
    let child_started = Arc::new(tokio::sync::Notify::new());
    let child_release = Arc::new(tokio::sync::Notify::new());
    let (mut r, f) = rig_scripts(
        ProtocolFlavor::V1,
        true,
        vec![vec![sampler::ScriptedResponse::Gated {
            started: child_started.clone(),
            release: child_release.clone(),
            events: vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("child-held", vec![]),
            }],
        }]],
    )
    .await;
    let root = r.open_session().await;
    let prompt = r
        .begin_call(
            "session/prompt",
            json!({"sessionId":root,"prompt":[{"type":"text","text":"parent"}]}),
        )
        .await;
    f.started.notified().await;
    let h = f.handles.lock().unwrap()[0].clone();
    let control = h.subagent_control().unwrap();
    let child = spawn_v2(
        &control,
        "child held".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    child_started.notified().await;
    let sender = h.frozen_event_sender_for_test().unwrap();
    let (done, ack) = tokio::sync::oneshot::channel();
    sender
        .send(shell::SessionEvent::ForkBarrier {
            done: Arc::new(Mutex::new(Some(done))),
        })
        .unwrap();
    ack.await.unwrap();
    let _ = r.collect().await;
    let budget = protocol::ContentBudget::new(10000, 512 * 1024 * 1024);
    let (rows, _hold) =
        chat::ProjectionJournal::snapshot_reserved(&h.session_path(), &budget).unwrap();
    let row = rows
        .iter()
        .rev()
        .find(|row| {
            row.payload["acpChildAssociation"] == 1 && row.payload["agentId"] == child.agent_id
        })
        .expect("child association");
    let source = protocol::DisplaySource {
        owner: protocol::ExecutionOwner {
            session_id: row.payload["nativeId"].as_str().unwrap().into(),
            executor_id: Some(row.payload["executorId"].as_str().unwrap().into()),
            turn_id: Some(row.payload["turnId"].as_str().unwrap().into()),
        },
        history_epoch: row.payload["historyEpoch"].as_u64().unwrap(),
    };
    let generation = row.payload["generation"].as_u64().unwrap();
    let wire_id = row.payload["wireId"].as_str().unwrap();
    settle_live_native_child(&mut r, &h, &source, generation, &child.agent_id, wire_id).await;
    let usage_started = Arc::new(tokio::sync::Notify::new());
    let usage_release = Arc::new(tokio::sync::Notify::new());
    h.set_inject_test_pause(Some(shell::InjectTestPause {
        after_lease: None,
        after_persist: None,
        after_empty_lease: None,
        after_usage: Some(usage_started.clone()),
        after_config_commit: None,
        resume: usage_release.clone(),
    }));
    r.gate().pause();
    f.release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(3), usage_started.notified())
        .await
        .expect("root turn paused after usage and before TurnEnded");
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while h.pending_event_content_bytes() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("event queue did not drain before the terminal barrier");
    // Hold the foreground reader at a real physical-write barrier while the
    // turn is still live. The pump can then dequeue a subsequent root body
    // into that reader without letting the reader admit it to the outbox.
    let (reference_ack, reference) = tools::TerminalPresentation::channel(None);
    let before_reference = r.outbox_queued_bytes();
    sender
        .send(shell::SessionEvent::ToolTerminalAvailable {
            call_id: "N1_TERMINAL_CALL".into(),
            terminal_id: "N1_TERMINAL_REF".into(),
            written: reference_ack,
        })
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while r.outbox_queued_bytes() <= before_reference {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("foreground must admit the terminal reference before waiting for its real write");
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), reference.settled())
            .await
            .is_err(),
        "the paused physical writer cannot confirm the reference"
    );
    let canary = "N1_UNREAD_ROOT".repeat(1000);
    sender
        .send(shell::SessionEvent::TextDelta {
            text: canary.clone(),
        })
        .unwrap();
    let (done, ack) = tokio::sync::oneshot::channel();
    sender
        .send(shell::SessionEvent::ForkBarrier {
            done: Arc::new(Mutex::new(Some(done))),
        })
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), ack)
        .await
        .expect("pump must dequeue the canary while the foreground reader is held")
        .unwrap();
    assert_eq!(
        h.pending_event_content_bytes(),
        0,
        "the canary must have left the reliable queue before the failure"
    );
    assert_eq!(
        count_wire(&r.trace().frames, "N1_UNREAD_ROOT"),
        0,
        "the paused writer cannot have published the unread canary"
    );
    let child_body = "N1_CHILD_BARRIER".repeat(200);
    let before_child = r.outbox_queued_bytes();
    sender
        .send(shell::SessionEvent::SubagentTranscript {
            written: None,
            source: Some(source),
            generation,
            agent_id: child.agent_id.clone(),
            correlation: test_correlation(&child.agent_id),
            event: Box::new(shell::SessionEvent::TextDelta { text: child_body }),
        })
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while r.outbox_queued_bytes() <= before_child {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("child barrier must admit a real write ticket");
    let cell = r.gateway().lifecycle().session(&root).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(25), async {
        while !cell.holds_unwritten_text_for_test(&canary).await {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the exact dequeued canary and original paid source must survive failure exit");
    assert!(
        cell.consumer_failure().is_some(),
        "the physical write barrier must have failed"
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), reference.settled())
            .await
            .is_err(),
        "a failed barrier is not a physical-write receipt"
    );
    // Only now let the actor emit TurnEnded, behind the already-dequeued body.
    usage_release.notify_one();
    r.gate().resume();
    cell.close().await.expect("resumed close");
    let _ = r.wait_id(&prompt).await;
    let _ = r.collect().await;
    assert_eq!(
        reference.settled().await,
        Some(tools::TerminalPresentationStatus::Written)
    );
    assert_eq!(
        count_wire(&r.trace().frames, "N1_UNREAD_ROOT"),
        1,
        "recovery must write the original unread body exactly once"
    );
    assert_eq!(
        count_journal(&h.session_path(), "N1_UNREAD_ROOT"),
        1,
        "recovery must persist the original body exactly once"
    );
    assert!(
        r.content_bytes() > r.writer_idle_bytes(),
        "frozen sender retains the actual source until its final use ends"
    );
    drop(sender);
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while r.content_bytes() != r.writer_idle_bytes() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("confirmed close must release source credit");
    drop(child_release);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fix1_v1_failure_exit_keeps_roots_past_outbound_budget() {
    let child_started = Arc::new(tokio::sync::Notify::new());
    let child_release = Arc::new(tokio::sync::Notify::new());
    let root_started = Arc::new(tokio::sync::Notify::new());
    let root_release = Arc::new(tokio::sync::Notify::new());
    let home = tempfile::tempdir().unwrap();
    let st = root_started.clone();
    let rel = root_release.clone();
    let child_st = child_started.clone();
    let child_rel = child_release.clone();
    let count = std::sync::atomic::AtomicUsize::new(0);
    let f = Arc::new(Factory {
        catalogs: Mutex::new(vec![]),
        handles: Mutex::new(vec![]),
        started: root_started.clone(),
        release: root_release.clone(),
        inner: acp::ShellSessionFactory::new(chat::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_subagents()
        .with_route(test_route())
        .with_sampler_factory(move || {
            let script = if count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                vec![sampler::ScriptedResponse::Gated {
                    started: st.clone(),
                    release: rel.clone(),
                    events: vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("ROOT ONLY", vec![]),
                    }],
                }]
            } else {
                vec![sampler::ScriptedResponse::Gated {
                    started: child_st.clone(),
                    release: child_rel.clone(),
                    events: vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("child-held", vec![]),
                    }],
                }]
            };
            sampler::scripted_handle(script).0
        }),
    });
    // 32 slots stay reserved for control. Data admission fails before the
    // parked root bodies can all be notified in one unbarriered pass.
    let limits = acp::ServerLimits {
        outbound_items: 64,
        outbound_reserved_items: 32,
        ..acp::ServerLimits::default()
    };
    let mut r = AcpTestRig::start_with_factory(ProtocolFlavor::V1, limits, f.clone(), home).await;
    r.set_client_capabilities(json!({"subagents":{}}));
    r.initialize().await;
    let root = r.open_session().await;
    let prompt = r
        .begin_call(
            "session/prompt",
            json!({"sessionId":root,"prompt":[{"type":"text","text":"parent"}]}),
        )
        .await;
    root_started.notified().await;
    let h = f.handles.lock().unwrap()[0].clone();
    let child = spawn_v2(
        &h.subagent_control().unwrap(),
        "child held".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    child_started.notified().await;
    let sender = h.frozen_event_sender_for_test().unwrap();
    let (done, ack) = tokio::sync::oneshot::channel();
    sender
        .send(shell::SessionEvent::ForkBarrier {
            done: Arc::new(Mutex::new(Some(done))),
        })
        .unwrap();
    ack.await.unwrap();
    let _ = r.collect().await;
    let budget = protocol::ContentBudget::new(10000, 512 * 1024 * 1024);
    let (rows, _hold) =
        chat::ProjectionJournal::snapshot_reserved(&h.session_path(), &budget).unwrap();
    let row = rows
        .iter()
        .rev()
        .find(|row| {
            row.payload["acpChildAssociation"] == 1 && row.payload["agentId"] == child.agent_id
        })
        .expect("child association");
    let source = protocol::DisplaySource {
        owner: protocol::ExecutionOwner {
            session_id: row.payload["nativeId"].as_str().unwrap().into(),
            executor_id: Some(row.payload["executorId"].as_str().unwrap().into()),
            turn_id: Some(row.payload["turnId"].as_str().unwrap().into()),
        },
        history_epoch: row.payload["historyEpoch"].as_u64().unwrap(),
    };
    let generation = row.payload["generation"].as_u64().unwrap();
    let wire_id = row.payload["wireId"].as_str().unwrap();
    settle_live_native_child(&mut r, &h, &source, generation, &child.agent_id, wire_id).await;
    let usage_started = Arc::new(tokio::sync::Notify::new());
    let usage_release = Arc::new(tokio::sync::Notify::new());
    h.set_inject_test_pause(Some(shell::InjectTestPause {
        after_lease: None,
        after_persist: None,
        after_empty_lease: None,
        after_usage: Some(usage_started.clone()),
        after_config_commit: None,
        resume: usage_release.clone(),
    }));
    r.gate().pause();
    root_release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(3), usage_started.notified())
        .await
        .expect("root turn paused after usage");
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while h.pending_event_content_bytes() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("queue did not drain before the prefix");
    let prefix = "N2_PREFIX".repeat(80);
    let before_prefix = r.outbox_queued_bytes();
    sender
        .send(shell::SessionEvent::TextDelta { text: prefix })
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while r.outbox_queued_bytes() <= before_prefix {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("prefix admitted before TurnEnded");
    // Keep the actor before TurnEnded until all of the following events have
    // entered the reliable stream. A text event emitted after TurnEnded is
    // stale and would not test recovery of a live turn's queued bodies.
    let child_body = "N2_CHILD_BARRIER".repeat(40);
    let before_child = r.outbox_queued_bytes();
    sender
        .send(shell::SessionEvent::SubagentTranscript {
            written: None,
            source: Some(source),
            generation,
            agent_id: child.agent_id.clone(),
            correlation: test_correlation(&child.agent_id),
            event: Box::new(shell::SessionEvent::TextDelta { text: child_body }),
        })
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while r.outbox_queued_bytes() <= before_child {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("child barrier is holding the pump");
    let markers: Vec<String> = (0..40).map(|i| format!("N2_HELD_{i:02}")).collect();
    let queued: usize = markers.iter().map(|marker| marker.len()).sum();
    for marker in &markers {
        sender
            .send(shell::SessionEvent::TextDelta {
                text: marker.clone(),
            })
            .unwrap();
    }
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while h.pending_event_content_bytes() < queued {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("parked root bodies did not fill the reliable queue");
    let cell = r.gateway().lifecycle().session(&root).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(13), async {
        while cell.consumer_failure().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("writer barrier must fail while parked bodies are still unwritten");
    assert!(
        r.content_bytes() >= queued,
        "failure exit refunded parked root bodies before close, content={}",
        r.content_bytes()
    );
    // The pending bodies precede TurnEnded in the actual reliable stream.
    usage_release.notify_one();
    r.gate().resume();
    // Close uses a five-second soft waiter and a thirty-second owned cleanup.
    // Under the parallel suite a soft timeout may precede confirmation even
    // though that same cleanup still owns the parked bodies. Retry the real
    // close, with the hard deadline, without treating a timeout as success.
    let close_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match cell.close().await {
            Ok(_) => break,
            Err(error) => {
                assert_eq!(
                    error.message, "session shutdown not confirmed; retry close",
                    "{error:?}"
                );
                assert!(
                    r.content_bytes() > r.writer_idle_bytes(),
                    "unconfirmed close must keep its source owner paid"
                );
                assert!(
                    tokio::time::Instant::now() < close_deadline,
                    "resumed close did not confirm within the hard deadline: {error:?}"
                );
            }
        }
    }
    let _ = r.wait_id(&prompt).await;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let _ = r.collect().await;
            let wire = r
                .trace()
                .frames
                .iter()
                .map(|frame| frame.to_string())
                .collect::<String>();
            if markers.iter().all(|marker| wire.contains(marker)) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("close dropped already-dequeued root bodies after outbound budget rejection");
    for marker in &markers {
        assert_eq!(
            count_wire(&r.trace().frames, marker),
            1,
            "root body must be written exactly once: {marker}"
        );
        assert_eq!(
            count_journal(&h.session_path(), marker),
            1,
            "root body must be journaled exactly once: {marker}"
        );
    }
    assert!(
        r.content_bytes() > r.writer_idle_bytes(),
        "frozen sender retains the actual source until its final use ends"
    );
    drop(sender);
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while r.content_bytes() != r.writer_idle_bytes() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("confirmed close must release source credit");
    drop(child_release);
}

fn count_wire(frames: &[serde_json::Value], needle: &str) -> usize {
    frames
        .iter()
        .filter(|frame| frame.to_string().contains(needle))
        .count()
}

fn count_journal(path: &std::path::Path, needle: &str) -> usize {
    let budget = protocol::ContentBudget::new(10000, 512 * 1024 * 1024);
    let (rows, _hold) = chat::ProjectionJournal::snapshot_reserved(path, &budget).unwrap();
    rows.iter()
        .filter(|row| row.payload.to_string().contains(needle))
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fix1_v1_partial_config_notify_keeps_mode_suffix() {
    let child_started = Arc::new(tokio::sync::Notify::new());
    let child_release = Arc::new(tokio::sync::Notify::new());
    let root_started = Arc::new(tokio::sync::Notify::new());
    let root_release = Arc::new(tokio::sync::Notify::new());
    let home = tempfile::tempdir().unwrap();
    let st = root_started.clone();
    let rel = root_release.clone();
    let child_st = child_started.clone();
    let child_rel = child_release.clone();
    let count = std::sync::atomic::AtomicUsize::new(0);
    let f = Arc::new(Factory {
        catalogs: Mutex::new(vec![]),
        handles: Mutex::new(vec![]),
        started: root_started.clone(),
        release: root_release.clone(),
        inner: acp::ShellSessionFactory::new(chat::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_subagents()
        .with_route(test_route())
        .with_sampler_factory(move || {
            let script = if count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                vec![sampler::ScriptedResponse::Gated {
                    started: st.clone(),
                    release: rel.clone(),
                    events: vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("ROOT ONLY", vec![]),
                    }],
                }]
            } else {
                vec![sampler::ScriptedResponse::Gated {
                    started: child_st.clone(),
                    release: child_rel.clone(),
                    events: vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("child-held", vec![]),
                    }],
                }]
            };
            sampler::scripted_handle(script).0
        }),
    });
    let limits = acp::ServerLimits {
        outbound_items: 40,
        outbound_reserved_items: 32,
        ..acp::ServerLimits::default()
    };
    let mut rig = AcpTestRig::start_with_factory(ProtocolFlavor::V1, limits, f.clone(), home).await;
    rig.set_client_capabilities(json!({"subagents":{}}));
    rig.initialize().await;
    let root = rig.open_session().await;
    let _prompt = rig
        .begin_call(
            "session/prompt",
            json!({"sessionId":root,"prompt":[{"type":"text","text":"parent"}]}),
        )
        .await;
    root_started.notified().await;
    let handle = f.handles.lock().unwrap()[0].clone();
    let child = spawn_v2(
        &handle.subagent_control().unwrap(),
        "child held".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    child_started.notified().await;
    let sender = handle.frozen_event_sender_for_test().unwrap();
    let (_, _, wire_id) = child_turn_source(&handle, &child.agent_id).await;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let _ = rig.collect().await;
            if rig.trace().frames.iter().any(|frame| {
                frame["method"] == "session/update"
                    && frame["params"]["update"]["sessionUpdate"] == "subagent_update"
                    && frame["params"]["update"]["sessionId"] == wire_id
                    && frame["params"]["update"]["state"]["state"] == "running"
            }) {
                break;
            }
        }
    })
    .await
    .expect("the actual client must receive the child's running update");
    pump_checkpoint(&handle).await;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while rig.outbox_queued_bytes() != 0 {
            let _ = rig.collect().await;
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("child setup must drain before the budget test");
    let _ = rig.collect().await;
    let modes_before = count_wire(&rig.trace().frames, "current_mode_update");
    rig.gate().pause();
    let outbox = rig.outbox();
    let mut probe = 0;
    while outbox.notification_slots_for_test() > 1 {
        rig.peer_notify(
            "session/update",
            json!({"sessionUpdate":"n3_probe","n":probe}),
        )
        .expect("real outbox must admit the measured free data slot");
        probe += 1;
        assert!(probe <= 8);
    }
    assert_eq!(
        outbox.notification_slots_for_test(),
        1,
        "exactly the first of the two config notifications can be admitted"
    );
    let mut config = handle.config_snapshot().await.unwrap();
    config.revision = 1_000_000;
    config.mode = shell::PermissionMode::Bypass;
    config.route.model_id = "N3_SUFFIX_MODEL".into();
    let revision = config.revision;
    let cell = rig.gateway().lifecycle().session(&root).unwrap();
    sender
        .send(shell::SessionEvent::ConfigCommitted {
            config: Box::new(config),
        })
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while cell.consumer_failure().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the second real configuration notify must hit the data budget");
    let error = cell.consumer_failure().unwrap();
    assert!(
        error.message.contains("outbound budget exceeded"),
        "{error:?}"
    );
    assert_eq!(
        cell.config_retry_cursor_for_test(),
        (revision, 1),
        "the first configuration update is admitted and only the mode suffix remains"
    );
    assert_eq!(
        count_wire(&rig.trace().frames, "N3_SUFFIX_MODEL"),
        0,
        "the actual writer has not flushed the first update yet"
    );
    // The consumer may still be handing the held packet back to its owner.
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        while !cell.holds_unwritten_config_for_test(revision).await {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the exact partially published configuration remains owned");
    root_release.notify_one();
    child_release.notify_one();
    rig.gate().resume();
    cell.close().await.expect("retry close");
    let _ = rig.collect().await;
    let modes = count_wire(&rig.trace().frames, "\"currentModeId\":\"bypass\"");
    let models = count_wire(&rig.trace().frames, "N3_SUFFIX_MODEL");
    assert_eq!(
        models, 1,
        "config option update was resent or never queued: {models} modes_before={modes_before}"
    );
    assert_eq!(modes, 1, "mode suffix missing or duplicated after retry");
    drop(child_release);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fix1_v1_rejected_text_delta_is_journaled_once() {
    let child_started = Arc::new(tokio::sync::Notify::new());
    let child_release = Arc::new(tokio::sync::Notify::new());
    let root_started = Arc::new(tokio::sync::Notify::new());
    let root_release = Arc::new(tokio::sync::Notify::new());
    let home = tempfile::tempdir().unwrap();
    let st = root_started.clone();
    let rel = root_release.clone();
    let child_st = child_started.clone();
    let child_rel = child_release.clone();
    let count = std::sync::atomic::AtomicUsize::new(0);
    let f = Arc::new(Factory {
        catalogs: Mutex::new(vec![]),
        handles: Mutex::new(vec![]),
        started: root_started.clone(),
        release: root_release.clone(),
        inner: acp::ShellSessionFactory::new(chat::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_subagents()
        .with_route(test_route())
        .with_sampler_factory(move || {
            let script = if count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                vec![sampler::ScriptedResponse::Gated {
                    started: st.clone(),
                    release: rel.clone(),
                    events: vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("ROOT ONLY", vec![]),
                    }],
                }]
            } else {
                vec![sampler::ScriptedResponse::Gated {
                    started: child_st.clone(),
                    release: child_rel.clone(),
                    events: vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("child-held", vec![]),
                    }],
                }]
            };
            sampler::scripted_handle(script).0
        }),
    });
    let limits = acp::ServerLimits {
        outbound_items: 40,
        outbound_reserved_items: 32,
        ..acp::ServerLimits::default()
    };
    let mut rig = AcpTestRig::start_with_factory(ProtocolFlavor::V1, limits, f.clone(), home).await;
    rig.set_client_capabilities(json!({"subagents":{}}));
    rig.initialize().await;
    let root = rig.open_session().await;
    let _prompt = rig
        .begin_call(
            "session/prompt",
            json!({"sessionId":root,"prompt":[{"type":"text","text":"parent"}]}),
        )
        .await;
    root_started.notified().await;
    let handle = f.handles.lock().unwrap()[0].clone();
    let child = spawn_v2(
        &handle.subagent_control().unwrap(),
        "child held".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    child_started.notified().await;
    let sender = handle.frozen_event_sender_for_test().unwrap();
    let (done, ack) = tokio::sync::oneshot::channel();
    sender
        .send(shell::SessionEvent::ForkBarrier {
            done: Arc::new(Mutex::new(Some(done))),
        })
        .unwrap();
    ack.await.unwrap();
    let budget = protocol::ContentBudget::new(10000, 512 * 1024 * 1024);
    let row = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let (rows, _hold) =
                chat::ProjectionJournal::snapshot_reserved(&handle.session_path(), &budget)
                    .unwrap();
            if let Some(row) = rows.into_iter().rev().find(|row| {
                row.payload["acpChildAssociation"] == 1
                    && row.payload["agentId"] == child.agent_id
                    && row.payload["turnId"].is_string()
            }) {
                return row;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("child association with turn id");
    let source = protocol::DisplaySource {
        owner: protocol::ExecutionOwner {
            session_id: row.payload["nativeId"].as_str().unwrap().into(),
            executor_id: Some(row.payload["executorId"].as_str().unwrap().into()),
            turn_id: Some(row.payload["turnId"].as_str().unwrap().into()),
        },
        history_epoch: row.payload["historyEpoch"].as_u64().unwrap(),
    };
    let generation = row.payload["generation"].as_u64().unwrap();
    let flushed = std::time::Instant::now();
    let mut saw_child_notify = false;
    loop {
        let _ = rig.collect().await;
        if count_wire(&rig.trace().frames, "child held") > 0 {
            saw_child_notify = true;
        }
        if saw_child_notify
            && rig.outbox_queued_bytes() == 0
            && handle.pending_event_content_bytes() == 0
        {
            break;
        }
        if flushed.elapsed() > std::time::Duration::from_secs(3) {
            panic!(
                "startup writes did not flush saw={saw_child_notify} bytes={} pending={}",
                rig.outbox_queued_bytes(),
                handle.pending_event_content_bytes()
            );
        }
        tokio::task::yield_now().await;
    }
    rig.gate().pause();
    let before_child = rig.outbox_queued_bytes();
    sender
        .send(shell::SessionEvent::SubagentTranscript {
            written: None,
            source: Some(source),
            generation,
            correlation: test_correlation(&child.agent_id),

            agent_id: child.agent_id.clone(),
            event: Box::new(shell::SessionEvent::TextDelta {
                text: "N4_CHILD_HOLD".repeat(40),
            }),
        })
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while rig.outbox_queued_bytes() < before_child.saturating_add(400) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("child notify should hold the pump");
    // Data cap is 8. Fill every slot while the child barrier still owns the
    // pump, then park one root chunk that notify must reject.
    let mut seen = rig.gateway().control().snapshot().internal_queued_items;
    let mut probe = 0;
    loop {
        match rig.peer_notify(
            "session/update",
            json!({"sessionUpdate":"n4_probe","n":probe}),
        ) {
            Ok(_) => {}
            Err(_) => break,
        }
        probe += 1;
        assert!(
            probe <= 8,
            "data cap accepted more probes than the data budget, seen={seen}"
        );
        let waiting = seen;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while rig.gateway().control().snapshot().internal_queued_items <= waiting {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("probe {probe} did not queue, seen={waiting}"));
        seen = rig.gateway().control().snapshot().internal_queued_items;
    }
    assert!(
        probe > 0,
        "outbound data cap was not full before the rejected chunk, seen={seen}"
    );
    let marker = "N4_ONCE_CHUNK";
    sender
        .send(shell::SessionEvent::TextDelta {
            text: marker.into(),
        })
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while handle.pending_event_content_bytes() < marker.len() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("rejected chunk was not queued");
    let cell = rig.gateway().lifecycle().session(&root).unwrap();
    assert!(
        cell.consumer_failure().is_none(),
        "child barrier expired before the chunk was parked"
    );
    let occupied = rig.outbox_queued_bytes();
    root_release.notify_one();
    let started = std::time::Instant::now();
    loop {
        if cell.consumer_connection_cleanup_pending() {
            break;
        }
        if started.elapsed() > std::time::Duration::from_secs(25) {
            panic!(
                "rejected chunk was not admitted pending={} failure={} journal={} items={}",
                handle.pending_event_content_bytes(),
                cell.consumer_failure().is_some(),
                count_journal(&handle.session_path(), marker),
                rig.gateway().control().snapshot().internal_queued_items
            );
        }
        tokio::task::yield_now().await;
    }
    let paused_journal = count_journal(&handle.session_path(), marker);
    assert!(
        rig.outbox_queued_bytes() < occupied.saturating_add(120),
        "rejected chunk was admitted to the outbox, bytes={} occupied={occupied}",
        rig.outbox_queued_bytes()
    );
    assert_eq!(
        count_wire(&rig.trace().frames, marker),
        0,
        "rejected chunk reached the wire while the writer was paused"
    );
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !cell.holds_unwritten_text_for_test(marker).await {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the exact unwritten root text and its paid source token remain owned");
    assert!(
        rig.content_bytes() >= marker.len(),
        "unwritten root text is still charged"
    );
    root_release.notify_one();
    child_release.notify_one();
    rig.gate().resume();
    cell.close().await.expect("retry close");
    let _ = rig.collect().await;
    assert_eq!(
        count_wire(&rig.trace().frames, marker),
        1,
        "rejected chunk was notified more than once"
    );
    assert_eq!(
        count_journal(&handle.session_path(), marker),
        1,
        "failed notify left a journal row that retry appended again (paused journal={paused_journal})"
    );
    drop(child_release);
}

async fn idle_v1_pump(
    limits: acp::ServerLimits,
) -> (AcpTestRig, Arc<shell::SessionHandle>, String) {
    let home = tempfile::tempdir().unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let factory = Arc::new(Factory {
        catalogs: Mutex::new(vec![]),
        handles: Mutex::new(vec![]),
        started,
        release,
        inner: acp::ShellSessionFactory::new(chat::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_route(test_route())
        .with_sampler_factory(|| {
            sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
                sampler::SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: "N5_JOURNAL_ONCE".into(),
                },
                sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("N5_JOURNAL_ONCE", vec![]),
                },
            ])])
            .0
        }),
    });
    let mut rig =
        AcpTestRig::start_with_factory(ProtocolFlavor::V1, limits, factory.clone(), home).await;
    rig.initialize().await;
    let root = rig.open_session().await;
    let handle = factory.handles.lock().unwrap()[0].clone();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while rig.outbox_queued_bytes() != 0 || handle.pending_event_content_bytes() != 0 {
            let _ = rig.collect().await;
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("startup writes did not drain");
    // No prompt is open, so v1_active stays None and the pump emits inline.
    let sender = handle.frozen_event_sender_for_test().unwrap();
    let (done, ack) = tokio::sync::oneshot::channel();
    sender
        .send(shell::SessionEvent::ForkBarrier {
            done: Arc::new(Mutex::new(Some(done))),
        })
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), ack)
        .await
        .expect("inline pump did not ack the barrier")
        .unwrap();
    (rig, handle, root)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fix1_v1_inline_partial_config_keeps_mode_suffix() {
    let limits = acp::ServerLimits {
        outbound_items: 40,
        outbound_reserved_items: 32,
        ..acp::ServerLimits::default()
    };
    let (mut rig, handle, root) = idle_v1_pump(limits).await;
    rig.gate().pause();
    let mut seen = rig.gateway().control().snapshot().internal_queued_items;
    assert_eq!(
        seen, 0,
        "data queue was not empty before the inline config, queued {seen}"
    );
    let mut probe = 0;
    while seen < 7 {
        rig.peer_notify(
            "session/update",
            json!({"sessionUpdate":"inline_probe","n":probe}),
        )
        .unwrap_or_else(|error| panic!("probe {probe} at {seen} items: {error}"));
        probe += 1;
        let waiting = seen;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while rig.gateway().control().snapshot().internal_queued_items <= waiting {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("probe {probe} did not queue, seen={waiting}"));
        seen = rig.gateway().control().snapshot().internal_queued_items;
        assert!(probe < 8, "filled the data cap before leaving one slot");
    }
    assert_eq!(
        seen, 7,
        "expected one free data slot for the config option, queued {seen}"
    );
    let mut config = handle.config_snapshot().await.unwrap();
    config.revision = 1_000_000;
    config.mode = shell::PermissionMode::Bypass;
    config.route.model_id = "N5_INLINE_MODEL".into();
    let sender = handle.frozen_event_sender_for_test().unwrap();
    sender
        .send(shell::SessionEvent::ConfigCommitted {
            config: Box::new(config),
        })
        .unwrap();
    let cell = rig.gateway().lifecycle().session(&root).unwrap();
    let started = std::time::Instant::now();
    loop {
        if cell.consumer_failure().is_some()
            && rig.gateway().control().snapshot().internal_queued_items >= 8
        {
            break;
        }
        if started.elapsed() > std::time::Duration::from_secs(13) {
            panic!(
                "inline config did not reject the mode update failure={:?} items={}",
                cell.consumer_failure().is_some(),
                rig.gateway().control().snapshot().internal_queued_items
            );
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        count_wire(&rig.trace().frames, "\"currentModeId\":\"bypass\""),
        0,
        "mode suffix was admitted before the rejected notify"
    );
    rig.gate().resume();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let _ = rig.collect().await;
            if count_wire(&rig.trace().frames, "N5_INLINE_MODEL") >= 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("option update was not flushed");
    cell.close().await.expect("retry close");
    let _ = rig.collect().await;
    let models = count_wire(&rig.trace().frames, "N5_INLINE_MODEL");
    let modes = count_wire(&rig.trace().frames, "\"currentModeId\":\"bypass\"");
    assert_eq!(models, 1, "config option update was resent or never queued");
    assert_eq!(
        modes, 1,
        "mode suffix missing or duplicated after inline retry"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fix1_v1_journal_append_failure_replays_once() {
    let (mut rig, handle, root) = idle_v1_pump(acp::ServerLimits::default()).await;
    let marker = "N5_JOURNAL_ONCE";
    let path = handle.session_path();
    acp::fail_journal_appends_with_text(&path, marker.into(), 1000);
    let (reply, outcome) = tokio::sync::oneshot::channel();
    handle.send(shell::SessionCommand::Prompt {
        prompt_id: "journal-retry-real-source".into(),
        text: "Run a real native prompt".into(),
        image_spans: vec![],
        route: shell::session::FollowUpRoute::Queue,
        respond_to: reply,
        accepted_to: None,
        client_submission: None,
    });
    let cell = rig.gateway().lifecycle().session(&root).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let _ = rig.collect().await;
            if count_wire(&rig.trace().frames, marker) >= 1 && cell.consumer_failure().is_some() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the notified real-source chunk and injected journal failure were not observed");
    let _outcome = tokio::time::timeout(std::time::Duration::from_secs(5), outcome)
        .await
        .expect("native turn did not settle")
        .expect("native turn response dropped");
    assert_eq!(
        count_wire(&rig.trace().frames, marker),
        1,
        "notified chunk was sent more than once"
    );
    assert_eq!(
        count_journal(&path, marker),
        0,
        "injected append must actually fail before retry"
    );

    acp::fail_journal_appends_with_text(&path, marker.into(), 0);
    let cwd = rig.cwd().to_path_buf();
    let closed = rig.call("session/close", json!({"sessionId":root})).await;
    assert!(
        closed.get("result").is_some(),
        "retained journal retry must settle before close: {closed}"
    );
    assert_eq!(
        count_journal(&path, marker),
        1,
        "retry must persist exactly one notified row"
    );

    // The first rig still owns its temporary storage; a fresh connection uses that
    // same real storage rather than loading an already-live session.
    let factory = Arc::new(
        acp::ShellSessionFactory::new(chat::SessionStorageLayout {
            root: cwd.parent().unwrap().to_path_buf(),
        })
        .with_route(test_route())
        .with_sampler_factory(|| sampler::scripted_handle(vec![]).0),
    );
    let mut resumed = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        tempfile::tempdir().unwrap(),
    )
    .await;
    resumed.initialize().await;
    let before = resumed.trace().frames.len();
    let loaded = resumed
        .call(
            "session/load",
            json!({"sessionId":root,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    assert!(loaded.get("result").is_some(), "{loaded}");
    let _ = resumed.collect().await;
    assert_eq!(
        count_wire(&resumed.trace().frames[before..], marker),
        1,
        "notified chunk must replay exactly once; frames={:?}",
        &resumed.trace().frames[before..]
    );
    assert_eq!(
        count_journal(&path, marker),
        1,
        "replay must not append a duplicate row"
    );
    let closed = resumed
        .call("session/close", json!({"sessionId":root}))
        .await;
    assert!(closed.get("result").is_some(), "{closed}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_and_acp_turns_replay_in_order_across_protocols() {
    async fn acp_turn(rig: &mut AcpTestRig, flavor: ProtocolFlavor, root: &str, text: &str) {
        let begin = rig.trace().frames.len();
        let reply = rig
            .call(
                "session/prompt",
                json!({"sessionId":root,"prompt":[{"type":"text","text":text}]}),
            )
            .await;
        assert!(reply.get("result").is_some(), "{reply}");
        if flavor == ProtocolFlavor::V2 {
            let id = reply["result"]["messageId"].as_str().unwrap().to_string();
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let frames = &rig.trace().frames[begin..];
                    let user = frames.iter().position(|frame| {
                        frame["params"]["update"]["sessionUpdate"] == "user_message"
                            && frame["params"]["update"]["messageId"] == id
                    });
                    if user.is_some_and(|user| {
                        frames[user + 1..]
                            .iter()
                            .any(|frame| frame["params"]["update"]["state"] == "idle")
                    }) {
                        break;
                    }
                    rig.collect().await;
                }
            })
            .await
            .expect("accepted v2 prompt did not reach idle");
        }
    }

    async fn native_turn(
        rig: &mut AcpTestRig,
        handle: &shell::SessionHandle,
        id: &str,
        input: &str,
        output: &str,
        completed: bool,
    ) {
        let (reply, outcome) = tokio::sync::oneshot::channel();
        handle.send(shell::SessionCommand::Prompt {
            prompt_id: id.into(),
            text: input.into(),
            image_spans: vec![],
            route: shell::session::FollowUpRoute::Queue,
            respond_to: reply,
            accepted_to: None,
            client_submission: None,
        });
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), outcome).await.unwrap_or_else(|_| panic!("native prompt {id} timeout; running={:?}, queue={:?}, consumer failure={:?}, frames={:?}", handle.running_turn(), handle.queued_previews().len(), rig.gateway().lifecycle().session(&handle.session_id()).and_then(|cell| cell.consumer_failure()), rig.trace().frames)).expect("native prompt response dropped");
        assert_eq!(
            matches!(outcome, shell::TurnOutcome::Completed { .. }),
            completed,
            "{outcome:?}"
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while count_wire(&rig.trace().frames, output) == 0 {
                rig.collect().await;
            }
        })
        .await
        .expect("native output was not sent on the real ACP connection");
    }

    for source in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        for target in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
            eprintln!("mixed native replay: {source:?} -> {target:?}");
            let home = tempfile::tempdir().unwrap();
            let storage = chat::SessionStorageLayout {
                root: home.path().into(),
            };
            let factory = Arc::new(Factory {
                catalogs: Mutex::new(vec![]),
                handles: Mutex::new(vec![]),
                started: Arc::new(tokio::sync::Notify::new()),
                release: Arc::new(tokio::sync::Notify::new()),
                inner: acp::ShellSessionFactory::new(storage.clone())
                    .with_route(test_route())
                    .with_sampler_factory(|| {
                        let complete = |text: &str| {
                            sampler::ScriptedResponse::Events(vec![
                                sampler::SamplingEvent::TextDelta {
                                    request_id: String::new(),
                                    text: text.into(),
                                },
                                sampler::SamplingEvent::Completed {
                                    request_id: String::new(),
                                    response: protocol::ConversationResponse::assistant(
                                        text,
                                        vec![],
                                    ),
                                },
                            ])
                        };
                        sampler::scripted_handle(vec![
                            complete("ACP_FIRST_ANSWER"),
                            complete("NATIVE_COMPLETE_ANSWER"),
                            sampler::ScriptedResponse::Events(vec![
                                sampler::SamplingEvent::TextDelta {
                                    request_id: String::new(),
                                    text: "NATIVE_PARTIAL_ANSWER".into(),
                                },
                                sampler::SamplingEvent::Error {
                                    request_id: String::new(),
                                    error: sampler::SamplingError::Config {
                                        message: "controlled test failure".into(),
                                    },
                                },
                            ]),
                            complete("ACP_LAST_ANSWER"),
                        ])
                        .0
                    }),
            });
            let mut rig = AcpTestRig::start_with_factory(
                source,
                acp::ServerLimits::default(),
                factory.clone(),
                home,
            )
            .await;
            rig.initialize().await;
            let root = rig.open_session().await;
            let handle = factory.handles.lock().unwrap()[0].clone();
            acp_turn(&mut rig, source, &root, "ACP_FIRST_INPUT").await;
            native_turn(
                &mut rig,
                &handle,
                "native-complete",
                "NATIVE_COMPLETE_INPUT",
                "NATIVE_COMPLETE_ANSWER",
                true,
            )
            .await;
            native_turn(
                &mut rig,
                &handle,
                "native-partial",
                "NATIVE_PARTIAL_INPUT",
                "NATIVE_PARTIAL_ANSWER",
                false,
            )
            .await;
            acp_turn(&mut rig, source, &root, "ACP_LAST_INPUT").await;
            let cwd = rig.cwd().to_path_buf();
            let closed = rig.call("session/close", json!({"sessionId":root})).await;
            assert!(closed.get("result").is_some(), "{closed}");
            let resumed_factory =
                Arc::new(acp::ShellSessionFactory::new(storage).with_route(test_route()));
            let mut resumed = AcpTestRig::start_with_factory(
                target,
                acp::ServerLimits::default(),
                resumed_factory,
                tempfile::tempdir().unwrap(),
            )
            .await;
            resumed.initialize().await;
            let begin = resumed.trace().frames.len();
            let method = if target == ProtocolFlavor::V1 {
                "session/load"
            } else {
                "session/resume"
            };
            let loaded = resumed.call(method, json!({"sessionId":root,"cwd":cwd,"mcpServers":[],"replayFrom":{"type":"start"}})).await;
            assert!(
                loaded.get("result").is_some(),
                "{source:?} -> {target:?}: {loaded}"
            );
            let _ = resumed.collect().await;
            let frames = &resumed.trace().frames[begin..];
            let mut markers = vec![
                "ACP_FIRST_INPUT",
                "ACP_FIRST_ANSWER",
                "NATIVE_COMPLETE_INPUT",
                "NATIVE_COMPLETE_ANSWER",
                "NATIVE_PARTIAL_INPUT",
                "NATIVE_PARTIAL_ANSWER",
            ];
            if source == ProtocolFlavor::V1 {
                markers.push("Error: sampler config: controlled test failure");
            } else {
                assert_eq!(
                    count_wire(frames, "controlled test failure"),
                    0,
                    "v2 notices are transient"
                );
            }
            markers.extend(["ACP_LAST_INPUT", "ACP_LAST_ANSWER"]);
            let mut previous = None;
            for marker in markers {
                let matches: Vec<_> = frames
                    .iter()
                    .enumerate()
                    .filter(|(_, frame)| {
                        matches!(
                            frame["params"]["update"]["sessionUpdate"].as_str(),
                            Some(
                                "user_message"
                                    | "user_message_chunk"
                                    | "agent_message"
                                    | "agent_message_chunk"
                            )
                        ) && frame["params"]["update"]["content"]
                            .to_string()
                            .contains(marker)
                    })
                    .map(|(index, _)| index)
                    .collect();
                assert_eq!(
                    matches.len(),
                    1,
                    "{source:?} -> {target:?}: {marker}, frames={frames:?}"
                );
                if let Some(previous) = previous {
                    assert!(
                        previous < matches[0],
                        "{source:?} -> {target:?}: {marker} out of order, frames={frames:?}"
                    );
                }
                previous = Some(matches[0]);
            }
            let closed = resumed
                .call("session/close", json!({"sessionId":root}))
                .await;
            assert!(closed.get("result").is_some(), "{closed}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_native_turn_releases_successor_only_after_real_write() {
    let home = tempfile::tempdir().unwrap();
    let probe = Arc::new(Mutex::new(None));
    let probe_slot = probe.clone();
    let factory = Arc::new(Factory {
        catalogs: Mutex::new(vec![]),
        handles: Mutex::new(vec![]),
        started: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
        inner: acp::ShellSessionFactory::new(chat::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_route(test_route())
        .with_sampler_factory(move || {
            let complete = |text: &str| {
                sampler::ScriptedResponse::Events(vec![
                    sampler::SamplingEvent::TextDelta {
                        request_id: String::new(),
                        text: text.into(),
                    },
                    sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant(text, vec![]),
                    },
                ])
            };
            let (sampler, current) = sampler::scripted_handle(vec![
                complete("GATED_NATIVE_FIRST"),
                complete("GATED_NATIVE_SECOND"),
            ]);
            *probe_slot.lock().unwrap() = Some(current);
            sampler
        }),
    });
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V2,
        acp::ServerLimits::default(),
        factory.clone(),
        home,
    )
    .await;
    rig.initialize().await;
    let root = rig.open_session().await;
    let handle = factory.handles.lock().unwrap()[0].clone();
    let probe = probe.lock().unwrap().clone().expect("sampler probe");
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while rig.outbox_queued_bytes() != 0 || handle.pending_event_content_bytes() != 0 {
            rig.collect().await;
        }
    })
    .await
    .expect("startup writes did not drain");
    rig.gate().pause();
    let submit = |id: &str, body: &str| {
        let (reply, outcome) = tokio::sync::oneshot::channel();
        handle.send(shell::SessionCommand::Prompt {
            prompt_id: id.into(),
            text: body.into(),
            image_spans: vec![],
            route: shell::session::FollowUpRoute::Queue,
            respond_to: reply,
            accepted_to: None,
            client_submission: None,
        });
        outcome
    };
    let first = submit("gated-native-first", "first native input");
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(5), first)
            .await
            .unwrap()
            .unwrap(),
        shell::TurnOutcome::Completed { .. }
    ));
    let second = submit("gated-native-second", "second native input");
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while handle.queued_previews().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("successor did not queue behind the unwritten first turn");
    assert_eq!(probe.submits.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(
        rig.content_bytes() > rig.writer_idle_bytes(),
        "unwritten source must stay charged"
    );
    assert_eq!(count_wire(&rig.trace().frames, "GATED_NATIVE_FIRST"), 0);
    rig.gate().resume();
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(5), second)
            .await
            .expect("successor remained queued after the real write")
            .unwrap(),
        shell::TurnOutcome::Completed { .. }
    ));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while count_wire(&rig.trace().frames, "GATED_NATIVE_SECOND") == 0 {
            rig.collect().await;
        }
    })
    .await
    .expect("successor output was not actually written");
    assert_eq!(probe.submits.load(std::sync::atomic::Ordering::SeqCst), 2);
    let frames = &rig.trace().frames;
    let first = frames
        .iter()
        .position(|frame| frame.to_string().contains("GATED_NATIVE_FIRST"))
        .unwrap();
    let second = frames
        .iter()
        .position(|frame| frame.to_string().contains("GATED_NATIVE_SECOND"))
        .unwrap();
    assert!(first < second);
    let closed = rig.call("session/close", json!({"sessionId":root})).await;
    assert!(closed.get("result").is_some(), "{closed}");
}

fn count_frames(frames: &[serde_json::Value], pred: impl Fn(&serde_json::Value) -> bool) -> usize {
    frames.iter().filter(|frame| pred(frame)).count()
}

async fn native_v1_holding_root(
    limits: acp::ServerLimits,
) -> (AcpTestRig, Arc<shell::SessionHandle>, String) {
    native_holding_root(ProtocolFlavor::V1, limits).await
}

async fn native_holding_root(
    flavor: ProtocolFlavor,
    limits: acp::ServerLimits,
) -> (AcpTestRig, Arc<shell::SessionHandle>, String) {
    holding_root(flavor, true, limits).await
}

async fn holding_root(
    flavor: ProtocolFlavor,
    native: bool,
    limits: acp::ServerLimits,
) -> (AcpTestRig, Arc<shell::SessionHandle>, String) {
    holding_root_with_writer(flavor, native, limits, None).await
}

async fn holding_root_with_writer(
    flavor: ProtocolFlavor,
    native: bool,
    limits: acp::ServerLimits,
    writer: Option<Arc<common::write_gate::FinalGate>>,
) -> (AcpTestRig, Arc<shell::SessionHandle>, String) {
    let home = tempfile::tempdir().unwrap();
    let root_started = Arc::new(tokio::sync::Notify::new());
    let root_release = Arc::new(tokio::sync::Notify::new());
    let child_started = Arc::new(tokio::sync::Notify::new());
    let child_release = Arc::new(tokio::sync::Notify::new());
    let st = root_started.clone();
    let rel = root_release.clone();
    let child_st = child_started.clone();
    let child_rel = child_release.clone();
    let count = std::sync::atomic::AtomicUsize::new(0);
    let factory = Arc::new(Factory {
        catalogs: Mutex::new(vec![]),
        handles: Mutex::new(vec![]),
        started: root_started.clone(),
        release: root_release.clone(),
        inner: acp::ShellSessionFactory::new(chat::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_subagents()
        .with_route(test_route())
        .with_sampler_factory(move || {
            let script = if count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                vec![sampler::ScriptedResponse::Gated {
                    started: st.clone(),
                    release: rel.clone(),
                    events: vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("ROOT ONLY", vec![]),
                    }],
                }]
            } else {
                vec![sampler::ScriptedResponse::Gated {
                    started: child_st.clone(),
                    release: child_rel.clone(),
                    events: vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("child-held", vec![]),
                    }],
                }]
            };
            sampler::scripted_handle(script).0
        }),
    });
    let mut rig =
        AcpTestRig::start_with_write_gate(flavor, limits, factory.clone(), home, "test", writer)
            .await;
    rig.set_client_capabilities(if native {
        json!({"subagents":{}})
    } else {
        json!({})
    });
    rig.initialize().await;
    let root = rig.open_session().await;
    let _prompt = rig
        .begin_call(
            "session/prompt",
            json!({"sessionId":root,"prompt":[{"type":"text","text":"parent"}]}),
        )
        .await;
    if tokio::time::timeout(std::time::Duration::from_secs(3), root_started.notified())
        .await
        .is_err()
    {
        rig.collect().await;
        panic!(
            "root sampler did not start; bytes={}, replies={:?}",
            rig.content_bytes(),
            rig.trace()
                .frames
                .iter()
                .filter(|frame| frame.get("error").is_some())
                .collect::<Vec<_>>()
        );
    }
    // Transfer the fixture's actual root reader to the caller. Keeping a
    // second inventory clone here would keep QueuePreviews paid after close.
    let handle = factory.handles.lock().unwrap().remove(0);
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while rig.outbox_queued_bytes() != 0 {
            let _ = rig.collect().await;
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("startup writes did not drain");
    let _ = (child_started, child_release, root_release);
    (rig, handle, root)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fix1_v1_live_child_body_survives_partial_notify() {
    let limits = acp::ServerLimits {
        outbound_items: 40,
        outbound_reserved_items: 32,
        ..acp::ServerLimits::default()
    };
    let (mut rig, handle, root) = native_v1_holding_root(limits).await;
    let control = handle.subagent_control().unwrap();
    let child = spawn_v2(
        &control,
        "child announced".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    let sender = handle.frozen_event_sender_for_test().unwrap();
    let (done, ack) = tokio::sync::oneshot::channel();
    sender
        .send(shell::SessionEvent::ForkBarrier {
            done: Arc::new(Mutex::new(Some(done))),
        })
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), ack)
        .await
        .expect("pump did not ack")
        .unwrap();
    let budget = protocol::ContentBudget::new(10000, 512 * 1024 * 1024);
    let row = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let (rows, _hold) =
                chat::ProjectionJournal::snapshot_reserved(&handle.session_path(), &budget)
                    .unwrap();
            if let Some(row) = rows.into_iter().rev().find(|row| {
                row.payload["acpChildAssociation"] == 1
                    && row.payload["agentId"] == child.agent_id
                    && row.payload["turnId"].is_string()
            }) {
                return row;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("child association with turn id");
    let source = protocol::DisplaySource {
        owner: protocol::ExecutionOwner {
            session_id: row.payload["nativeId"].as_str().unwrap().into(),
            executor_id: Some(row.payload["executorId"].as_str().unwrap().into()),
            turn_id: Some(row.payload["turnId"].as_str().unwrap().into()),
        },
        history_epoch: row.payload["historyEpoch"].as_u64().unwrap(),
    };
    let generation = row.payload["generation"].as_u64().unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while rig.outbox_queued_bytes() != 0 {
            let _ = rig.collect().await;
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("startup child writes did not drain");
    // Settle the actual child source and all notifications already admitted
    // before filling the outbox; keep the full-queue checkpoint below too.
    child_discard_checkpoint(&handle, &source, generation, &child.agent_id).await;
    pump_checkpoint(&handle).await;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while rig.outbox_queued_bytes() != 0 {
            let _ = rig.collect().await;
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("child source setup did not drain");
    let wire_id = row.payload["wireId"].as_str().unwrap().to_owned();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let _ = rig.collect().await;
            if rig.trace().frames.iter().any(|frame| {
                frame["method"] == "session/update"
                    && frame["params"]["update"]["sessionUpdate"] == "subagent_update"
                    && frame["params"]["update"]["sessionId"] == wire_id
                    && frame["params"]["update"]["state"]["state"] == "running"
            }) {
                break;
            }
        }
    })
    .await
    .expect("the actual client must receive the child's running update");
    rig.gate().pause();
    let mut seen = rig.gateway().control().snapshot().internal_queued_items;
    let mut probe = 0;
    loop {
        match rig.peer_notify(
            "session/update",
            json!({"sessionUpdate":"n5_probe","n":probe}),
        ) {
            Ok(_) => {}
            Err(_) => break,
        }
        probe += 1;
        assert!(
            probe <= 8,
            "data cap accepted more probes than the data budget, seen={seen}"
        );
        let waiting = seen;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while rig.gateway().control().snapshot().internal_queued_items <= waiting {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("probe {probe} did not queue, seen={waiting}"));
        seen = rig.gateway().control().snapshot().internal_queued_items;
    }
    assert!(probe > 0, "outbound data cap was not full, seen={seen}");
    assert!(
        rig.gateway()
            .lifecycle()
            .session(&root)
            .unwrap()
            .consumer_failure()
            .is_none(),
        "consumer failed before the no-output checkpoint, queued={}",
        rig.outbox_queued_bytes()
    );
    let marker = "N5_CHILD_BODY".repeat(8);
    let (checkpoint, receipt) = shell::SubagentWriteReceipt::channel();
    sender
        .send(shell::SessionEvent::SubagentTranscript {
            written: Some(checkpoint),
            source: Some(source.clone()),
            generation,
            agent_id: child.agent_id.clone(),
            correlation: test_correlation(&child.agent_id),
            event: Box::new(shell::SessionEvent::HistoryPosition {
                before_assistant_ordinal: 0,
            }),
        })
        .unwrap();
    let status = tokio::time::timeout(std::time::Duration::from_secs(3), receipt).await
        .unwrap_or_else(|error| panic!("child checkpoint timeout {error:?}, consumer={:?}, event={:?}, items={}, bytes={}, source={source:?}, generation={generation}",
            rig.gateway().lifecycle().session(&root).unwrap().consumer_failure(),
            rig.gateway().lifecycle().session(&root).unwrap().consumer_failure_event_for_test(),
            rig.gateway().control().snapshot().internal_queued_items, rig.outbox_queued_bytes()))
        .unwrap();
    assert_eq!(status, shell::SubagentWriteStatus::Discarded);
    let charged = rig.content_bytes();
    sender
        .send(shell::SessionEvent::SubagentTranscript {
            written: None,
            source: Some(source),
            generation,
            correlation: test_correlation(&child.agent_id),

            agent_id: child.agent_id.clone(),
            event: Box::new(shell::SessionEvent::TextDelta {
                text: marker.clone(),
            }),
        })
        .unwrap();
    let cell = rig.gateway().lifecycle().session(&root).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while handle.pending_event_content_bytes() < marker.len() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("child body was not queued");
    let started = std::time::Instant::now();
    loop {
        if cell.consumer_failure().is_some() {
            break;
        }
        if started.elapsed() > std::time::Duration::from_secs(5) {
            panic!(
                "live pump did not reject the child body items={} content={} charged={charged}",
                rig.gateway().control().snapshot().internal_queued_items,
                rig.content_bytes()
            );
        }
        tokio::task::yield_now().await;
    }
    let _ = rig.collect().await;
    assert_eq!(
        count_wire(&rig.trace().frames, &marker),
        0,
        "rejected child body reached the wire"
    );
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !cell.holds_unwritten_text_for_test(&marker).await {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the exact child event and its paid source token must remain owned while unwritten");
    assert!(
        rig.content_bytes() >= marker.len(),
        "unwritten child payload is still charged"
    );
    rig.gate().resume();
    cell.close().await.expect("retry close");
    let _ = rig.collect().await;
    assert_eq!(
        count_wire(&rig.trace().frames, &marker),
        1,
        "child body missing or duplicated after close"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fix1_v2_live_child_body_survives_partial_notify() {
    let limits = acp::ServerLimits {
        outbound_items: 40,
        outbound_reserved_items: 32,
        ..acp::ServerLimits::default()
    };
    let (mut rig, handle, root) = native_holding_root(ProtocolFlavor::V2, limits).await;
    let control = handle.subagent_control().unwrap();
    let child = spawn_v2(
        &control,
        "child announced".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    let sender = handle.frozen_event_sender_for_test().unwrap();
    let (done, ack) = tokio::sync::oneshot::channel();
    sender
        .send(shell::SessionEvent::ForkBarrier {
            done: Arc::new(Mutex::new(Some(done))),
        })
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), ack)
        .await
        .expect("pump did not ack")
        .unwrap();
    let budget = protocol::ContentBudget::new(10000, 512 * 1024 * 1024);
    let row = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let (rows, _hold) =
                chat::ProjectionJournal::snapshot_reserved(&handle.session_path(), &budget)
                    .unwrap();
            if let Some(row) = rows.into_iter().rev().find(|row| {
                row.payload["acpChildAssociation"] == 1
                    && row.payload["agentId"] == child.agent_id
                    && row.payload["turnId"].is_string()
            }) {
                return row;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("child association with turn id");
    let source = protocol::DisplaySource {
        owner: protocol::ExecutionOwner {
            session_id: row.payload["nativeId"].as_str().unwrap().into(),
            executor_id: Some(row.payload["executorId"].as_str().unwrap().into()),
            turn_id: Some(row.payload["turnId"].as_str().unwrap().into()),
        },
        history_epoch: row.payload["historyEpoch"].as_u64().unwrap(),
    };
    let generation = row.payload["generation"].as_u64().unwrap();
    let wire_id = row.payload["wireId"].as_str().unwrap().to_owned();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let _ = rig.collect().await;
            if rig.trace().frames.iter().any(|frame| {
                frame["method"] == "session/update"
                    && frame["params"]["update"]["sessionUpdate"] == "subagent_update"
                    && frame["params"]["update"]["sessionId"] == wire_id
                    && frame["params"]["update"]["state"]["state"] == "running"
            }) {
                break;
            }
        }
    })
    .await
    .expect("the actual client must receive the child's running update");
    child_discard_checkpoint(&handle, &source, generation, &child.agent_id).await;
    pump_checkpoint(&handle).await;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while rig.outbox_queued_bytes() != 0 {
            let _ = rig.collect().await;
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("startup child writes did not drain");
    rig.gate().pause();
    let mut seen = rig.gateway().control().snapshot().internal_queued_items;
    let mut probe = 0;
    loop {
        match rig.peer_notify(
            "session/update",
            json!({"sessionUpdate":"n7_probe","n":probe}),
        ) {
            Ok(_) => {}
            Err(_) => break,
        }
        probe += 1;
        assert!(
            probe <= 8,
            "data cap accepted more probes than the data budget, seen={seen}"
        );
        let waiting = seen;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while rig.gateway().control().snapshot().internal_queued_items <= waiting {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("probe {probe} did not queue, seen={waiting}"));
        seen = rig.gateway().control().snapshot().internal_queued_items;
    }
    assert!(probe > 0, "outbound data cap was not full, seen={seen}");
    let marker = "N7_CHILD_BODY".repeat(8);
    let charged = rig.content_bytes();
    sender
        .send(shell::SessionEvent::SubagentTranscript {
            written: None,
            source: Some(source),
            generation,
            correlation: test_correlation(&child.agent_id),

            agent_id: child.agent_id.clone(),
            event: Box::new(shell::SessionEvent::TextDelta {
                text: marker.clone(),
            }),
        })
        .unwrap();
    let cell = rig.gateway().lifecycle().session(&root).unwrap();
    let started = std::time::Instant::now();
    loop {
        if cell.consumer_failure().is_some() {
            break;
        }
        if started.elapsed() > std::time::Duration::from_secs(5) {
            panic!(
                "v2 pump did not reject the child body items={} content={} charged={charged}",
                rig.gateway().control().snapshot().internal_queued_items,
                rig.content_bytes()
            );
        }
        tokio::task::yield_now().await;
    }
    let _ = rig.collect().await;
    assert_eq!(
        count_wire(&rig.trace().frames, &marker),
        0,
        "rejected child body reached the wire"
    );
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !cell.holds_unwritten_text_for_test(&marker).await {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the exact v2 child event and its paid source token must remain owned while unwritten");
    assert!(
        rig.content_bytes() >= marker.len(),
        "unwritten child payload is still charged"
    );
    rig.gate().resume();
    cell.close().await.expect("retry close");
    let _ = rig.collect().await;
    assert_eq!(
        count_wire(&rig.trace().frames, &marker),
        1,
        "child body missing or duplicated after close"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fix1_v1_child_journal_close_keeps_unflushed_row() {
    let (mut rig, handle, root) = native_v1_holding_root(acp::ServerLimits::default()).await;
    let control = handle.subagent_control().unwrap();
    let child = spawn_v2(
        &control,
        "child journal".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    let sender = handle.frozen_event_sender_for_test().unwrap();
    let (done, ack) = tokio::sync::oneshot::channel();
    sender
        .send(shell::SessionEvent::ForkBarrier {
            done: Arc::new(Mutex::new(Some(done))),
        })
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), ack)
        .await
        .expect("pump did not ack")
        .unwrap();
    let budget = protocol::ContentBudget::new(10000, 512 * 1024 * 1024);
    let row = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let (rows, _hold) =
                chat::ProjectionJournal::snapshot_reserved(&handle.session_path(), &budget)
                    .unwrap();
            if let Some(row) = rows.into_iter().rev().find(|row| {
                row.payload["acpChildAssociation"] == 1
                    && row.payload["agentId"] == child.agent_id
                    && row.payload["turnId"].is_string()
            }) {
                return row;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("child association with turn id");
    let source = protocol::DisplaySource {
        owner: protocol::ExecutionOwner {
            session_id: row.payload["nativeId"].as_str().unwrap().into(),
            executor_id: Some(row.payload["executorId"].as_str().unwrap().into()),
            turn_id: Some(row.payload["turnId"].as_str().unwrap().into()),
        },
        history_epoch: row.payload["historyEpoch"].as_u64().unwrap(),
    };
    let generation = row.payload["generation"].as_u64().unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while rig.outbox_queued_bytes() != 0 {
            let _ = rig.collect().await;
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("startup child writes did not drain");
    let marker = "N6_CHILD_JOURNAL";
    acp::fail_journal_appends_with_text(&handle.session_path(), marker.into(), 64);
    let (receipt, mut receipt_rx) = shell::SubagentWriteReceipt::channel();
    sender
        .send(shell::SessionEvent::SubagentTranscript {
            written: Some(receipt),
            source: Some(source),
            generation,
            correlation: test_correlation(&child.agent_id),

            agent_id: child.agent_id.clone(),
            event: Box::new(shell::SessionEvent::TextDelta {
                text: marker.into(),
            }),
        })
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let _ = rig.collect().await;
            if count_wire(&rig.trace().frames, marker) >= 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|error| panic!(
        "child chunk did not reach the wire: {error:?}, consumer={:?}, receipt={:?}, journal={}, wire={}, queued={}",
        rig.gateway().lifecycle().session(&root).unwrap().consumer_failure(),
        receipt_rx.try_recv(), count_journal(&handle.session_path(), marker),
        count_wire(&rig.trace().frames, marker), rig.outbox_queued_bytes()
    ));
    let live = count_wire(&rig.trace().frames, marker);
    assert_eq!(live, 1, "child chunk was notified more than once");
    assert_eq!(
        count_journal(&handle.session_path(), marker),
        0,
        "stuck journal append still wrote a row"
    );
    let cell = rig.gateway().lifecycle().session(&root).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while cell.consumer_failure().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("child journal append failure must stop the consumer before close");
    assert!(
        matches!(
            receipt_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ),
        "child receipt cannot finish before journal commit"
    );
    let closed = cell.close().await;
    assert!(
        closed.is_err(),
        "close returned Ok after a stuck child journal append (journal={}, wire={live})",
        count_journal(&handle.session_path(), marker)
    );
    acp::fail_journal_appends_with_text(&handle.session_path(), marker.into(), 0);
    cell.close().await.expect("journal flush close");
    assert_eq!(
        receipt_rx.await.unwrap(),
        shell::SubagentWriteStatus::Written,
        "close must complete the child's own exact receipt"
    );
    assert_eq!(
        count_journal(&handle.session_path(), marker),
        1,
        "flushed child row missing or duplicated"
    );
    assert_eq!(
        count_wire(&rig.trace().frames, marker),
        1,
        "journal flush notified the child chunk again"
    );
    let cwd = rig.cwd().display().to_string();
    let before = rig.trace().frames.len();
    let loaded = rig
        .call(
            "session/load",
            json!({"sessionId":root,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    assert!(loaded.get("result").is_some(), "{loaded}");
    let _ = rig.collect().await;
    assert_eq!(
        count_wire(&rig.trace().frames[before..], marker),
        1,
        "replay did not show the flushed child chunk once"
    );
}

async fn child_turn_source(
    handle: &shell::SessionHandle,
    agent_id: &str,
) -> (protocol::DisplaySource, u64, String) {
    let budget = protocol::ContentBudget::new(10000, 512 * 1024 * 1024);
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let (rows, _hold) =
                chat::ProjectionJournal::snapshot_reserved(&handle.session_path(), &budget)
                    .unwrap();
            if let Some(row) = rows
                .into_iter()
                .rev()
                .find(|r| r.payload["agentId"] == agent_id && r.payload["turnId"].is_string())
            {
                return (
                    protocol::DisplaySource {
                        owner: protocol::ExecutionOwner {
                            session_id: row.payload["nativeId"].as_str().unwrap().into(),
                            executor_id: Some(row.payload["executorId"].as_str().unwrap().into()),
                            turn_id: Some(row.payload["turnId"].as_str().unwrap().into()),
                        },
                        history_epoch: row.payload["historyEpoch"].as_u64().unwrap(),
                    },
                    row.payload["generation"].as_u64().unwrap(),
                    row.payload["wireId"].as_str().unwrap().into(),
                );
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("child turn association")
}

async fn child_discard_checkpoint(
    handle: &shell::SessionHandle,
    source: &protocol::DisplaySource,
    generation: u64,
    agent_id: &str,
) {
    let (receipt, rx) = shell::SubagentWriteReceipt::channel();
    handle
        .frozen_event_sender_for_test()
        .unwrap()
        .send(shell::SessionEvent::SubagentTranscript {
            written: Some(receipt),
            source: Some(source.clone()),
            generation,
            agent_id: agent_id.into(),
            correlation: test_correlation(agent_id),
            event: Box::new(shell::SessionEvent::HistoryPosition {
                before_assistant_ordinal: 0,
            }),
        })
        .unwrap();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(3), rx)
            .await
            .expect("actual child journal/receipt checkpoint")
            .unwrap(),
        shell::SubagentWriteStatus::Discarded
    );
}

async fn settle_live_native_child(
    rig: &mut AcpTestRig,
    handle: &shell::SessionHandle,
    source: &protocol::DisplaySource,
    generation: u64,
    agent_id: &str,
    wire_id: &str,
) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let _ = rig.collect().await;
            if rig.trace().frames.iter().any(|frame| {
                frame["method"] == "session/update"
                    && frame["params"]["update"]["sessionUpdate"] == "subagent_update"
                    && frame["params"]["update"]["sessionId"] == wire_id
                    && frame["params"]["update"]["state"]["state"] == "running"
            }) {
                break;
            }
        }
    })
    .await
    .expect("the actual client must receive the child's running update");
    child_discard_checkpoint(handle, source, generation, agent_id).await;
    pump_checkpoint(handle).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while rig.outbox_queued_bytes() != 0 {
            let _ = rig.collect().await;
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the actual child setup must drain before pausing the writer");
}

async fn pump_checkpoint(handle: &shell::SessionHandle) {
    let (tx, rx) = tokio::sync::oneshot::channel();
    handle
        .frozen_event_sender_for_test()
        .unwrap()
        .send(shell::SessionEvent::ForkBarrier {
            done: Arc::new(Mutex::new(Some(tx))),
        })
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), rx)
        .await
        .expect("pump checkpoint")
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task3b_start_association_and_body_retry_exact_envelope() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        for native in [true, false] {
            if flavor == ProtocolFlavor::V2 && !native {
                continue;
            }
            for association_fault in [true, false] {
                // Generic PromptStarted deliberately has no public input body.
                if !native && !association_fault {
                    continue;
                }
                let (mut rig, handle, root) =
                    holding_root(flavor, native, acp::ServerLimits::default()).await;
                let child = spawn_v2(
                    &handle.subagent_control().unwrap(),
                    "txn child".into(),
                    &tokio_util::sync::CancellationToken::new(),
                )
                .await
                .unwrap();
                let (mut source, generation, _) = child_turn_source(&handle, &child.agent_id).await;
                pump_checkpoint(&handle).await;
                source.owner.turn_id = Some("task3b-next".into());
                if association_fault {
                    acp::fail_next_journal_appends(&handle.session_path(), 100);
                } else {
                    acp::script_child_notify_faults(&handle.session_path(), vec![true; 100]);
                }
                let sender = handle.frozen_event_sender_for_test().unwrap();
                let make_event = || shell::SessionEvent::SubagentTranscript {
                    written: None,
                    source: Some(source.clone()),
                    generation: generation + 1,
                    agent_id: child.agent_id.clone(),
                    correlation: test_correlation(&child.agent_id),
                    event: Box::new(shell::SessionEvent::PromptStarted {
                        prompt_id: "task3b-next".into(),
                        text: "TASK3B_INPUT".into(),
                        skill_name: None,
                    }),
                };
                let (receipt, mut received) = shell::SubagentWriteReceipt::channel();
                let mut event = make_event();
                if let shell::SessionEvent::SubagentTranscript { written, .. } = &mut event {
                    *written = Some(receipt);
                }
                sender.send(event).unwrap();
                let cell = rig.gateway().lifecycle().session(&root).unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(3), async {
                    while cell.consumer_failure().is_none() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("start failure reached consumer");
                assert!(matches!(
                    received.try_recv(),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                ));
                let (duplicate, duplicate_rx) = shell::SubagentWriteReceipt::channel();
                let mut old = make_event();
                if let shell::SessionEvent::SubagentTranscript { written, .. } = &mut old {
                    *written = Some(duplicate);
                }
                sender.send(old).unwrap();
                acp::fail_next_journal_appends(&handle.session_path(), 0);
                acp::script_child_notify_faults(&handle.session_path(), Vec::new());
                cell.close().await.unwrap();
                let expected = if native {
                    shell::SubagentWriteStatus::Written
                } else {
                    shell::SubagentWriteStatus::Discarded
                };
                assert_eq!(received.await.unwrap(), expected);
                assert_eq!(
                    duplicate_rx.await.unwrap(),
                    shell::SubagentWriteStatus::Discarded
                );
                rig.collect().await;
                assert_eq!(
                    count_wire(&rig.trace().frames, "TASK3B_INPUT"),
                    usize::from(native)
                );
                let budget = protocol::ContentBudget::new(10000, 512 * 1024 * 1024);
                let (rows, _hold) =
                    chat::ProjectionJournal::snapshot_reserved(&handle.session_path(), &budget)
                        .unwrap();
                assert_eq!(
                    rows.iter()
                        .filter(|r| r.payload["acpChildAssociation"] == 1
                            && r.payload["turnId"] == "task3b-next")
                        .count(),
                    1
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task3b_generic_completion_retry_closes_cursor_and_discards_new_token_replay() {
    for flavor in [ProtocolFlavor::V1] {
        let (mut rig, handle, root) =
            holding_root(flavor, false, acp::ServerLimits::default()).await;
        let child = spawn_v2(
            &handle.subagent_control().unwrap(),
            "completion".into(),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        let (source, generation, wire) = child_turn_source(&handle, &child.agent_id).await;
        pump_checkpoint(&handle).await;
        acp::script_child_notify_faults(&handle.session_path(), vec![true; 100]);
        let make = |receipt| shell::SessionEvent::SubagentTranscript {
            written: Some(receipt),
            source: Some(source.clone()),
            generation,
            agent_id: child.agent_id.clone(),
            correlation: test_correlation(&child.agent_id),
            event: Box::new(shell::SessionEvent::TurnEnded {
                report: None,
                prompt_id: source.owner.turn_id.clone().unwrap(),
                outcome: shell::TurnOutcome::Completed {
                    final_text: String::new(),
                },
            }),
        };
        let sender = handle.frozen_event_sender_for_test().unwrap();
        let (receipt, mut rx) = shell::SubagentWriteReceipt::channel();
        sender.send(make(receipt)).unwrap();
        let cell = rig.gateway().lifecycle().session(&root).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while cell.consumer_failure().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        let (duplicate, duplicate_rx) = shell::SubagentWriteReceipt::channel();
        sender.send(make(duplicate)).unwrap();
        acp::script_child_notify_faults(&handle.session_path(), Vec::new());
        cell.close().await.unwrap();
        assert_eq!(rx.await.unwrap(), shell::SubagentWriteStatus::Written);
        assert_eq!(
            duplicate_rx.await.unwrap(),
            shell::SubagentWriteStatus::Discarded
        );
        rig.collect().await;
        assert_eq!(
            count_frames(&rig.trace().frames, |f| f["params"]["update"]["toolCallId"]
                == wire
                && f["params"]["update"]["status"] == "completed"),
            1
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task3b_stateful_multi_update_keeps_terminal_snapshot_suffix_and_receipt() {
    let (mut rig, handle, root) =
        native_holding_root(ProtocolFlavor::V2, acp::ServerLimits::default()).await;
    let child = spawn_v2(
        &handle.subagent_control().unwrap(),
        "terminal".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    let (source, generation, wire) = child_turn_source(&handle, &child.agent_id).await;
    pump_checkpoint(&handle).await;
    acp::script_child_notify_faults(&handle.session_path(), vec![false, true]);
    let (receipt, mut rx) = shell::SubagentWriteReceipt::channel();
    handle
        .frozen_event_sender_for_test()
        .unwrap()
        .send(shell::SessionEvent::SubagentTranscript {
            written: Some(receipt),
            source: Some(source),
            generation,
            correlation: test_correlation(&child.agent_id),

            agent_id: child.agent_id.clone(),
            event: Box::new(shell::SessionEvent::ToolOutputBytes {
                call_id: "task3b-terminal".into(),
                name: "bash".into(),
                text: "terminal-suffix�".into(),
                bytes: b"terminal-suffix\xff".to_vec(),
            }),
        })
        .unwrap();
    let cell = rig.gateway().lifecycle().session(&root).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while cell.consumer_failure().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    cell.close().await.unwrap();
    assert_eq!(rx.await.unwrap(), shell::SubagentWriteStatus::Written);
    rig.collect().await;
    let updates = rig
        .trace()
        .frames
        .iter()
        .filter(|f| f["params"]["sessionId"] == wire)
        .map(|f| f["params"]["update"].clone())
        .filter(|u| {
            u["terminalId"]
                .as_str()
                .is_some_and(|s| s.contains("task3b-terminal"))
                || u["toolCallId"] == "task3b-terminal"
        })
        .collect::<Vec<_>>();
    assert_eq!(
        updates.len(),
        3,
        "stateful retry must keep exactly the original prefix and suffix: {updates:?}"
    );
    assert_eq!(updates[0]["sessionUpdate"], "terminal_output_chunk");
    assert_eq!(updates[1]["sessionUpdate"], "terminal_update");
    assert_eq!(updates[2]["sessionUpdate"], "tool_call_content_chunk");
    assert_eq!(updates[0]["terminalId"], updates[1]["terminalId"]);
    assert_eq!(updates[0]["data"], "dGVybWluYWwtc3VmZml4/w==");
    assert_eq!(updates[1]["output"]["data"], "dGVybWluYWwtc3VmZml4/w==");
    assert_eq!(updates[2]["content"]["content"]["text"], "terminal-suffix�");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task3b_child_terminal_old_snapshot_survives_partial_send_retry() {
    use base64::Engine;
    let (mut rig, handle, root) =
        native_holding_root(ProtocolFlavor::V2, acp::ServerLimits::default()).await;
    let child = spawn_v2(
        &handle.subagent_control().unwrap(),
        "terminal old snapshot".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    let (source, generation, wire) = child_turn_source(&handle, &child.agent_id).await;
    pump_checkpoint(&handle).await;
    let (first_receipt, first_rx) = shell::SubagentWriteReceipt::channel();
    handle
        .frozen_event_sender_for_test()
        .unwrap()
        .send(shell::SessionEvent::SubagentTranscript {
            written: Some(first_receipt),
            source: Some(source.clone()),
            generation,
            agent_id: child.agent_id.clone(),
            correlation: test_correlation(&child.agent_id),
            event: Box::new(shell::SessionEvent::ToolOutputBytes {
                call_id: "task3b-old-snapshot".into(),
                name: "bash".into(),
                text: "�".repeat(8192),
                bytes: vec![0xff; 8192],
            }),
        })
        .unwrap();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(3), first_rx)
            .await
            .unwrap()
            .unwrap(),
        shell::SubagentWriteStatus::Written
    );
    pump_checkpoint(&handle).await;
    acp::script_child_notify_faults(&handle.session_path(), vec![false, true]);
    let (receipt, mut rx) = shell::SubagentWriteReceipt::channel();
    handle
        .frozen_event_sender_for_test()
        .unwrap()
        .send(shell::SessionEvent::SubagentTranscript {
            written: Some(receipt),
            source: Some(source),
            generation,
            correlation: test_correlation(&child.agent_id),

            agent_id: child.agent_id.clone(),
            event: Box::new(shell::SessionEvent::ToolOutputBytes {
                call_id: "task3b-old-snapshot".into(),
                name: "bash".into(),
                text: "suffix".into(),
                bytes: b"suffix".to_vec(),
            }),
        })
        .unwrap();
    let cell = rig.gateway().lifecycle().session(&root).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while cell.consumer_failure().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    cell.close().await.unwrap();
    assert_eq!(rx.await.unwrap(), shell::SubagentWriteStatus::Written);
    rig.collect().await;
    let updates = rig
        .trace()
        .frames
        .iter()
        .filter(|frame| frame["params"]["sessionId"] == wire)
        .map(|frame| &frame["params"]["update"])
        .filter(|update| {
            update["terminalId"]
                .as_str()
                .is_some_and(|id| id.contains("task3b-old-snapshot"))
                || update["toolCallId"] == "task3b-old-snapshot"
        })
        .collect::<Vec<_>>();
    assert_eq!(
        updates.len(),
        6,
        "both three-frame updates appear exactly once"
    );
    let first_snapshot = base64::engine::general_purpose::STANDARD
        .decode(updates[1]["output"]["data"].as_str().unwrap())
        .unwrap();
    let last_chunk = base64::engine::general_purpose::STANDARD
        .decode(updates[3]["data"].as_str().unwrap())
        .unwrap();
    let last_snapshot = base64::engine::general_purpose::STANDARD
        .decode(updates[4]["output"]["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(first_snapshot, vec![0xff; 8192]);
    assert_eq!(last_chunk, b"suffix");
    assert_eq!(
        last_snapshot,
        [first_snapshot.as_slice(), b"suffix"].concat()
    );
    assert_eq!(updates[5]["content"]["content"]["text"], "suffix");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task3b_child_translator_retains_terminal_bytes_in_shared_budget() {
    let (mut rig, handle, root) =
        native_holding_root(ProtocolFlavor::V2, acp::ServerLimits::default()).await;
    let child = spawn_v2(
        &handle.subagent_control().unwrap(),
        "terminal budget".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    let (source, generation, wire_id) = child_turn_source(&handle, &child.agent_id).await;
    settle_live_native_child(
        &mut rig,
        &handle,
        &source,
        generation,
        &child.agent_id,
        &wire_id,
    )
    .await;
    let before = rig.content_bytes();
    for _ in 0..8 {
        let (receipt, rx) = shell::SubagentWriteReceipt::channel();
        handle
            .frozen_event_sender_for_test()
            .unwrap()
            .send(shell::SessionEvent::SubagentTranscript {
                written: Some(receipt),
                source: Some(source.clone()),
                generation,
                agent_id: child.agent_id.clone(),
                correlation: test_correlation(&child.agent_id),
                event: Box::new(shell::SessionEvent::ToolOutputBytes {
                    call_id: "budget-terminal".into(),
                    name: "bash".into(),
                    text: "�".repeat(4096),
                    bytes: vec![0xff; 4096],
                }),
            })
            .unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(3), rx)
                .await
                .unwrap()
                .unwrap(),
            shell::SubagentWriteStatus::Written
        );
        pump_checkpoint(&handle).await;
        rig.collect().await;
    }
    assert!(rig.content_bytes() >= before + 65536,
        "translator owns both terminal log and chunks after source Written: before={before}, after={}", rig.content_bytes());
    rig.gateway()
        .lifecycle()
        .session(&root)
        .unwrap()
        .close()
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task3b_actual_writer_failure_settles_child_even_when_journal_close_fails() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let writer = Arc::new(common::write_gate::FinalGate {
        text: None,
        update: None,
        idle: false,
        blocked: AtomicBool::new(false),
        failed: AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        waker: futures::task::AtomicWaker::new(),
    });
    let (rig, handle, root) = holding_root_with_writer(
        ProtocolFlavor::V2,
        true,
        acp::ServerLimits::default(),
        Some(writer.clone()),
    )
    .await;
    let child = spawn_v2(
        &handle.subagent_control().unwrap(),
        "writer failure".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    let (source, generation, _) = child_turn_source(&handle, &child.agent_id).await;
    pump_checkpoint(&handle).await;
    acp::fail_next_journal_appends(&handle.session_path(), 100);
    writer.failed.store(true, Ordering::SeqCst);
    let (receipt, mut rx) = shell::SubagentWriteReceipt::channel();
    handle
        .frozen_event_sender_for_test()
        .unwrap()
        .send(shell::SessionEvent::SubagentTranscript {
            written: Some(receipt),
            source: Some(source),
            generation,
            correlation: test_correlation(&child.agent_id),

            agent_id: child.agent_id.clone(),
            event: Box::new(shell::SessionEvent::TextDelta {
                text: "NEVER_WRITTEN".into(),
            }),
        })
        .unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        rig.outbox().control().wait_termination(),
    )
    .await
    .unwrap();
    assert_eq!(
        rig.outbox().control().termination(),
        Some(agent_client_protocol::TransportTermination::Failed)
    );
    let cell = rig.gateway().lifecycle().session(&root).unwrap();
    assert!(
        cell.close().await.is_err(),
        "persistent journal fault remains visible"
    );
    assert_eq!(
        rx.try_recv(),
        Ok(shell::SubagentWriteStatus::Discarded),
        "actual failed transport must settle the child's own receipt despite journal failure"
    );
    acp::fail_next_journal_appends(&handle.session_path(), 0);
    cell.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task3b_retains_large_committed_source_metadata_until_child_retirement() {
    let (mut rig, handle, root) =
        native_holding_root(ProtocolFlavor::V1, acp::ServerLimits::default()).await;
    let child = spawn_v2(
        &handle.subagent_control().unwrap(),
        "metadata".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    let (mut source, generation, _) = child_turn_source(&handle, &child.agent_id).await;
    child_discard_checkpoint(&handle, &source, generation, &child.agent_id).await;
    pump_checkpoint(&handle).await;
    rig.collect().await;
    let before = rig.content_bytes();
    let turn = "long-turn-".repeat(8192);
    source.owner.turn_id = Some(turn.clone());
    let (receipt, rx) = shell::SubagentWriteReceipt::channel();
    handle
        .frozen_event_sender_for_test()
        .unwrap()
        .send(shell::SessionEvent::SubagentTranscript {
            written: Some(receipt),
            source: Some(source.clone()),
            generation: generation + 1,
            agent_id: child.agent_id.clone(),
            correlation: test_correlation(&child.agent_id),
            event: Box::new(shell::SessionEvent::PromptStarted {
                prompt_id: turn.clone(),
                text: "metadata-body".into(),
                skill_name: None,
            }),
        })
        .unwrap();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(5), rx)
            .await
            .unwrap()
            .unwrap(),
        shell::SubagentWriteStatus::Written
    );
    child_discard_checkpoint(&handle, &source, generation + 1, &child.agent_id).await;
    pump_checkpoint(&handle).await;
    rig.collect().await;
    assert!(rig.content_bytes() >= before + 2 * turn.len(), "committed source and turn remain allocated after transaction retirement: before={before}, after={}", rig.content_bytes());
    rig.gateway()
        .lifecycle()
        .session(&root)
        .unwrap()
        .close()
        .await
        .unwrap();
    rig.collect().await;
    assert_eq!(rig.content_bytes(), rig.writer_idle_bytes());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task3b_first_announcement_rejection_recovers_same_envelope() {
    for (flavor, native) in [
        (ProtocolFlavor::V1, false),
        (ProtocolFlavor::V1, true),
        (ProtocolFlavor::V2, true),
    ] {
        let (mut rig, handle, root) =
            holding_root(flavor, native, acp::ServerLimits::default()).await;
        let rejected = acp::script_child_notify_faults(&handle.session_path(), vec![true]);
        let _child = spawn_v2(
            &handle.subagent_control().unwrap(),
            "FIRST_ANNOUNCEMENT".into(),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        let cell = rig.gateway().lifecycle().session(&root).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while cell.consumer_failure().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        rig.collect().await;
        // The failure pump may retry immediately, before close starts. If it
        // already wrote the original announcement, it must be that exact
        // rejected envelope and it may appear only once.
        let before_close = rejected.lock().unwrap().clone();
        assert_eq!(
            before_close.len(),
            1,
            "the scripted first notification must be rejected"
        );
        let early = rig
            .trace()
            .frames
            .iter()
            .filter(|frame| frame["params"]["update"] == before_close[0])
            .count();
        assert!(
            early <= 1,
            "the exact rejected announcement cannot be duplicated before close"
        );
        cell.close().await.unwrap();
        rig.collect().await;
        let expected = rejected.lock().unwrap();
        assert_eq!(
            expected.len(),
            1,
            "exactly the scripted first announcement was rejected"
        );
        let expected = &expected[0];
        assert_eq!(
            expected["sessionUpdate"],
            if native {
                "subagent_update"
            } else {
                "tool_call"
            }
        );
        assert!(expected[if native { "sessionId" } else { "toolCallId" }]
            .as_str()
            .is_some_and(|id| !id.is_empty()));
        let recovered = rig
            .trace()
            .frames
            .iter()
            .filter(|frame| &frame["params"]["update"] == expected)
            .count();
        assert_eq!(recovered, 1, "recover the exact accepted immutable announcement once, flavor={flavor:?} native={native}");
        let budget = protocol::ContentBudget::new(10000, 512 * 1024 * 1024);
        let (rows, _hold) =
            chat::ProjectionJournal::snapshot_reserved(&handle.session_path(), &budget).unwrap();
        assert_eq!(
            rows.iter()
                .filter(|r| r.payload["acpChild"] == 1 && &r.payload["update"] == expected)
                .count(),
            recovered
        );
        assert_eq!(rig.content_bytes(), rig.writer_idle_bytes());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task3b_nested_receipts_follow_exact_prefix_and_suffix() {
    use std::sync::atomic::{AtomicBool, Ordering};
    for (flavor, native, failed) in [
        (ProtocolFlavor::V1, false, false),
        (ProtocolFlavor::V1, true, false),
        (ProtocolFlavor::V2, true, false),
        (ProtocolFlavor::V2, true, true),
    ] {
        let writer = Arc::new(common::write_gate::FinalGate {
            text: None,
            update: Some("terminal_update"),
            idle: false,
            blocked: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            entered: tokio::sync::Notify::new(),
            waker: futures::task::AtomicWaker::new(),
        });
        let (mut rig, handle, root) = holding_root_with_writer(
            flavor,
            native,
            acp::ServerLimits::default(),
            Some(writer.clone()),
        )
        .await;
        let control = handle.subagent_control().unwrap();
        let parent = spawn_v2(
            &control,
            "nested parent".into(),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        let (parent_source, parent_generation, parent_wire) =
            child_turn_source(&handle, &parent.agent_id).await;
        let tree = control.associations(None).await.unwrap();
        let parent_path = tree
            .entries
            .iter()
            .find(|a| a.agent_id == parent.agent_id)
            .unwrap()
            .history_path
            .clone()
            .unwrap();
        let mut record: serde_json::Value = serde_json::from_slice(
            &std::fs::read(
                parent_path
                    .parent()
                    .unwrap()
                    .join(format!("{}.meta.json", parent.agent_id)),
            )
            .unwrap(),
        )
        .unwrap();
        let store = shell::SubagentStore::open(&parent_path).unwrap();
        let (native_id, path) = chat::create_session_file(store.directory()).unwrap();
        let chat = chat::ChatStateHandle::spawn(path.clone(), "nested history".into())
            .await
            .unwrap();
        chat.push_user_message("nested input".into()).await.unwrap();
        chat.shutdown_history().await.unwrap();
        let leaf_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string();
        record["session_id"] = json!(leaf_id);
        record["parent_session_id"] = json!(parent_source.owner.session_id);
        record["canonical_path"] = json!("/root/nested/leaf");
        record["task_name"] = json!("leaf");
        record["history_only"] = json!(true);
        record["resumable"] = json!(false);
        record["snapshot"]["session_id"] = json!(leaf_id);
        record["snapshot"]["parent_session_id"] = json!(parent_source.owner.session_id);
        record["snapshot"]["canonical_path"] = json!("/root/nested/leaf");
        record["snapshot"]["task_name"] = json!("leaf");
        record["snapshot"]["session_path"] = json!(path);
        record["snapshot"]["task_line"] = json!("nested leaf");
        record["snapshot"]["resident"] = json!(false);
        record["snapshot"]["resumable"] = json!(false);
        std::fs::write(
            store.directory().join(format!("{leaf_id}.meta.json")),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        let source = protocol::DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: native_id.clone(),
                executor_id: Some(native_id),
                turn_id: Some("nested-turn".into()),
            },
            history_epoch: 0,
        };
        let generation = 10000;
        let (started, started_rx) = shell::SubagentWriteReceipt::channel();
        handle
            .frozen_event_sender_for_test()
            .unwrap()
            .send(shell::SessionEvent::SubagentTranscript {
                written: Some(started),
                source: Some(parent_source.clone()),
                generation: parent_generation,
                agent_id: parent.agent_id.clone(),
                correlation: test_correlation(&parent.agent_id),
                event: Box::new(shell::SessionEvent::SubagentTranscript {
                    written: None,
                    source: Some(source.clone()),
                    generation,
                    agent_id: leaf_id.clone(),
                    correlation: test_correlation(&leaf_id),
                    event: Box::new(shell::SessionEvent::PromptStarted {
                        prompt_id: "nested-turn".into(),
                        text: "nested input".into(),
                        skill_name: None,
                    }),
                }),
            })
            .unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), started_rx)
                .await
                .unwrap()
                .unwrap(),
            shell::SubagentWriteStatus::Written
        );
        let (_, _, wire) = child_turn_source(&handle, &leaf_id).await;
        pump_checkpoint(&handle).await;
        rig.collect().await;
        let parent_declared = rig
            .trace()
            .frames
            .iter()
            .position(|f| {
                f["params"]["update"][if native { "sessionId" } else { "toolCallId" }]
                    == parent_wire
            })
            .unwrap();
        let leaf_declared = rig
            .trace()
            .frames
            .iter()
            .position(|f| {
                f["params"]["update"][if native { "sessionId" } else { "toolCallId" }] == wire
            })
            .unwrap();
        assert!(
            parent_declared < leaf_declared,
            "parent declaration precedes nested declaration"
        );
        if failed {
            writer.blocked.store(true, Ordering::SeqCst);
        } else {
            acp::script_child_notify_faults(
                &handle.session_path(),
                if flavor == ProtocolFlavor::V2 {
                    vec![false, true]
                } else {
                    vec![true; 100]
                },
            );
        }
        let (outer, mut outer_rx) = shell::SubagentWriteReceipt::channel();
        let (inner, mut inner_rx) = shell::SubagentWriteReceipt::channel();
        handle
            .frozen_event_sender_for_test()
            .unwrap()
            .send(shell::SessionEvent::SubagentTranscript {
                written: Some(outer),
                source: Some(parent_source),
                generation: parent_generation,
                correlation: test_correlation(&parent.agent_id),
                agent_id: parent.agent_id,
                event: Box::new(shell::SessionEvent::SubagentTranscript {
                    written: Some(inner),
                    source: Some(source),
                    generation,
                    correlation: test_correlation(&leaf_id),
                    agent_id: leaf_id,
                    event: Box::new(if flavor == ProtocolFlavor::V2 {
                        shell::SessionEvent::ToolOutputDelta {
                            call_id: "nested-terminal".into(),
                            name: "bash".into(),
                            text: "NESTED_SUFFIX".into(),
                        }
                    } else {
                        shell::SessionEvent::TextDelta {
                            text: "NESTED_SUFFIX".into(),
                        }
                    }),
                }),
            })
            .unwrap();
        let cell = rig.gateway().lifecycle().session(&root).unwrap();
        if failed {
            tokio::time::timeout(std::time::Duration::from_secs(5), writer.entered.notified())
                .await
                .unwrap();
            rig.collect().await;
            assert!(
                rig.trace()
                    .frames
                    .iter()
                    .any(
                        |f| f["params"]["update"]["sessionUpdate"] == "terminal_output_chunk"
                            && f["params"]["sessionId"] == wire
                    ),
                "first exact prefix really Written"
            );
        } else {
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while cell.consumer_failure().is_none() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
        for rx in [&mut outer_rx, &mut inner_rx] {
            assert!(matches!(
                rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ));
        }
        if failed {
            writer.failed.store(true, Ordering::SeqCst);
            writer.waker.wake();
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                rig.outbox().control().wait_termination(),
            )
            .await
            .unwrap();
        } else {
            acp::script_child_notify_faults(&handle.session_path(), Vec::new());
        }
        cell.close().await.unwrap();
        let expected = if failed {
            shell::SubagentWriteStatus::Discarded
        } else {
            shell::SubagentWriteStatus::Written
        };
        assert_eq!(outer_rx.await.unwrap(), expected);
        assert_eq!(inner_rx.await.unwrap(), expected);
        rig.collect().await;
        if !failed {
            assert_eq!(count_wire(&rig.trace().frames, "NESTED_SUFFIX"), 1);
        }
        if failed {
            // Physical transport failure independently wakes lifecycle receipt
            // waiters. Join those actual cleanup futures before checking their
            // separately dispatched stop workers and the shared budget.
            rig.join_agent().await;
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                rig.gateway().lifecycle().wait_receipt_tasks_for_test(),
            )
            .await
            .expect("all receipt cleanup futures must finish");
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while control.has_open_agents() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("all actual stop workers retire");
        }
        drop(tree);
        drop(control);
        drop(handle);
        drop(cell);
        let remaining = if failed { 0 } else { rig.writer_idle_bytes() };
        assert_eq!(rig.content_bytes(), remaining, "all session owners retired");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task3b_config_translation_preflights_redacted_endpoint_copies() {
    let limits = acp::ServerLimits {
        content_resource_bytes: 2 * 1024 * 1024,
        ..Default::default()
    };
    let (mut rig, handle, root) = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        native_holding_root(ProtocolFlavor::V2, limits),
    )
    .await
    .expect("small-budget root startup must make progress");
    let child = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        spawn_v2(
            &handle.subagent_control().unwrap(),
            "config allocation".into(),
            &tokio_util::sync::CancellationToken::new(),
        ),
    )
    .await
    .expect("small-budget child acceptance must make progress")
    .unwrap();
    let (source, generation, wire) = match tokio::time::timeout(
        std::time::Duration::from_secs(2),
        child_turn_source(&handle, &child.agent_id),
    )
    .await
    {
        Ok(source) => source,
        Err(_) => {
            rig.collect().await;
            panic!("small-budget child association: consumer={:?}, snapshots={:?}, bytes={}, updates={:?}",
                rig.gateway().lifecycle().session(&root).unwrap().consumer_failure(),
                handle.subagent_control().unwrap().snapshots().await,
                rig.content_bytes(),
                rig.trace().frames.iter().filter_map(|frame| frame.get("params").and_then(|p| p.get("update"))).collect::<Vec<_>>());
        }
    };
    pump_checkpoint(&handle).await;
    let mut config =
        tokio::time::timeout(std::time::Duration::from_secs(5), handle.config_snapshot())
            .await
            .expect("config snapshot")
            .unwrap();
    // LegacyModelState builds its temporary routes by cloning EndpointUpdate;
    // Debug intentionally redacts these bytes, so Debug cannot size this work.
    assert!(
        rig.content_bytes() < 2 * 1024 * 1024,
        "the real root and child fit the selected budget"
    );
    config.route.endpoint.api_key = Some("x".repeat(4 * 1024 * 1024));
    config.routes = vec![config.route.clone()];
    let (receipt, rx) = shell::SubagentWriteReceipt::channel();
    let sent = handle.frozen_event_sender_for_test().unwrap().send(
        shell::SessionEvent::SubagentTranscript {
            written: Some(receipt),
            source: Some(source),
            generation,
            correlation: test_correlation(&child.agent_id),

            agent_id: child.agent_id.clone(),
            event: Box::new(shell::SessionEvent::ConfigCommitted {
                config: Box::new(config),
            }),
        },
    );
    assert!(
        matches!(sent, Err(shell::session::SessionSendError::Budget(_))),
        "private endpoint bytes must be rejected before source acceptance"
    );
    drop(sent);
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(3), rx)
            .await
            .expect("rejected source receipt releases")
            .is_err(),
        "a rejected source creates no Written receipt"
    );
    pump_checkpoint(&handle).await;
    rig.collect().await;
    assert!(!rig
        .trace()
        .frames
        .iter()
        .any(|f| f["params"]["sessionId"] == wire
            && f["params"]["update"]["sessionUpdate"] == "config_option_update"));
    rig.gateway()
        .lifecycle()
        .session(&root)
        .unwrap()
        .close()
        .await
        .unwrap();
    rig.collect().await;
    assert_eq!(
        rig.content_bytes(),
        rig.writer_idle_bytes(),
        "rejected private source and actual session owners retire"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task3b_small_budget_persistent_append_stops_input_and_recovers_once() {
    let cap = 4 * 1024 * 1024;
    let limits = acp::ServerLimits {
        content_resource_bytes: cap,
        ..Default::default()
    };
    let (mut rig, handle, root) = native_holding_root(ProtocolFlavor::V1, limits).await;
    let child = spawn_v2(
        &handle.subagent_control().unwrap(),
        "bounded append".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    let (source, generation, _) = child_turn_source(&handle, &child.agent_id).await;
    child_discard_checkpoint(&handle, &source, generation, &child.agent_id).await;
    let marker = format!("BOUNDED_APPEND:{}", "x".repeat(8192));
    acp::fail_journal_appends_with_text(&handle.session_path(), "BOUNDED_APPEND:".into(), 1000);
    let (receipt, mut rx) = shell::SubagentWriteReceipt::channel();
    let sender = handle.frozen_event_sender_for_test().unwrap();
    sender
        .send(shell::SessionEvent::SubagentTranscript {
            written: Some(receipt),
            source: Some(source.clone()),
            generation,
            agent_id: child.agent_id.clone(),
            correlation: test_correlation(&child.agent_id),
            event: Box::new(shell::SessionEvent::TextDelta {
                text: marker.clone(),
            }),
        })
        .unwrap();
    let cell = rig.gateway().lifecycle().session(&root).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while cell.consumer_failure().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            rig.collect().await;
            if count_wire(&rig.trace().frames, &marker) == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|e| {
        panic!(
            "admitted body timeout {e:?}; consumer={:?}; frames={:?}",
            cell.consumer_failure(),
            rig.trace().frames
        )
    });
    assert_eq!(count_wire(&rig.trace().frames, &marker), 1);
    assert_eq!(count_journal(&handle.session_path(), &marker), 0);
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !cell.holds_unwritten_text_for_test(&marker).await {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the exact failed journal source and its paid token remain held");
    assert!(
        rig.content_bytes() >= marker.len(),
        "the actual retained source remains charged"
    );
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    let mut rejected = 0;
    let mut admitted = 0;
    for _ in 0..2000 {
        let result = sender.send(shell::SessionEvent::SubagentTranscript {
            written: None,
            source: Some(source.clone()),
            generation,
            agent_id: child.agent_id.clone(),
            correlation: test_correlation(&child.agent_id),
            event: Box::new(shell::SessionEvent::TextDelta {
                text: "EXTRA_BOUNDED".repeat(1024),
            }),
        });
        match result {
            Err(shell::session::SessionSendError::Budget(_)) => rejected += 1,
            Err(shell::session::SessionSendError::Closed(_)) => {
                panic!("producer closed before budget admission was tested")
            }
            Ok(()) => admitted += 1,
        }
        assert!(rig.content_bytes() <= cap);
    }
    assert!(
        rejected > 0,
        "continuing producer must hit bounded admission; admitted={admitted}"
    );
    assert!(
        cell.close().await.is_err(),
        "journal fault remains retryable"
    );
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    acp::fail_journal_appends_with_text(&handle.session_path(), "BOUNDED_APPEND:".into(), 0);
    cell.close()
        .await
        .expect("IO restored must reclaim the bounded backlog");
    assert_eq!(rx.await.unwrap(), shell::SubagentWriteStatus::Written);
    rig.collect().await;
    assert_eq!(count_wire(&rig.trace().frames, &marker), 1);
    assert_eq!(count_journal(&handle.session_path(), &marker), 1);
    assert!(
        rig.content_bytes() > rig.writer_idle_bytes(),
        "the explicit frozen sender still owns paid source identity after close"
    );
    drop(sender);
    assert_eq!(rig.content_bytes(), rig.writer_idle_bytes());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task3b_dropped_close_keeps_exact_pending_envelope_and_tickets() {
    use std::sync::atomic::{AtomicBool, Ordering};
    for failed in [false, true] {
        let writer = Arc::new(common::write_gate::FinalGate {
            text: Some("CLOSE_DROP_BODY"),
            update: Some("session_message_chunk"),
            idle: false,
            blocked: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            entered: tokio::sync::Notify::new(),
            waker: futures::task::AtomicWaker::new(),
        });
        let (mut rig, handle, root) = holding_root_with_writer(
            ProtocolFlavor::V1,
            true,
            acp::ServerLimits::default(),
            Some(writer.clone()),
        )
        .await;
        let child = spawn_v2(
            &handle.subagent_control().unwrap(),
            "close-drop".into(),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        let (source, generation, _) = child_turn_source(&handle, &child.agent_id).await;
        child_discard_checkpoint(&handle, &source, generation, &child.agent_id).await;
        acp::script_child_notify_faults(&handle.session_path(), vec![true; 1000]);
        let sender = handle.frozen_event_sender_for_test().unwrap();
        sender
            .send(shell::SessionEvent::SubagentTranscript {
                written: None,
                source: Some(source.clone()),
                generation,
                agent_id: child.agent_id.clone(),
                correlation: test_correlation(&child.agent_id),
                event: Box::new(shell::SessionEvent::TextDelta {
                    text: "PREPARE_CLOSE".into(),
                }),
            })
            .unwrap();
        let cell = rig.gateway().lifecycle().session(&root).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while cell.consumer_failure().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // Stop the pump while admission remains rejected, leaving its receiver
        // and the exact envelope in failed_consumer before testing close Drop.
        assert!(cell.close().await.is_err());
        acp::script_child_notify_faults(&handle.session_path(), vec![]);
        // Actors are now stopped. A normal PromptStarted on the existing
        // projection identity creates a final source after shutdown's events,
        // so no unrelated successor ticket can mask losing this envelope.
        let mut source = source;
        source.owner.turn_id = Some("close-drop-after-stop".into());
        sender
            .send(shell::SessionEvent::SubagentTranscript {
                written: None,
                source: Some(source.clone()),
                generation: generation + 1,
                agent_id: child.agent_id.clone(),
                correlation: test_correlation(&child.agent_id),
                event: Box::new(shell::SessionEvent::PromptStarted {
                    prompt_id: "close-drop-after-stop".into(),
                    text: "projection receipt fixture".into(),
                    skill_name: None,
                }),
            })
            .unwrap();
        let (receipt, mut rx) = shell::SubagentWriteReceipt::channel();
        sender
            .send(shell::SessionEvent::SubagentTranscript {
                written: Some(receipt),
                source: Some(source),
                generation: generation + 1,
                correlation: test_correlation(&child.agent_id),

                agent_id: child.agent_id.clone(),
                event: Box::new(shell::SessionEvent::TextDelta {
                    text: "CLOSE_DROP_BODY".repeat(1024),
                }),
            })
            .unwrap();
        writer.blocked.store(true, Ordering::SeqCst);
        let mut close = Box::pin(cell.close());
        tokio::select! {
            _ = writer.entered.notified() => {},
            result = &mut close => panic!("close completed before physical write: {result:?}"),
            _ = tokio::time::sleep(std::time::Duration::from_secs(3)) => panic!("writer did not reach pending"),
        }
        drop(close);
        let charged = rig.content_bytes();
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), cell.close())
                .await
                .is_err()
        );
        assert_eq!(
            rig.content_bytes(),
            charged,
            "dropping close must not release an unconfirmed envelope"
        );
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        if failed {
            writer.failed.store(true, Ordering::SeqCst);
        }
        writer.blocked.store(false, Ordering::SeqCst);
        writer.waker.wake();
        if failed {
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                rig.outbox().control().wait_termination(),
            )
            .await
            .unwrap();
        }
        cell.close().await.unwrap_or_else(|error| {
            panic!("close after physical writer settlement failed={failed}: {error:?}")
        });
        assert_eq!(
            rx.await.unwrap(),
            if failed {
                shell::SubagentWriteStatus::Discarded
            } else {
                shell::SubagentWriteStatus::Written
            }
        );
        rig.collect().await;
        assert_eq!(
            count_wire(&rig.trace().frames, "CLOSE_DROP_BODY"),
            usize::from(!failed)
        );
        let remaining = if failed {
            rig.join_agent().await;
            0
        } else {
            rig.writer_idle_bytes()
        };
        assert!(
            rig.content_bytes() > remaining,
            "the explicit frozen sender still owns paid source identity after close"
        );
        drop(sender);
        assert_eq!(rig.content_bytes(), remaining);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task3b_partial_terminal_preserves_wire_title_and_full_updates() {
    for (flavor, native) in [
        (ProtocolFlavor::V1, true),
        (ProtocolFlavor::V1, false),
        (ProtocolFlavor::V2, true),
    ] {
        let (mut rig, handle, root) =
            holding_root(flavor, native, acp::ServerLimits::default()).await;
        let control = handle.subagent_control().unwrap();
        let child = spawn_v2(
            &control,
            "PRESERVED_CHILD_TITLE".into(),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        let (_, _, wire) = child_turn_source(&handle, &child.agent_id).await;
        pump_checkpoint(&handle).await;
        rig.collect().await;
        assert!(rig
            .trace()
            .frames
            .iter()
            .any(|f| f["params"]["update"]["title"]
                .as_str()
                .is_some_and(|title| title.contains("PRESERVED_CHILD_TITLE"))));
        let sender = handle.frozen_event_sender_for_test().unwrap();
        sender
            .send(shell::SessionEvent::SubagentStatusChanged {
                patch: tools::SubagentStatusPatch {
                    agent_id: child.agent_id.clone(),
                    submission_id: Some(child.submission_id.clone()),
                    status: tools::AgentStatus::Completed,
                    resident: true,
                    reloadable: true,
                    message: Some("PARTIAL_TERMINAL_RESULT".into()),
                    result_truncated: false,
                    cancellable: false,
                },
            })
            .unwrap();
        pump_checkpoint(&handle).await;
        rig.collect().await;
        let patches: Vec<_> = rig
            .trace()
            .frames
            .iter()
            .filter(|f| f.to_string().contains("PARTIAL_TERMINAL_RESULT"))
            .cloned()
            .collect();
        assert_eq!(patches.len(), 1);
        let update = &patches[0]["params"]["update"];
        assert!(
            update.get("title").is_none(),
            "omitted title preserves the previous title: {update}"
        );
        assert_eq!(
            update[if native { "sessionId" } else { "toolCallId" }],
            wire
        );
        if native {
            assert_eq!(update["state"]["state"], "idle");
        } else {
            assert_eq!(update["status"], "completed");
        }
        let snapshot = control
            .snapshots()
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.session_id == child.agent_id)
            .unwrap();
        sender
            .send(shell::SessionEvent::SubagentUpdated { snapshot })
            .unwrap();
        pump_checkpoint(&handle).await;
        rig.collect().await;
        if native {
            assert!(
                rig.trace()
                    .frames
                    .iter()
                    .filter(|f| f["params"]["update"]["title"]
                        .as_str()
                        .is_some_and(|title| title.contains("PRESERVED_CHILD_TITLE")))
                    .count()
                    >= 2
            );
        }
        rig.gateway().lifecycle().close(&root).await.unwrap();
        assert!(
            rig.content_bytes() > rig.writer_idle_bytes(),
            "the explicit frozen sender still owns paid source identity after close"
        );
        drop(sender);
        // These real external readers retain the closed queue-preview allocation.
        // Its final reader must disappear before asserting the entire ledger is free.
        drop(control);
        drop(handle);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while rig.content_bytes() != rig.writer_idle_bytes() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        assert_eq!(rig.content_bytes(), rig.writer_idle_bytes());
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn child_next_sample_waits_for_actual_outer_bash_output() {
    use base64::Engine as _;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use tokio::time::timeout;

    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let first = Arc::new(tokio::sync::Notify::new());
        let first_release = Arc::new(tokio::sync::Notify::new());
        let second = Arc::new(tokio::sync::Notify::new());
        let second_release = Arc::new(tokio::sync::Notify::new());
        let writer = Arc::new(common::write_gate::FinalGate {
            idle: false,
            text: Some(if flavor == ProtocolFlavor::V1 {
                "CHILD_BARRIER"
            } else {
                "Q0hJTERfQkFSUklFUgo="
            }),
            update: Some(if flavor == ProtocolFlavor::V1 {
                "tool_call_update"
            } else {
                "terminal_output_chunk"
            }),
            blocked: AtomicBool::new(true),
            failed: AtomicBool::new(false),
            entered: tokio::sync::Notify::new(),
            waker: futures::task::AtomicWaker::new(),
        });
        let tool_call = sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "child-barrier-bash".into(),
                    name: "bash".into(),
                    arguments: json!({"command":"printf 'CHILD_BARRIER\\n'"}).to_string(),
                }],
            ),
        };
        let done = sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant("child done", vec![]),
        };
        let (mut rig, factory) = rig_scripts_with_gate(
            flavor,
            true,
            vec![vec![
                sampler::ScriptedResponse::Gated {
                    started: first.clone(),
                    release: first_release.clone(),
                    events: vec![tool_call],
                },
                sampler::ScriptedResponse::Gated {
                    started: second.clone(),
                    release: second_release.clone(),
                    events: vec![done],
                },
            ]],
            Some(writer.clone()),
        )
        .await;
        let root = rig.open_session().await;
        let root_prompt = rig
            .begin_call(
                "session/prompt",
                json!({"sessionId":root,"prompt":[{"type":"text","text":"parent"}]}),
            )
            .await;
        timeout(Duration::from_secs(10), factory.started.notified())
            .await
            .expect("root sample starts");
        let handle = factory.handles.lock().unwrap()[0].clone();
        let children = handle.subagent_control().unwrap();
        let child = spawn_v2(
            &children,
            "child barrier".into(),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        timeout(Duration::from_secs(10), first.notified())
            .await
            .expect("child sample starts");
        first_release.notify_one();
        let permission = permission_frame(&mut rig).await;
        rig.reply(
            permission["id"].as_str().unwrap(),
            json!({"outcome":{"outcome":"selected","optionId":"allow-once"}}),
        )
        .await;
        timeout(Duration::from_secs(20), writer.entered.notified())
            .await
            .expect("child output reaches the physical writer");
        assert!(
            timeout(Duration::from_millis(300), second.notified())
                .await
                .is_err(),
            "child sampled again before its outer output was written: {flavor:?}"
        );
        assert!(
            rig.content_bytes() > rig.writer_idle_bytes(),
            "unwritten child output stays charged"
        );
        writer.blocked.store(false, Ordering::SeqCst);
        writer.waker.wake();
        timeout(Duration::from_secs(15), second.notified())
            .await
            .expect("written child output releases the next sample");
        second_release.notify_one();
        timeout(Duration::from_secs(15), async {
            loop {
                if children.snapshots().await.unwrap().iter().any(|row| {
                    row.session_id == child.agent_id && row.status == tools::AgentStatus::Completed
                }) {
                    break;
                }
                rig.collect().await;
            }
        })
        .await
        .expect("child completes after written output");
        rig.collect().await;
        if flavor == ProtocolFlavor::V1 {
            let streaming_count = rig
                .trace()
                .frames
                .iter()
                .filter(|frame| {
                    let update = &frame["params"]["update"];
                    update["sessionUpdate"] == "tool_call_update"
                        && update["status"].is_null()
                        && update["content"].as_array().is_some_and(|items| {
                            items
                                .iter()
                                .any(|item| item["content"]["text"] == "CHILD_BARRIER\n")
                        })
                })
                .count();
            assert_eq!(
                streaming_count, 1,
                "child streaming output must be delivered once"
            );
            let completed_count = rig
                .trace()
                .frames
                .iter()
                .filter(|frame| {
                    let update = &frame["params"]["update"];
                    update["sessionUpdate"] == "tool_call_update"
                        && update["status"] == "completed"
                        && update["content"].as_array().is_some_and(|items| {
                            items
                                .iter()
                                .any(|item| item["content"]["text"] == "CHILD_BARRIER\n")
                        })
                })
                .count();
            assert_eq!(
                completed_count, 1,
                "child completed frame must retain accumulated output once"
            );
        } else {
            let bytes: Vec<u8> = rig
                .trace()
                .frames
                .iter()
                .filter_map(|frame| {
                    let update = &frame["params"]["update"];
                    (update["sessionUpdate"] == "terminal_output_chunk")
                        .then(|| update["data"].as_str())
                        .flatten()
                })
                .flat_map(|data| {
                    base64::engine::general_purpose::STANDARD
                        .decode(data)
                        .unwrap()
                })
                .collect();
            assert_eq!(bytes, b"CHILD_BARRIER\n");
        }
        factory.release.notify_one();
        rig.wait_id(&root_prompt).await;
        handle.shutdown_subagents().await.unwrap();
        rig.close_session(&root).await;
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn child_background_output_keeps_its_original_turn_after_idle_and_reuse() {
    use base64::Engine as _;
    use std::time::Duration;
    use tokio::time::timeout;
    use tokio_util::sync::CancellationToken;

    for (flavor, native) in [
        (ProtocolFlavor::V1, true),
        (ProtocolFlavor::V1, false),
        (ProtocolFlavor::V2, true),
        (ProtocolFlavor::V2, false),
    ] {
        for after_next_turn in [false, true] {
            let first = Arc::new(tokio::sync::Notify::new());
            let first_release = Arc::new(tokio::sync::Notify::new());
            let next = Arc::new(tokio::sync::Notify::new());
            let next_release = Arc::new(tokio::sync::Notify::new());
            let launched = Arc::new(tokio::sync::Notify::new());
            let resume = Arc::new(tokio::sync::Notify::new());
            let parked = launched.clone();
            let restored = resume.clone();
            let bash = sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("", vec![protocol::ToolCall {
                    id: "child-background".into(), name: "bash".into(),
                    arguments: json!({
                        "command":"while [ ! -f acp-release-child-bg ]; do sleep 0.02; done; printf 'CHILD-BG-%s\\n' 'WITNESS' > acp-child-bg-bytes.tmp; mv acp-child-bg-bytes.tmp acp-child-bg-bytes; cat acp-child-bg-bytes",
                        "block_until_ms":0, "timeout":30_000,
                    }).to_string(),
                }]),
            };
            let done = || sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("child done", vec![]),
            };
            let (mut rig, factory) = rig_scripts(
                flavor,
                native,
                vec![vec![
                    sampler::ScriptedResponse::Gated {
                        started: first.clone(),
                        release: first_release.clone(),
                        events: vec![bash],
                    },
                    sampler::ScriptedResponse::AtRequestStart {
                        started: parked.clone(),
                        release: restored.clone(),
                        response: Box::new(sampler::ScriptedResponse::Events(vec![done()])),
                    },
                    sampler::ScriptedResponse::Gated {
                        started: next.clone(),
                        release: next_release.clone(),
                        events: vec![done()],
                    },
                ]],
            )
            .await;
            let root = rig.open_session().await;
            let root_prompt = rig
                .begin_call(
                    "session/prompt",
                    json!({"sessionId":root,"prompt":[{"type":"text","text":"parent"}]}),
                )
                .await;
            timeout(Duration::from_secs(10), factory.started.notified())
                .await
                .expect("root sample starts");
            let handle = factory.handles.lock().unwrap()[0].clone();
            let children = handle.subagent_control().unwrap();
            let child = spawn_v2(
                &children,
                "child background".into(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            timeout(Duration::from_secs(10), first.notified())
                .await
                .expect("child sample starts");
            first_release.notify_one();
            let permission = permission_frame(&mut rig).await;
            rig.reply(
                permission["id"].as_str().unwrap(),
                json!({"outcome":{"outcome":"selected","optionId":"allow-once"}}),
            )
            .await;
            timeout(Duration::from_secs(10), async {
                loop {
                    tokio::select! { _=launched.notified()=>break, _=rig.collect()=>{} }
                }
            })
            .await
            .unwrap();
            handle
                .tasks()
                .unwrap()
                .restore_child_service_for_test(&child.canonical_path);
            resume.notify_one();
            timeout(Duration::from_secs(20), async {
                loop {
                    if children.snapshots().await.unwrap().iter().any(|row| {
                        row.session_id == child.agent_id
                            && row.status == tools::AgentStatus::Completed
                    }) {
                        break;
                    }
                    rig.collect().await;
                }
            })
            .await
            .expect("first child turn completes while background command is held");
            let (original, _, wire) = child_turn_source(&handle, &child.agent_id).await;
            rig.collect().await;
            let original_call = rig
                .trace()
                .frames
                .iter()
                .find_map(|frame| {
                    let update = &frame["params"]["update"];
                    (update["name"] == "bash"
                        && matches!(
                            update["sessionUpdate"].as_str(),
                            Some("tool_call" | "tool_call_update")
                        ))
                    .then(|| update["toolCallId"].as_str())
                    .flatten()
                })
                .expect("background Bash call is visible")
                .to_owned();
            if after_next_turn {
                send_v2(
                    &children,
                    &child.canonical_path,
                    "next child turn".into(),
                    tools::AgentMessageMode::Queue,
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
                timeout(Duration::from_secs(10), next.notified())
                    .await
                    .expect("next child turn starts");
                next_release.notify_one();
                timeout(Duration::from_secs(20), async {
                    loop {
                        if children.snapshots().await.unwrap().iter().any(|row| {
                            row.session_id == child.agent_id
                                && row.status == tools::AgentStatus::Completed
                        }) {
                            break;
                        }
                        rig.collect().await;
                    }
                })
                .await
                .expect("next child turn completes");
                let (new_source, _, _) = child_turn_source(&handle, &child.agent_id).await;
                assert_ne!(
                    original.owner.turn_id, new_source.owner.turn_id,
                    "the child really advanced to a new turn"
                );
            }
            let start = rig.trace().frames.len();
            std::fs::write(rig.cwd().join("acp-release-child-bg"), b"")
                .expect("release child process");
            timeout(Duration::from_secs(8), async {
                while !rig.cwd().join("acp-child-bg-bytes").exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the actual background process did not produce its witness file");
            assert_eq!(
                std::fs::read(rig.cwd().join("acp-child-bg-bytes")).unwrap(),
                b"CHILD-BG-WITNESS\n"
            );
            timeout(Duration::from_secs(8), async {
                loop {
                    let found = rig.trace().frames[start..].iter().any(|frame| {
                        let update = &frame["params"]["update"];
                        if flavor == ProtocolFlavor::V2 {
                            update["sessionUpdate"] == "terminal_output_chunk"
                                && update["terminalId"] == format!("agent-owned:{original_call}")
                                && update["data"].as_str().is_some_and(|data|
                                    base64::engine::general_purpose::STANDARD.decode(data).ok().as_deref() == Some(b"CHILD-BG-WITNESS\n"))
                        } else {
                            update["sessionUpdate"] == "tool_call_update" && update["toolCallId"] == original_call
                                && update["content"].as_array().is_some_and(|items| items.iter().any(|item|
                                    item["content"]["text"] == "CHILD-BG-WITNESS\n"))
                        }
                    });
                    if found { break; }
                    rig.collect().await;
                }
            }).await.unwrap_or_else(|_| panic!("child background output missing: {flavor:?} native={native} next={after_next_turn}"));
            let output: Vec<_> = rig.trace().frames[start..]
                .iter()
                .filter(|frame| {
                    let update = &frame["params"]["update"];
                    if flavor == ProtocolFlavor::V2 {
                        update["sessionUpdate"] == "terminal_output_chunk"
                            && update["terminalId"] == format!("agent-owned:{original_call}")
                    } else {
                        update["sessionUpdate"] == "tool_call_update"
                            && update["toolCallId"] == original_call
                            && update["content"].as_array().is_some_and(|items| {
                                items
                                    .iter()
                                    .any(|item| item["content"]["text"] == "CHILD-BG-WITNESS\n")
                            })
                    }
                })
                .collect();
            assert_eq!(output.len(), 1, "background output must be delivered once");
            if flavor == ProtocolFlavor::V1 {
                let statuses: Vec<_> = rig
                    .trace()
                    .frames
                    .iter()
                    .filter_map(|frame| {
                        let update = &frame["params"]["update"];
                        (update["sessionUpdate"] == "tool_call_update"
                            && update["toolCallId"] == original_call)
                            .then(|| update["status"].as_str())
                            .flatten()
                    })
                    .collect();
                assert_eq!(
                    statuses.last().copied(),
                    Some("completed"),
                    "late background output must not reopen a completed tool call"
                );
            }
            assert_eq!(
                output[0]["params"]["sessionId"],
                if native || flavor == ProtocolFlavor::V2 {
                    wire
                } else {
                    root.clone()
                }
            );
            factory.release.notify_one();
            rig.wait_id(&root_prompt).await;
            handle.shutdown_subagents().await.unwrap();
            rig.gateway()
                .lifecycle()
                .close(&root)
                .await
                .expect("close root");
            drop((children, handle));
            factory.handles.lock().unwrap().clear();
            factory.catalogs.lock().unwrap().clear();
            timeout(Duration::from_secs(5), async {
                while rig.content_bytes() != rig.writer_idle_bytes() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("closed child background resources must be released");
        }
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn child_background_output_survives_compaction_in_its_turn() {
    use base64::Engine as _;
    use std::time::Duration;
    use tokio::time::timeout;
    use tokio_util::sync::CancellationToken;

    for (flavor, native) in [
        (ProtocolFlavor::V1, true),
        (ProtocolFlavor::V1, false),
        (ProtocolFlavor::V2, true),
        (ProtocolFlavor::V2, false),
    ] {
        let seed_started = Arc::new(tokio::sync::Notify::new());
        let seed_release = Arc::new(tokio::sync::Notify::new());
        let bash_started = Arc::new(tokio::sync::Notify::new());
        let bash_release = Arc::new(tokio::sync::Notify::new());
        let after_compact = Arc::new(tokio::sync::Notify::new());
        let after_release = Arc::new(tokio::sync::Notify::new());
        let done = |text: &str| sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant(text, vec![]),
        };
        let mut scripts = Vec::new();
        for _ in 0..5 {
            scripts.push(sampler::ScriptedResponse::Gated {
                started: seed_started.clone(),
                release: seed_release.clone(),
                events: vec![done("seed reply")],
            });
        }
        scripts.push(sampler::ScriptedResponse::Gated {
        started: bash_started.clone(), release: bash_release.clone(),
        events: vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant("", vec![protocol::ToolCall {
                id: "compact-bg".into(), name: "bash".into(),
                arguments: json!({
                    "command":"while [ ! -f acp-release-compact-bg ]; do sleep 0.02; done; printf 'COMPACT-BG-%s\\n' 'WITNESS' > acp-compact-bg-bytes.tmp; mv acp-compact-bg-bytes.tmp acp-compact-bg-bytes; cat acp-compact-bg-bytes",
                    "block_until_ms":0, "timeout":30_000,
                }).to_string(),
            }]),
        }],
    });
        scripts.push(sampler::ScriptedResponse::Events(vec![
            sampler::SamplingEvent::Error {
                request_id: String::new(),
                error: sampler::SamplingError::ContextWindowExceeded,
            },
        ]));
        scripts.push(sampler::ScriptedResponse::Events(vec![done(&format!(
            "<summary>\n{}\n</summary>",
            sampler::scripted::summary_body(500)
        ))]));
        scripts.push(sampler::ScriptedResponse::Gated {
            started: after_compact.clone(),
            release: after_release.clone(),
            events: vec![
                sampler::SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: "AFTER-COMPACT-TEXT".into(),
                },
                done("AFTER-COMPACT-TEXT"),
            ],
        });
        // The process exits during the gated sample. Its terminal status
        // reaches the child on the next request in this same turn.
        scripts.push(sampler::ScriptedResponse::Events(vec![done(
            "Background output verified after compaction.",
        )]));
        let (mut rig, factory) = rig_scripts(flavor, native, vec![scripts]).await;
        let root = rig.open_session().await;
        let root_prompt = rig
            .begin_call(
                "session/prompt",
                json!({"sessionId":root,"prompt":[{"type":"text","text":"parent"}]}),
            )
            .await;
        timeout(Duration::from_secs(10), factory.started.notified())
            .await
            .expect("root sample starts");
        let handle = factory.handles.lock().unwrap()[0].clone();
        let children = handle.subagent_control().unwrap();
        let child = spawn_v2(&children, "seed 0".into(), &CancellationToken::new())
            .await
            .unwrap();
        for index in 0..5 {
            if index > 0 {
                send_v2(
                    &children,
                    &child.canonical_path,
                    format!("seed {index}"),
                    tools::AgentMessageMode::Queue,
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
            }
            timeout(Duration::from_secs(10), seed_started.notified())
                .await
                .expect("seed child turn starts");
            seed_release.notify_one();
            timeout(Duration::from_secs(15), async {
                loop {
                    if children.snapshots().await.unwrap().iter().any(|row| {
                        row.session_id == child.agent_id
                            && row.status == tools::AgentStatus::Completed
                    }) {
                        break;
                    }
                    rig.collect().await;
                }
            })
            .await
            .expect("seed child turn completes");
        }
        send_v2(
            &children,
            &child.canonical_path,
            "launch background and compact".into(),
            tools::AgentMessageMode::Queue,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        timeout(Duration::from_secs(10), bash_started.notified())
            .await
            .expect("background child turn starts");
        bash_release.notify_one();
        let permission = permission_frame(&mut rig).await;
        rig.reply(
            permission["id"].as_str().unwrap(),
            json!({"outcome":{"outcome":"selected","optionId":"allow-once"}}),
        )
        .await;
        let (_, _, wire) = child_turn_source(&handle, &child.agent_id).await;
        let call_id = timeout(Duration::from_secs(10), async {
            loop {
                if let Some(id) = rig.trace().frames.iter().find_map(|frame| {
                    let update = &frame["params"]["update"];
                    (update["name"] == "bash"
                        && matches!(
                            update["sessionUpdate"].as_str(),
                            Some("tool_call" | "tool_call_update")
                        ))
                    .then(|| update["toolCallId"].as_str().map(str::to_owned))
                    .flatten()
                }) {
                    break id;
                }
                rig.collect().await;
            }
        })
        .await
        .expect("background Bash call reaches client");
        timeout(Duration::from_secs(30), after_compact.notified())
            .await
            .expect("real compaction commits and the child resamples");
        let start = rig.trace().frames.len();
        std::fs::write(rig.cwd().join("acp-release-compact-bg"), b"").unwrap();
        timeout(Duration::from_secs(8), async {
            while !rig.cwd().join("acp-compact-bg-bytes").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("real background process did not produce output");
        assert_eq!(
            std::fs::read(rig.cwd().join("acp-compact-bg-bytes")).unwrap(),
            b"COMPACT-BG-WITNESS\n"
        );
        timeout(Duration::from_secs(8), async {
            loop {
                if rig.trace().frames[start..].iter().any(|frame| {
                    let update = &frame["params"]["update"];
                    let expected_session = if native || flavor == ProtocolFlavor::V2 {
                        &wire
                    } else {
                        &root
                    };
                    if frame["params"]["sessionId"] != *expected_session {
                        return false;
                    }
                    if flavor == ProtocolFlavor::V2 {
                        update["sessionUpdate"] == "terminal_output_chunk"
                            && update["terminalId"] == format!("agent-owned:{call_id}")
                            && update["data"].as_str().is_some_and(|data| {
                                base64::engine::general_purpose::STANDARD
                                    .decode(data)
                                    .ok()
                                    .as_deref()
                                    == Some(b"COMPACT-BG-WITNESS\n")
                            })
                    } else {
                        update["sessionUpdate"] == "tool_call_update"
                            && update["toolCallId"] == call_id
                            && update["content"].as_array().is_some_and(|items| {
                                items
                                    .iter()
                                    .any(|item| item["content"]["text"] == "COMPACT-BG-WITNESS\n")
                            })
                    }
                }) {
                    break;
                }
                rig.collect().await;
            }
        })
        .await
        .expect("background output must survive same-turn compaction");
        after_release.notify_one();
        timeout(Duration::from_secs(15), async {
            loop {
                if children.snapshots().await.unwrap().iter().any(|row| {
                    row.session_id == child.agent_id && row.status == tools::AgentStatus::Completed
                }) && rig
                    .trace()
                    .frames
                    .iter()
                    .any(|frame| frame.to_string().contains("AFTER-COMPACT-TEXT"))
                {
                    break;
                }
                rig.collect().await;
            }
        })
        .await
        .expect("ordinary child output and completion survive compaction");
        factory.release.notify_one();
        rig.wait_id(&root_prompt).await;
        handle.shutdown_subagents().await.unwrap();
        rig.gateway().lifecycle().close(&root).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_child_write_timeout_retains_later_accepted_events_for_close_retry() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use tokio::time::timeout;

    let writer = Arc::new(common::write_gate::FinalGate {
        idle: false,
        text: Some("CHILD-TIMEOUT-WITNESS"),
        update: Some("session_message_chunk"),
        blocked: AtomicBool::new(true),
        failed: AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        waker: futures::task::AtomicWaker::new(),
    });
    let (mut rig, handle, root) = holding_root_with_writer(
        ProtocolFlavor::V2,
        true,
        acp::ServerLimits::default(),
        Some(writer.clone()),
    )
    .await;
    let control = handle.subagent_control().unwrap();
    let child = spawn_v2(
        &control,
        "timeout child".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    let (source, generation, _) = child_turn_source(&handle, &child.agent_id).await;
    pump_checkpoint(&handle).await;
    let sender = handle.frozen_event_sender_for_test().unwrap();
    let (receipt, mut written) = shell::SubagentWriteReceipt::channel();
    sender
        .send(shell::SessionEvent::SubagentTranscript {
            written: Some(receipt),
            source: Some(source),
            generation,
            correlation: test_correlation(&child.agent_id),

            agent_id: child.agent_id.clone(),
            event: Box::new(shell::SessionEvent::TextDelta {
                text: "CHILD-TIMEOUT-WITNESS".into(),
            }),
        })
        .expect("child event is admitted");
    timeout(Duration::from_secs(5), writer.entered.notified())
        .await
        .expect("child frame reaches writer");
    sender
        .send(shell::SessionEvent::TextDelta {
            text: "ROOT-AFTER-CHILD-TIMEOUT".into(),
        })
        .expect("later root event is admitted");
    let cell = rig.gateway().lifecycle().session(&root).unwrap();
    timeout(Duration::from_secs(15), async {
        while cell.consumer_failure().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("writer pause must reach the real barrier timeout");
    assert!(
        matches!(
            written.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ),
        "a stalled writer is not a physical receipt"
    );
    assert!(
        rig.content_bytes() > rig.writer_idle_bytes(),
        "the admitted events remain paid while stalled"
    );
    writer.blocked.store(false, Ordering::SeqCst);
    writer.waker.wake();
    timeout(Duration::from_secs(15), cell.close())
        .await
        .expect("close retry is bounded")
        .expect("the restored writer must allow exact event recovery");
    assert_eq!(
        timeout(Duration::from_secs(3), written)
            .await
            .unwrap()
            .unwrap(),
        shell::SubagentWriteStatus::Written
    );
    timeout(Duration::from_secs(5), async {
        loop {
            if count_wire(&rig.trace().frames, "CHILD-TIMEOUT-WITNESS") == 1
                && count_wire(&rig.trace().frames, "ROOT-AFTER-CHILD-TIMEOUT") == 1
            {
                break;
            }
            rig.collect().await;
        }
    })
    .await
    .expect("both admitted events must be written once after recovery");
    drop((sender, control, handle, cell));
    timeout(Duration::from_secs(5), async {
        while rig.content_bytes() != rig.writer_idle_bytes() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("recovered event owners must be released");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_root_write_timeout_drains_later_accepted_events_on_close_retry() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use tokio::time::timeout;

    let writer = Arc::new(common::write_gate::FinalGate {
        idle: false,
        text: Some("ROOT-FIRST-WITNESS"),
        update: Some("agent_message"),
        blocked: AtomicBool::new(true),
        failed: AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        waker: futures::task::AtomicWaker::new(),
    });
    let (mut rig, handle, root) = holding_root_with_writer(
        ProtocolFlavor::V2,
        true,
        acp::ServerLimits::default(),
        Some(writer.clone()),
    )
    .await;
    let sender = handle.frozen_event_sender_for_test().unwrap();
    sender
        .send(shell::SessionEvent::TextDelta {
            text: "ROOT-FIRST-WITNESS".into(),
        })
        .unwrap();
    timeout(Duration::from_secs(5), writer.entered.notified())
        .await
        .expect("root frame reaches writer");
    let cell = rig.gateway().lifecycle().session(&root).unwrap();
    let windows_before = cell.v2_written_window_entries_for_test();
    for index in 0..64 {
        sender
            .send(shell::SessionEvent::TextDelta {
                text: format!("ROOT-PREFIX-{index:02}"),
            })
            .unwrap();
    }
    sender
        .send(shell::SessionEvent::TextDelta {
            text: "ROOT-AFTER-WINDOW-WITNESS".into(),
        })
        .unwrap();
    timeout(Duration::from_secs(10), async {
        while cell.v2_written_window_entries_for_test() == windows_before {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the active consumer must enter the real written-window barrier");
    let failure = timeout(Duration::from_secs(15), async {
        loop {
            if let Some(failure) = cell.consumer_failure() {
                break failure;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the written-window barrier must time out on the real paused writer");
    assert_eq!(
        failure.message,
        "write barrier timed out before the ticket was flushed"
    );
    assert!(
        rig.content_bytes() > rig.writer_idle_bytes(),
        "accepted sources remain charged while the writer is stalled"
    );
    writer.blocked.store(false, Ordering::SeqCst);
    writer.waker.wake();
    timeout(Duration::from_secs(15), cell.close())
        .await
        .expect("close retry is bounded")
        .expect("the restored writer must allow recovery");
    timeout(Duration::from_secs(5), async {
        loop {
            if count_wire(&rig.trace().frames, "ROOT-AFTER-WINDOW-WITNESS") == 1 {
                break;
            }
            rig.collect().await;
        }
    })
    .await
    .expect("the later accepted root event must be written once after retry");
    assert_eq!(count_wire(&rig.trace().frames, "ROOT-FIRST-WITNESS"), 1);
    for index in 0..64 {
        assert_eq!(
            count_wire(&rig.trace().frames, &format!("ROOT-PREFIX-{index:02}")),
            1,
            "each prefix event must survive exactly once"
        );
    }
    drop((sender, handle, cell));
    timeout(Duration::from_secs(5), async {
        while rig.content_bytes() != rig.writer_idle_bytes() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("root event owners must be released after close");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_written_root_barrier_progresses_while_later_child_write_is_blocked() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::sync::Notify;
    use tokio::time::timeout;

    let gate = |text, update| {
        Arc::new(common::write_gate::FinalGate {
            idle: false,
            text: Some(text),
            update: Some(update),
            blocked: AtomicBool::new(true),
            failed: AtomicBool::new(false),
            entered: Notify::new(),
            waker: futures::task::AtomicWaker::new(),
        })
    };
    let root_gate = gate("V1-ROOT-BARRIER", "tool_call_update");
    let child_gate = gate("V1-CHILD-WITNESS", "session_message_chunk");
    let root_started = Arc::new(Notify::new());
    let root_release = Arc::new(Notify::new());
    let root_next = Arc::new(Notify::new());
    let root_next_release = Arc::new(Notify::new());
    let child_started = Arc::new(Notify::new());
    let child_release = Arc::new(Notify::new());
    let root_call = sampler::SamplingEvent::Completed {
        request_id: String::new(),
        response: protocol::ConversationResponse::assistant(
            "",
            vec![protocol::ToolCall {
                id: "root-bash".into(),
                name: "bash".into(),
                arguments: json!({"command":"printf 'V1-ROOT-%s\\n' 'BARRIER'", "timeout":30_000})
                    .to_string(),
            }],
        ),
    };
    let done = || sampler::SamplingEvent::Completed {
        request_id: String::new(),
        response: protocol::ConversationResponse::assistant("done", vec![]),
    };
    let scripts = Mutex::new(std::collections::VecDeque::from(vec![
        vec![
            sampler::ScriptedResponse::Gated {
                started: root_started.clone(),
                release: root_release.clone(),
                events: vec![root_call],
            },
            sampler::ScriptedResponse::Gated {
                started: root_next.clone(),
                release: root_next_release.clone(),
                events: vec![done()],
            },
        ],
        vec![sampler::ScriptedResponse::Gated {
            started: child_started.clone(),
            release: child_release.clone(),
            events: vec![
                sampler::SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: "V1-CHILD-WITNESS".into(),
                },
                done(),
            ],
        }],
    ]));
    let home = tempfile::tempdir().unwrap();
    let count = AtomicUsize::new(0);
    let factory = Arc::new(Factory {
        catalogs: Mutex::new(vec![]),
        handles: Mutex::new(vec![]),
        started: root_started.clone(),
        release: root_release.clone(),
        inner: acp::ShellSessionFactory::new(chat::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_subagents()
        .with_route(test_route())
        .with_sampler_factory(move || {
            count.fetch_add(1, Ordering::SeqCst);
            sampler::scripted_handle(scripts.lock().unwrap().pop_front().unwrap_or_default()).0
        }),
    });
    let mut rig = AcpTestRig::start_with_write_gates(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory.clone(),
        home,
        "native",
        Some(root_gate.clone()),
        Some(child_gate.clone()),
    )
    .await;
    rig.set_client_capabilities(json!({"subagents":{}}));
    assert!(rig.initialize().await.get("result").is_some());
    let root = rig.open_session().await;
    let prompt = rig
        .begin_call(
            "session/prompt",
            json!({"sessionId":root,"prompt":[{"type":"text","text":"root"}]}),
        )
        .await;
    timeout(Duration::from_secs(10), root_started.notified())
        .await
        .expect("root sample starts");
    let handle = factory.handles.lock().unwrap()[0].clone();
    let children = handle.subagent_control().unwrap();
    let child = spawn_v2(
        &children,
        "later child".into(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    timeout(Duration::from_secs(10), child_started.notified())
        .await
        .expect("child sample starts");
    let _ = child_turn_source(&handle, &child.agent_id).await;
    let cell = rig.gateway().lifecycle().session(&root).unwrap();
    root_release.notify_one();
    let permission = permission_frame(&mut rig).await;
    rig.reply(
        permission["id"].as_str().unwrap(),
        json!({"outcome":{"outcome":"selected","optionId":"allow-once"}}),
    )
    .await;
    timeout(Duration::from_secs(10), root_gate.entered.notified())
        .await
        .expect("root output reaches physical writer");
    timeout(Duration::from_secs(10), async {
        while cell.v1_barrier_entries_for_test() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("root output barrier reaches the active consumer");
    child_release.notify_one();
    timeout(Duration::from_secs(10), async {
        while count_journal(&handle.session_path(), "V1-CHILD-WITNESS") == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("later child frame is admitted while root output is blocked");
    root_gate.blocked.store(false, Ordering::SeqCst);
    root_gate.waker.wake();
    timeout(Duration::from_secs(10), child_gate.entered.notified())
        .await
        .expect("later child frame reaches its own gate");
    timeout(Duration::from_secs(5), root_next.notified())
        .await
        .expect(
        "written root prefix must release the next root sample while later child output is blocked",
    );
    assert!(
        child_gate.blocked.load(Ordering::SeqCst),
        "child frame must still be physically blocked"
    );
    child_gate.blocked.store(false, Ordering::SeqCst);
    child_gate.waker.wake();
    root_next_release.notify_one();
    let response = rig.wait_id(&prompt).await;
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    timeout(Duration::from_secs(15), async {
        loop {
            if children.snapshots().await.unwrap().iter().any(|row| {
                row.session_id == child.agent_id && row.status == tools::AgentStatus::Completed
            }) {
                break;
            }
            rig.collect().await;
        }
    })
    .await
    .expect("child completes");
    rig.collect().await;
    assert_eq!(count_wire(&rig.trace().frames, "V1-CHILD-WITNESS"), 1);
    let streaming_root_count = rig
        .trace()
        .frames
        .iter()
        .filter(|frame| {
            let update = &frame["params"]["update"];
            update["sessionUpdate"] == "tool_call_update"
                && update["status"].is_null()
                && frame.to_string().contains("V1-ROOT-BARRIER")
        })
        .count();
    let completed_root_count = rig
        .trace()
        .frames
        .iter()
        .filter(|frame| {
            let update = &frame["params"]["update"];
            update["sessionUpdate"] == "tool_call_update"
                && update["status"] == "completed"
                && frame.to_string().contains("V1-ROOT-BARRIER")
        })
        .count();
    assert_eq!(streaming_root_count, 1);
    assert_eq!(completed_root_count, 1);
    assert_eq!(count_wire(&rig.trace().frames, "V1-ROOT-BARRIER"), 2);
    handle.shutdown_subagents().await.unwrap();
    rig.gateway().lifecycle().close(&root).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agent_events_extension_gates_tandrio_meta_across_v1_v2_native_and_fallback() {
    for (flavor, native, negotiate_agent_events) in [
        (ProtocolFlavor::V1, false, false),
        (ProtocolFlavor::V1, true, false),
        (ProtocolFlavor::V2, true, false),
        (ProtocolFlavor::V1, false, true),
        (ProtocolFlavor::V1, true, true),
        (ProtocolFlavor::V2, true, true),
    ] {
        let home = tempfile::tempdir().unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let st = started.clone();
        let rel = release.clone();
        let count = AtomicUsize::new(0);
        let factory = Arc::new(Factory {
            catalogs: Mutex::new(vec![]),
            inner: acp::ShellSessionFactory::new(chat::SessionStorageLayout {
                root: home.path().into(),
            })
            .with_subagents()
            .with_route(test_route())
            .with_sampler_factory(move || {
                if count.fetch_add(1, Ordering::SeqCst) == 0 {
                    return sampler::scripted_handle(vec![sampler::ScriptedResponse::Gated {
                        started: st.clone(),
                        release: rel.clone(),
                        events: vec![sampler::SamplingEvent::Completed {
                            request_id: String::new(),
                            response: protocol::ConversationResponse::assistant(
                                "ROOT ONLY",
                                vec![],
                            ),
                        }],
                    }])
                    .0;
                }
                sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
                    sampler::SamplingEvent::TextDelta {
                        request_id: String::new(),
                        text: "CHILD ONLY".into(),
                    },
                    sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("CHILD ONLY", vec![]),
                    },
                ])])
                .0
            }),
            handles: Mutex::new(vec![]),
            started: started.clone(),
            release: release.clone(),
        });

        let mut r = AcpTestRig::start_with_factory(
            flavor,
            acp::ServerLimits::default(),
            factory.clone(),
            home,
        )
        .await;
        let mut caps = if native {
            json!({"subagents":{}})
        } else {
            json!({"session":{"subagents":{}}})
        };
        if negotiate_agent_events {
            caps["_meta"] = json!({"tandrio":{"version":1,"agentEvents":{}}});
        }
        r.set_client_capabilities(caps);
        let init_resp = r.initialize().await;
        let advertised = match flavor {
            ProtocolFlavor::V1 => &init_resp["result"]["agentCapabilities"]["_meta"]["tandrio"],
            ProtocolFlavor::V2 => &init_resp["result"]["_meta"]["tandrio"],
        };
        assert_eq!(advertised["version"], 1, "advertised meta: {init_resp}");
        assert!(
            advertised["agentEvents"].is_object(),
            "initialize must advertise agentEvents: {init_resp}"
        );
        assert!(advertised["queue"].is_object());
        assert!(advertised["steer"].is_object());
        assert!(advertised["taskKill"].is_object());

        let root = r.open_session().await;
        let prompt = r
            .begin_call(
                "session/prompt",
                json!({"sessionId":root,"prompt":[{"type":"text","text":"root task"}]}),
            )
            .await;
        factory.started.notified().await;
        let h = factory.handles.lock().unwrap()[0].clone();
        let control = h.subagent_control().unwrap();
        let spawned = spawn_v2(
            &control,
            "child task".into(),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let rows = control.snapshots().await.unwrap();
                if rows.iter().any(|s| {
                    s.session_id == spawned.agent_id && s.status == tools::AgentStatus::Completed
                }) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        factory.release.notify_one();
        let resp = r.wait_id(&prompt).await;
        assert!(resp.get("result").is_some(), "prompt failed: {resp}");
        let expect_native = native || flavor == ProtocolFlavor::V2;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let found = r.trace().frames.iter().any(|v| {
                    v["method"] == "session/update"
                        && v.to_string().contains("CHILD ONLY")
                        && v["params"]["update"]["sessionUpdate"]
                            .as_str()
                            .is_some_and(|kind| {
                                if expect_native {
                                    kind == "session_message_chunk"
                                } else {
                                    kind.starts_with("tool_call")
                                }
                            })
                });
                if found {
                    break;
                }
                assert!(!r.trace().closed, "EOF before child transcript arrived");
                let _ = r.collect().await;
            }
        })
        .await
        .unwrap();

        let updates: Vec<_> = r
            .trace()
            .frames
            .iter()
            .filter(|v| v["method"] == "session/update")
            .collect();
        let child_transcript_count = updates
            .iter()
            .filter(|v| {
                v.to_string().contains("CHILD ONLY")
                    && v["params"]["update"]["sessionUpdate"] != "subagent_update"
            })
            .count();
        assert!(child_transcript_count >= 1);

        let tandrio_metas: Vec<_> = updates
            .iter()
            .filter_map(|v| {
                v["params"]["update"]
                    .get("_meta")
                    .and_then(|m| m.get("tandrio"))
                    .map(|t| (v["params"]["update"].clone(), t.clone()))
            })
            .collect();

        if !negotiate_agent_events {
            assert!(
                tandrio_metas.is_empty(),
                "unnegotiated ({flavor:?}, native={native}) must NOT emit _meta.tandrio: {tandrio_metas:?}"
            );
        } else {
            assert!(
                !tandrio_metas.is_empty(),
                "negotiated ({flavor:?}, native={native}) must emit _meta.tandrio"
            );
            for (update, t) in &tandrio_metas {
                let kind = update["sessionUpdate"].as_str().unwrap();
                assert!(
                    matches!(kind, "subagent_update" | "tool_call" | "tool_call_update"),
                    "unexpected update kind for _meta.tandrio: {kind}"
                );
                assert_eq!(t["version"], 1);
                assert_eq!(t["agentPath"], spawned.canonical_path);
                assert_eq!(t["rootSessionId"], root);
                assert_eq!(t["parentSessionId"], root);
                assert_eq!(t["sessionId"], spawned.agent_id);
                if let Some(tc_id) = update["toolCallId"].as_str() {
                    assert_eq!(t["toolCallId"], tc_id);
                }
            }
            if expect_native {
                assert!(
                    tandrio_metas
                        .iter()
                        .any(|(u, _)| u["sessionUpdate"] == "subagent_update"),
                    "native negotiated connection must emit _meta.tandrio on subagent_update"
                );
            } else {
                assert!(
                    tandrio_metas
                        .iter()
                        .any(|(u, _)| matches!(
                            u["sessionUpdate"].as_str(),
                            Some("tool_call" | "tool_call_update")
                        ) && u["_meta"]["tandrio"]["toolCallId"].is_string()),
                    "fallback negotiated connection must emit _meta.tandrio with toolCallId on tool_call*"
                );
            }
        }
        h.shutdown_subagents().await.unwrap();
        r.gateway().lifecycle().close(&root).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agent_events_preserves_turn_id_for_late_background_output_and_replay() {
    use base64::Engine as _;
    use std::time::Duration;
    use tokio::time::timeout;
    use tokio_util::sync::CancellationToken;

    for (flavor, native) in [
        (ProtocolFlavor::V1, false),
        (ProtocolFlavor::V1, true),
        (ProtocolFlavor::V2, true),
    ] {
        let home = tempfile::tempdir().unwrap();
        let root_started = Arc::new(tokio::sync::Notify::new());
        let root_release = Arc::new(tokio::sync::Notify::new());
        let turn1_started = Arc::new(tokio::sync::Notify::new());
        let turn1_release = Arc::new(tokio::sync::Notify::new());
        let turn2_started = Arc::new(tokio::sync::Notify::new());
        let turn2_release = Arc::new(tokio::sync::Notify::new());

        let launched = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let parked = launched.clone();
        let restored = resume.clone();
        let rs = root_started.clone();
        let rr = root_release.clone();
        let t1s = turn1_started.clone();
        let t1r = turn1_release.clone();
        let t2s = turn2_started.clone();
        let t2r = turn2_release.clone();

        let count = AtomicUsize::new(0);
        let factory = Arc::new(Factory {
            catalogs: Mutex::new(vec![]),
            inner: acp::ShellSessionFactory::new(chat::SessionStorageLayout {
                root: home.path().into(),
            })
            .with_subagents()
            .with_route(test_route())
            .with_sampler_factory(move || {
                if count.fetch_add(1, Ordering::SeqCst) == 0 {
                    return sampler::scripted_handle(vec![sampler::ScriptedResponse::Gated {
                        started: rs.clone(),
                        release: rr.clone(),
                        events: vec![sampler::SamplingEvent::Completed {
                            request_id: String::new(),
                            response: protocol::ConversationResponse::assistant(
                                "ROOT ONLY",
                                vec![],
                            ),
                        }],
                    }])
                    .0;
                }
                sampler::scripted_handle(vec![
                    // Turn 1: launch background bash that waits for acp-release-turn1-bg
                    sampler::ScriptedResponse::Gated {
                        started: t1s.clone(),
                        release: t1r.clone(),
                        events: vec![sampler::SamplingEvent::Completed {
                            request_id: String::new(),
                            response: protocol::ConversationResponse::assistant(
                                "",
                                vec![protocol::ToolCall {
                                    id: "call-turn1-bg".into(),
                                    name: "bash".into(),
                                    arguments: json!({
                                        "command": "while [ ! -f acp-release-turn1-bg ]; do sleep 0.02; done; printf 'TURN1_BG_WITNESS\\n'",
                                        "block_until_ms": 0,
                                        "timeout": 30_000,
                                    })
                                    .to_string(),
                                }],
                            ),
                        }],
                    },
                    sampler::ScriptedResponse::AtRequestStart{started:parked.clone(),release:restored.clone(),response:Box::new(sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("turn1 done", vec![]),
                    }]))},
                    // Turn 2: gated before issuing a foreground bash tool call
                    sampler::ScriptedResponse::Gated {
                        started: t2s.clone(),
                        release: t2r.clone(),
                        events: vec![sampler::SamplingEvent::Completed {
                            request_id: String::new(),
                            response: protocol::ConversationResponse::assistant(
                                "",
                                vec![protocol::ToolCall {
                                    id: "call-turn2-fg".into(),
                                    name: "bash".into(),
                                    arguments: json!({
                                        "command": "printf 'TURN2_FG_WITNESS\\n'",
                                        "timeout": 30_000,
                                    })
                                    .to_string(),
                                }],
                            ),
                        }],
                    },
                    sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("turn2 done", vec![]),
                    }]),
                    sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("bg wake done", vec![]),
                    }]),
                ])
                .0
            }),
            handles: Mutex::new(vec![]),
            started: root_started.clone(),
            release: root_release.clone(),
        });

        let caps = if native {
            json!({"subagents":{},"_meta":{"tandrio":{"version":1,"agentEvents":{}}}})
        } else {
            json!({"session":{"subagents":{}},"_meta":{"tandrio":{"version":1,"agentEvents":{}}}})
        };

        let mut rig = AcpTestRig::start_with_factory(
            flavor,
            acp::ServerLimits::default(),
            factory.clone(),
            tempfile::tempdir().unwrap(),
        )
        .await;
        rig.set_client_capabilities(caps.clone());
        rig.initialize().await;

        let root = rig.open_session().await;
        let cwd = rig.cwd().to_path_buf();
        let root_prompt = rig
            .begin_call(
                "session/prompt",
                json!({"sessionId":root,"prompt":[{"type":"text","text":"root"}]}),
            )
            .await;
        timeout(Duration::from_secs(10), factory.started.notified())
            .await
            .expect("root sample starts");
        let h = factory.handles.lock().unwrap()[0].clone();
        let control = h.subagent_control().unwrap();
        let child = spawn_v2(&control, "turn 1 bg".into(), &CancellationToken::new())
            .await
            .unwrap();

        timeout(Duration::from_secs(10), turn1_started.notified())
            .await
            .expect("turn 1 starts");
        turn1_release.notify_one();
        let perm1 = permission_frame(&mut rig).await;
        rig.reply(
            perm1["id"].as_str().unwrap(),
            json!({"outcome":{"outcome":"selected","optionId":"allow-once"}}),
        )
        .await;

        timeout(Duration::from_secs(10), async {
            loop {
                tokio::select! { _=launched.notified()=>break, _=rig.collect()=>{} }
            }
        })
        .await
        .unwrap();
        h.tasks()
            .unwrap()
            .restore_child_service_for_test(&child.canonical_path);
        resume.notify_one();
        timeout(Duration::from_secs(15), async {
            loop {
                if control.snapshots().await.unwrap().iter().any(|s| {
                    s.session_id == child.agent_id && s.status == tools::AgentStatus::Completed
                }) {
                    break;
                }
                rig.collect().await;
            }
        })
        .await
        .expect("turn 1 finishes while background bash runs");

        let (turn1_source, _, _) = child_turn_source(&h, &child.agent_id).await;
        let turn1_id = turn1_source
            .owner
            .turn_id
            .clone()
            .expect("turn 1 prompt_id");

        let turn1_call_id = timeout(Duration::from_secs(10), async {
            loop {
                if let Some(id) = rig.trace().frames.iter().find_map(|frame| {
                    let u = &frame["params"]["update"];
                    (u["name"] == "bash"
                        && matches!(
                            u["sessionUpdate"].as_str(),
                            Some("tool_call" | "tool_call_update")
                        ))
                    .then(|| u["toolCallId"].as_str().map(str::to_owned))
                    .flatten()
                }) {
                    break id;
                }
                rig.collect().await;
            }
        })
        .await
        .expect("turn 1 bash tool_call");

        // Start turn 2 and park while turn 2 is active (child.turn = turn2_id).
        send_v2(
            &control,
            &child.canonical_path,
            "turn 2 fg".into(),
            tools::AgentMessageMode::Queue,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        timeout(Duration::from_secs(10), turn2_started.notified())
            .await
            .expect("turn 2 active");

        let turn2_id = timeout(Duration::from_secs(10), async {
            loop {
                rig.collect().await;
                let (src, _, _) = child_turn_source(&h, &child.agent_id).await;
                if let Some(tid) = src.owner.turn_id {
                    if tid != turn1_id {
                        break tid;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("turn 2 acpChildAssociation recorded before releasing turn 1 background bash");

        // Release turn 1's background bash WHILE turn 2 is active!
        let late_start = rig.trace().frames.len();
        std::fs::write(cwd.join("acp-release-turn1-bg"), b"").unwrap();
        let is_late_t1_bg = |frame: &serde_json::Value, is_v2: bool| {
            let u = &frame["params"]["update"];
            if is_v2 {
                u["sessionUpdate"] == "terminal_output_chunk"
                    && u["terminalId"] == format!("agent-owned:{turn1_call_id}")
                    && u["data"].as_str().is_some_and(|d| {
                        base64::engine::general_purpose::STANDARD
                            .decode(d)
                            .ok()
                            .as_deref()
                            == Some(b"TURN1_BG_WITNESS\n")
                    })
            } else {
                u["sessionUpdate"] == "tool_call_update"
                    && u["toolCallId"] == turn1_call_id
                    && u["content"].as_array().is_some_and(|items| {
                        items
                            .iter()
                            .any(|item| item["content"]["text"] == "TURN1_BG_WITNESS\n")
                    })
            }
        };
        timeout(Duration::from_secs(10), async {
            loop {
                if rig.trace().frames[late_start..]
                    .iter()
                    .any(|frame| is_late_t1_bg(frame, flavor == ProtocolFlavor::V2))
                {
                    break;
                }
                rig.collect().await;
            }
        })
        .await
        .expect("late background output arrives during turn 2");

        // Now complete turn 2's foreground bash.
        let turn2_start = rig.trace().frames.len();
        turn2_release.notify_one();
        let perm2 = timeout(Duration::from_secs(5), async {
            loop {
                let _ = rig.collect().await;
                if let Some(v) = rig.trace().frames[turn2_start..]
                    .iter()
                    .find(|v| v["method"] == "session/request_permission")
                {
                    break v.clone();
                }
            }
        })
        .await
        .expect("turn 2 permission frame");
        rig.reply(
            perm2["id"].as_str().unwrap(),
            json!({"outcome":{"outcome":"selected","optionId":"allow-once"}}),
        )
        .await;
        timeout(Duration::from_secs(15), async {
            loop {
                if control.snapshots().await.unwrap().iter().any(|s| {
                    s.session_id == child.agent_id && s.status == tools::AgentStatus::Completed
                }) {
                    break;
                }
                rig.collect().await;
            }
        })
        .await
        .expect("turn 2 finishes");

        root_release.notify_one();
        let root_resp = rig.wait_id(&root_prompt).await;
        assert!(root_resp.get("result").is_some(), "{root_resp}");

        let turn2_call_id = timeout(Duration::from_secs(10), async {
            loop {
                if let Some(id) = rig.trace().frames[turn2_start..].iter().find_map(|frame| {
                    let u = &frame["params"]["update"];
                    (u["name"] == "bash"
                        && matches!(
                            u["sessionUpdate"].as_str(),
                            Some("tool_call" | "tool_call_update")
                        )
                        && u["toolCallId"]
                            .as_str()
                            .is_some_and(|id| id != turn1_call_id))
                    .then(|| u["toolCallId"].as_str().map(str::to_owned))
                    .flatten()
                }) {
                    break id;
                }
                rig.collect().await;
            }
        })
        .await
        .expect("turn 2 tool_call observed");
        assert_ne!(turn1_call_id, turn2_call_id);

        let completed_frame_for = |frames: &[serde_json::Value], tool_call_id: &str| {
            frames
                .iter()
                .find(|frame| {
                    let u = &frame["params"]["update"];
                    u["sessionUpdate"] == "tool_call_update"
                        && u["toolCallId"] == tool_call_id
                        && u["status"] == "completed"
                })
                .cloned()
                .unwrap_or_else(|| panic!("missing completed tool_call_update for {tool_call_id}"))
        };

        // 1. Live wire assertions: turn 1 stays turn1_id (including late V1 output during turn 2),
        //    and turn 2 uses turn2_id.
        let live_t1_done = completed_frame_for(&rig.trace().frames[..late_start], &turn1_call_id);
        assert_eq!(
            live_t1_done["params"]["update"]["_meta"]["tandrio"]["turnId"], turn1_id,
            "live turn 1 update must keep turn 1 turnId: {live_t1_done}"
        );
        if flavor == ProtocolFlavor::V1 {
            let live_t1_late = rig.trace().frames[late_start..]
                .iter()
                .find(|frame| is_late_t1_bg(frame, false))
                .cloned()
                .expect("live late V1 background tool_call_update");
            assert_eq!(
                live_t1_late["params"]["update"]["_meta"]["tandrio"]["turnId"], turn1_id,
                "live late background output arriving in turn 2 must keep turn 1 turnId: {live_t1_late}"
            );
        }
        let live_t2_done = completed_frame_for(&rig.trace().frames[turn2_start..], &turn2_call_id);
        assert_eq!(
            live_t2_done["params"]["update"]["_meta"]["tandrio"]["turnId"], turn2_id,
            "live turn 2 update must keep turn 2 turnId: {live_t2_done}"
        );

        h.shutdown_subagents().await.unwrap();
        rig.gateway().lifecycle().close(&root).await.unwrap();

        // 2. Journal replay assertions: session/load restores per-frame turnIds verbatim.
        let mut restored = AcpTestRig::start_with_factory(
            flavor,
            acp::ServerLimits::default(),
            factory.clone(),
            tempfile::tempdir().unwrap(),
        )
        .await;
        restored.set_client_capabilities(caps);
        restored.initialize().await;
        let load_start = restored.trace().frames.len();
        let (replay_method, replay_params) = match flavor {
            ProtocolFlavor::V1 => (
                "session/load",
                json!({"sessionId":root,"cwd":cwd,"mcpServers":[]}),
            ),
            ProtocolFlavor::V2 => (
                "session/resume",
                json!({"sessionId":root,"cwd":cwd,"mcpServers":[],"replayFrom":{"type":"start"}}),
            ),
        };
        let load_resp = restored.call(replay_method, replay_params).await;
        assert!(load_resp.get("result").is_some(), "{load_resp}");
        let replay_frames = &restored.trace().frames[load_start..];
        let replay_t1_done = completed_frame_for(replay_frames, &turn1_call_id);
        assert_eq!(
            replay_t1_done["params"]["update"]["_meta"]["tandrio"]["turnId"], turn1_id,
            "replayed turn 1 update must keep turn 1 turnId: {replay_t1_done}"
        );
        if flavor == ProtocolFlavor::V1 {
            let replay_t1_late = replay_frames
                .iter()
                .find(|frame| is_late_t1_bg(frame, false))
                .cloned()
                .expect("replayed late V1 background tool_call_update");
            assert_eq!(
                replay_t1_late["params"]["update"]["_meta"]["tandrio"]["turnId"], turn1_id,
                "replayed late V1 background update must keep turn 1 turnId: {replay_t1_late}"
            );
        }
        let replay_t2_done = completed_frame_for(replay_frames, &turn2_call_id);
        assert_eq!(
            replay_t2_done["params"]["update"]["_meta"]["tandrio"]["turnId"], turn2_id,
            "replayed turn 2 update must keep turn 2 turnId: {replay_t2_done}"
        );
        let close_resp = restored
            .call("session/close", json!({"sessionId":root}))
            .await;
        assert!(close_resp.get("result").is_some(), "{close_resp}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_fallback_history_only_grandchild_replay_attaches_tandrio_meta() {
    let (mut origin, factory, root, cwd) = completed_child_history(ProtocolFlavor::V1, false).await;
    let history = factory.handles.lock().unwrap()[0].session_path();
    let root_store = shell::SubagentStore::open(&history).unwrap();
    let meta = std::fs::read_dir(root_store.directory())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| {
            p.to_string_lossy().ends_with(".meta.json")
                && !p.to_string_lossy().ends_with(".jsonl.meta.json")
        })
        .unwrap();
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(meta).unwrap()).unwrap();
    let parent_path =
        std::path::PathBuf::from(record["snapshot"]["session_path"].as_str().unwrap());
    let leaf_store = shell::SubagentStore::open(&parent_path).unwrap();
    let (_, leaf_path) = chat::create_session_file(leaf_store.directory()).unwrap();
    let leaf_chat = chat::ChatStateHandle::spawn(leaf_path.clone(), "leaf history".into())
        .await
        .unwrap();
    leaf_chat
        .push_user_message("leaf input".into())
        .await
        .unwrap();
    leaf_chat
        .push_item(protocol::ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "leaf-call-1".into(),
                name: "custom_probe".into(),
                arguments: "{}".into(),
            }],
        ))
        .await
        .unwrap();
    leaf_chat
        .push_item(protocol::ConversationItem::tool_result(
            "leaf-call-1".to_string(),
            "leaf-call-output".to_string(),
        ))
        .await
        .unwrap();
    leaf_chat
        .push_item(protocol::ConversationItem::assistant(
            "leaf final summary",
            vec![],
        ))
        .await
        .unwrap();
    leaf_chat.shutdown_history().await.unwrap();

    let leaf_id = "cccccccccccccccccccccccccccccccc";
    let parent_sid = parent_path.file_stem().unwrap().to_str().unwrap();
    let canonical = format!(
        "{}/leaf",
        record["canonical_path"].as_str().unwrap_or("/root/child")
    );
    record["session_id"] = json!(leaf_id);
    record["parent_session_id"] = json!(parent_sid);
    record["canonical_path"] = json!(canonical);
    record["task_name"] = json!("leaf");
    record["depth"] = json!(2);
    record["history_only"] = json!(true);
    record["resumable"] = json!(false);
    record["snapshot"]["session_id"] = json!(leaf_id);
    record["snapshot"]["parent_session_id"] = json!(parent_sid);
    record["snapshot"]["canonical_path"] = json!(canonical);
    record["snapshot"]["task_name"] = json!("leaf");
    record["snapshot"]["session_path"] = json!(leaf_path);
    record["snapshot"]["task_line"] = json!("history-only leaf");
    record["snapshot"]["resident"] = json!(false);
    record["snapshot"]["resumable"] = json!(false);
    std::fs::write(
        leaf_store.directory().join(format!("{leaf_id}.meta.json")),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();

    // 1. V1 fallback client WITH `_meta.tandrio.agentEvents`: both declaration AND every
    //    history-only grandchild transcript frame must carry `_meta.tandrio`.
    let mut restored = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory.clone(),
        tempfile::tempdir().unwrap(),
    )
    .await;
    restored.set_client_capabilities(json!({"_meta":{"tandrio":{"version":1,"agentEvents":{}}}}));
    restored.initialize().await;
    let load_start = restored.trace().frames.len();
    let load_resp = restored
        .call(
            "session/load",
            json!({"sessionId":root,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    assert!(load_resp.get("result").is_some(), "{load_resp}");

    let replay_updates: Vec<&serde_json::Value> = restored.trace().frames[load_start..]
        .iter()
        .filter_map(|f| f.pointer("/params/update"))
        .collect();
    let leaf_decl = replay_updates
        .iter()
        .copied()
        .find(|u| u["sessionUpdate"] == "tool_call" && u["title"] == "history-only leaf")
        .expect("history-only leaf declaration frame");
    let leaf_wire = leaf_decl["toolCallId"].as_str().unwrap();
    assert_eq!(leaf_decl["_meta"]["tandrio"]["version"], 1);
    assert_eq!(leaf_decl["_meta"]["tandrio"]["agentPath"], canonical);
    assert_eq!(leaf_decl["_meta"]["tandrio"]["rootSessionId"], root);
    assert_eq!(leaf_decl["_meta"]["tandrio"]["parentSessionId"], parent_sid);
    assert_eq!(leaf_decl["_meta"]["tandrio"]["sessionId"], leaf_id);
    assert_eq!(leaf_decl["_meta"]["tandrio"]["toolCallId"], leaf_wire);

    let history_prefix = format!("{leaf_wire}-history-tool-");
    let leaf_tool_frames: Vec<&&serde_json::Value> = replay_updates
        .iter()
        .filter(|u| {
            u["toolCallId"]
                .as_str()
                .is_some_and(|id| id.starts_with(&history_prefix))
        })
        .collect();
    assert!(
        leaf_tool_frames.len() >= 2,
        "expected replayed tool_call and tool_call_update for history-only leaf: {replay_updates:#?}"
    );
    for frame in &leaf_tool_frames {
        let tandrio = &frame["_meta"]["tandrio"];
        assert_eq!(tandrio["version"], 1, "missing version on {frame}");
        assert_eq!(
            tandrio["agentPath"], canonical,
            "missing agentPath on {frame}"
        );
        assert_eq!(
            tandrio["rootSessionId"], root,
            "missing rootSessionId on {frame}"
        );
        assert_eq!(
            tandrio["parentSessionId"], parent_sid,
            "missing parentSessionId on {frame}"
        );
        assert_eq!(
            tandrio["sessionId"], leaf_id,
            "missing sessionId on {frame}"
        );
        assert_eq!(
            tandrio["toolCallId"], frame["toolCallId"],
            "mismatched toolCallId on {frame}"
        );
    }
    let leaf_text_update = replay_updates
        .iter()
        .copied()
        .find(|u| {
            u["sessionUpdate"] == "tool_call_update"
                && u["toolCallId"] == leaf_wire
                && u.to_string().contains("leaf final summary")
        })
        .expect("history-only leaf assistant text update");
    assert_eq!(leaf_text_update["_meta"]["tandrio"]["agentPath"], canonical);
    assert_eq!(leaf_text_update["_meta"]["tandrio"]["sessionId"], leaf_id);
    assert_eq!(
        leaf_text_update["_meta"]["tandrio"]["toolCallId"],
        leaf_wire
    );
    assert!(restored
        .call("session/close", json!({"sessionId":root}))
        .await
        .get("result")
        .is_some());

    // 2. V1 fallback client WITHOUT `agentEvents`: `_meta.tandrio` must be omitted.
    let no_events_start = origin.trace().frames.len();
    let reload_plain = origin
        .call(
            "session/load",
            json!({"sessionId":root,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    assert!(reload_plain.get("result").is_some(), "{reload_plain}");
    assert!(origin.trace().frames[no_events_start..]
        .iter()
        .all(|f| f.pointer("/params/update/_meta/tandrio").is_none()));
    assert!(origin
        .call("session/close", json!({"sessionId":root}))
        .await
        .get("result")
        .is_some());
}
