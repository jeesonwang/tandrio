//! Private real duplex/SDK fixtures. No manual Observed/PASS or synthetic replies.
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use acp::ProtocolFlavor;
use protocol::{ConversationItem, ConversationResponse, StopReason};
use sampler::{EndpointUpdate, SamplingEvent, ScriptedResponse};
use serde_json::{json, Value};
use tokio::sync::Notify;

use crate::method_executor::{await_response_written, Direction, RpcId, RpcLedger};
use crate::method_executor::{
    AfterCommitEvidence, AfterCommitFailure, AfterCommitPrefix, AfterCommitReply,
    AfterCommitStates, BeforeInsertEvidence, BeforeInsertFailure, BeforeInsertReply, BusyForkCase,
    BusyForkSnapshot, Dimension, EvidenceError, ExecutionCoverage, MethodKey, Observed,
    PromptRejectionCase, PromptRig, PromptSuccessCase, PromptSuccessSnapshot,
};

pub(crate) const WAIT: Duration = Duration::from_secs(10);

pub(crate) struct Scene {
    pub(crate) rig: PromptRig,
    flavor: ProtocolFlavor,
    pub(crate) ledger: RpcLedger,
    received: usize,
    sequence: usize,
    sent: Vec<Value>,
    written: Vec<Value>,
}

impl Scene {
    pub(crate) async fn start(flavor: ProtocolFlavor, script: Vec<ScriptedResponse>) -> Self {
        let rig = PromptRig::start(flavor, script, route()).await;
        Self::start_with_rig(flavor, rig).await
    }
    async fn start_isolated_v1(script: Vec<ScriptedResponse>) -> Self {
        let rig = PromptRig::start_isolated_v1(script, route()).await;
        Self::start_with_rig(ProtocolFlavor::V1, rig).await
    }
    async fn start_with_rig(flavor: ProtocolFlavor, rig: PromptRig) -> Self {
        let mut scene = Self {
            rig,
            flavor,
            ledger: RpcLedger::default(),
            received: 0,
            sequence: 0,
            sent: Vec::new(),
            written: Vec::new(),
        };
        let params = match flavor {
            ProtocolFlavor::V1 => {
                json!({"protocolVersion":1,"clientInfo":{"name":"prompt-cancel-evidence","version":"1"},"clientCapabilities":{}})
            }
            ProtocolFlavor::V2 => {
                json!({"protocolVersion":2,"info":{"name":"prompt-cancel-evidence","version":"1"},"capabilities":{}})
            }
        };
        let initialized = scene.call("initialize", params).await;
        assert_eq!(initialized["result"]["protocolVersion"], flavor.version());
        scene
    }
    fn ingest(&mut self) {
        let trace = self.rig.trace();
        for frame in &trace.frames[self.received..] {
            self.ledger.observe(Direction::AgentToClient, frame.clone());
        }
        self.received = trace.frames.len();
    }
    pub(crate) async fn send(&mut self, frame: Value) {
        self.rig.send_value(frame.clone()).await;
        self.ledger.observe(Direction::ClientToAgent, frame.clone());
        self.sent.push(frame);
    }
    pub(crate) async fn begin(&mut self, id: &RpcId, method: &str, params: Value) {
        self.send(json!({"jsonrpc":"2.0","id":id.value(),"method":method,"params":params}))
            .await;
    }
    pub(crate) async fn response(&mut self, id: &RpcId) -> Value {
        let result = tokio::time::timeout(WAIT, async {
            loop {
                if let Some(response) = frames(&self.rig.trace().frames).into_iter().find(|frame| {
                    frame.get("id") == Some(&id.value())
                        && (frame.get("result").is_some() || frame.get("error").is_some())
                }) {
                    break response.clone();
                }
                self.rig.receive_frames().await;
                self.ingest();
                assert!(!self.rig.trace().closed, "EOF waiting for typed {id:?}");
            }
        })
        .await;
        assert!(
            result.is_ok(),
            "typed response timeout id={id:?} trace={}",
            json!(self.rig.trace().frames)
        );
        let response = result.unwrap();
        self.ingest();
        await_response_written(&self.rig.gateway(), id)
            .await
            .unwrap_or_else(|error| {
                panic!("actual SDK Written id={id:?} response={response} error={error:?}")
            });
        let typed: agent_client_protocol_schema::v1::RequestId =
            serde_json::from_value(id.value()).unwrap();
        let key = agent_client_protocol::response_admit_key(&typed);
        let control = self.rig.gateway().control();
        let ticket = control
            .admitted_response(&key)
            .expect("same real typed ticket");
        let flush = control.ticket_flush(ticket).expect("same physical flush");
        self.written
            .push(json!({"id":id.value(),"sdkKey":key,"ticket":ticket.id,"flush":flush}));
        response
    }
    pub(crate) async fn call(&mut self, method: &str, params: Value) -> Value {
        self.sequence += 1;
        let id = RpcId::String(format!("prompt-cancel-{}", self.sequence));
        self.begin(&id, method, params).await;
        self.response(&id).await
    }
    pub(crate) async fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({"jsonrpc":"2.0","method":method,"params":params}))
            .await;
    }
    pub(crate) async fn input_barrier(&mut self) {
        // The locked SDK finishes dispatching the preceding input before it
        // reads this request. A real response observes that boundary.
        let reply = self.call("session/list", json!({})).await;
        assert!(reply["result"]["sessions"].is_array(), "{reply}");
    }
    pub(crate) async fn open(&mut self) -> String {
        let reply = self
            .call("session/new", json!({"cwd":self.rig.cwd(),"mcpServers":[]}))
            .await;
        reply["result"]["sessionId"]
            .as_str()
            .expect("actual session (session/new failed)")
            .into()
    }
    pub(crate) fn path(&self, session: &str) -> PathBuf {
        self.rig
            .gateway()
            .lifecycle()
            .session(session)
            .unwrap()
            .handle()
            .session_path()
    }
    pub(crate) async fn users(&self, session: &str, text: &str) -> usize {
        let cell = self.rig.gateway().lifecycle().session(session).unwrap();
        tokio::time::timeout(WAIT, cell.handle().items())
            .await
            .expect("users snapshot timed out")
            .unwrap()
            .iter()
            .filter(|row| matches!(row, ConversationItem::User(user) if user.content == text))
            .count()
    }
    pub(crate) async fn user_message_id(&self, session: &str, text: &str) -> String {
        let cell = self.rig.gateway().lifecycle().session(session).unwrap();
        let history = tokio::time::timeout(WAIT, cell.handle().items())
            .await
            .expect("user message snapshot timed out")
            .unwrap();
        let user = history
            .iter()
            .find_map(|row| match row {
                ConversationItem::User(user) if user.content == text => Some(user),
                _ => None,
            })
            .expect("actual inserted user");
        user.client_message
            .as_ref()
            .expect("durable client identity")
            .message_id
            .clone()
    }
    pub(crate) async fn idle(&mut self, session: &str, start: usize, reason: &str) -> Value {
        let found = tokio::time::timeout(WAIT, async {
            loop {
                if let Some(frame) =
                    frames(&self.rig.trace().frames[start..])
                        .into_iter()
                        .find(|frame| {
                            frame["method"] == "session/update"
                                && frame["params"]["sessionId"] == session
                                && frame["params"]["update"]["sessionUpdate"] == "state_update"
                                && frame["params"]["update"]["state"] == "idle"
                        })
                {
                    break frame.clone();
                }
                self.rig.receive_frames().await;
                self.ingest();
                assert!(!self.rig.trace().closed, "EOF before idle");
            }
        })
        .await
        .expect("actual idle notification");
        assert_eq!(found["params"]["update"]["stopReason"], reason, "{found}");
        // The complete specific idle frame was read from the actual client
        // stream. notification_ticket() is only the global latest ticket; it
        // cannot attribute a flush to this frame. Exact idle flush remains OPEN.
        found
    }
    pub(crate) async fn owners_idle(&self, session: &str) {
        self.rig
            .wait_sampler_idle()
            .await
            .expect("actual sampler owner retired");
        tokio::time::timeout(WAIT, async {
            loop {
                let gateway = self.rig.gateway();
                let cell = gateway.lifecycle().session(session).unwrap();
                // pending_prompt_leases is derived from running_turn, not an independent join.
                if cell.handle().running_turn().is_none() && gateway.pending_prompt_leases() == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("foreground owner retired after observed terminal frame");
        assert_eq!(self.rig.gateway().pending_reverse_requests(), 0);
    }
    pub(crate) async fn successful_followup(&mut self, session: &str) {
        let start = self.rig.trace().frames.len();
        let result = self
            .call("session/prompt", prompt(session, "NEXT_REAL_TURN"))
            .await;
        assert!(result.get("error").is_none(), "{result}");
        if self.flavor == ProtocolFlavor::V1 {
            assert_eq!(result["result"]["stopReason"], "end_turn");
        } else {
            assert!(result["result"]["messageId"]
                .as_str()
                .is_some_and(|id| !id.is_empty()));
            self.idle(session, start, "end_turn").await;
        }
        self.owners_idle(session).await;
        assert_eq!(self.users(session, "NEXT_REAL_TURN").await, 1);
    }
    pub(crate) async fn finish(mut self, session: &str, persisted: &[(&str, usize)]) {
        self.finish_in_place(session, persisted).await;
    }
    async fn finish_in_place(&mut self, session: &str, persisted: &[(&str, usize)]) {
        self.finish_checked(session, persisted).await;
        println!(
            "UNREGISTERED_PROMPT_CANCEL_EVIDENCE={}",
            json!({
                "version":self.flavor.version(),"connection":format!("{:?}",self.rig.gateway().connection_id()),
                "clientToAgent":self.sent,"agentToClient":self.rig.trace().frames,"responseWritten":self.written,
                "closedJsonlUsers":persisted,"samplerSubmits":self.rig.sampler_counts().submits,
                "pendingPromptLeases":self.rig.gateway().pending_prompt_leases(),
                "pendingReverseRequests":self.rig.gateway().pending_reverse_requests(),
                "matrixComplete":false
            })
        );
    }
    async fn finish_checked(&mut self, session: &str, persisted: &[(&str, usize)]) {
        let path = self.path(session);
        let closed = self
            .call("session/close", json!({"sessionId":session}))
            .await;
        assert!(closed.get("result").is_some(), "{closed}");
        assert_eq!(self.rig.session_count(), 0);
        let jsonl = std::fs::read_to_string(path).unwrap();
        let rows = jsonl
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        for (body, count) in persisted {
            assert_eq!(
                rows.iter()
                    .filter(|row| row["type"] == "user" && row["content"] == *body)
                    .count(),
                *count,
                "actual closed JSONL user body={body}"
            );
        }
        self.rig.close_client().await;
        tokio::time::timeout(WAIT, async {
            while !self.rig.trace().closed {
                self.rig.collect().await;
                self.ingest();
            }
        })
        .await
        .expect("actual peer EOF");
        self.ingest();
        let control = self.rig.gateway().control();
        let termination = tokio::time::timeout(WAIT, control.wait_termination())
            .await
            .expect("actual SDK termination");
        assert_eq!(
            termination,
            agent_client_protocol::TransportTermination::Closed
        );
        self.ledger.validate().unwrap();
    }
}

pub(crate) async fn before_insert() -> BeforeInsertEvidence {
    eprintln!("TASK7AS_STAGE=START");
    let mut scene = Scene::start(ProtocolFlavor::V2, vec![done("NEXT_REAL_REPLY")]).await;
    let session = scene.open().await;
    let before = success_snapshot(&scene, &session).await;
    let id = RpcId::Number(i64::MIN);
    eprintln!("TASK7AS_STAGE=BEFORE_READY");
    // Existing SDK batch cancellation seam; no claim of arbitrary batch method order.
    scene.send(json!([
        {"jsonrpc":"2.0","id":id.value(),"method":"session/prompt","params":prompt(&session,"MUST_NOT_BE_INSERTED")},
        {"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":id.value()}}
    ])).await;
    let rejected = scene.response(&id).await;
    assert_eq!(rejected["error"]["code"], -32800, "{rejected}");
    eprintln!("TASK7AS_STAGE=ORIGINAL_RESPONSE");
    assert!(
        BeforeInsertReply::capture(
            &scene.rig,
            &scene.ledger,
            &RpcId::String(i64::MIN.to_string())
        )
        .await
        .is_err(),
        "typed id control"
    );
    let reply = BeforeInsertReply::capture(&scene.rig, &scene.ledger, &id)
        .await
        .expect("actual live reply witness");
    eprintln!("TASK7AS_STAGE=LIVE_WITNESS");
    assert_eq!(scene.users(&session, "MUST_NOT_BE_INSERTED").await, 0);
    assert_eq!(scene.rig.sampler_counts().submits, 0);
    scene.owners_idle(&session).await;
    let settled = success_snapshot(&scene, &session).await;
    eprintln!("TASK7AS_STAGE=SETTLED");
    scene.successful_followup(&session).await;
    let next = success_snapshot(&scene, &session).await;
    eprintln!("TASK7AS_STAGE=FOLLOWUP");
    scene
        .finish_in_place(
            &session,
            &[("MUST_NOT_BE_INSERTED", 0), ("NEXT_REAL_TURN", 1)],
        )
        .await;
    eprintln!("TASK7AS_STAGE=CLOSED");
    assert!(
        BeforeInsertReply::capture(&scene.rig, &scene.ledger, &id)
            .await
            .is_err(),
        "post-close capture control"
    );
    scene
        .rig
        .retire_before_insert_sampler_observer()
        .await
        .expect("before-insert recorder retirement");
    tokio::time::timeout(WAIT, async {
        loop {
            if scene
                .rig
                .prompt_retired_snapshot(&session)
                .unwrap()
                .all_owners_and_credits_retired()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("before-insert observable retirement");
    eprintln!("TASK7AS_STAGE=RETIRED");
    // Only the settled snapshot changes; the witness and other snapshots are identical.
    match BeforeInsertEvidence::validate(
        &scene.rig,
        &scene.ledger,
        reply.clone(),
        &before,
        &next,
        &next,
    )
    .await
    {
        Err(BeforeInsertFailure::SamplerCounts) => {}
        Err(reason) => panic!("TASK7AS_REASON={reason:?}"),
        Ok(_) => panic!("TASK7AS_NEGATIVE_ACCEPTED"),
    }
    assert!(
        BeforeInsertEvidence::rejects_history_and_written_controls(
            &scene.rig,
            &scene.ledger,
            &reply,
            &before,
            &settled,
            &next,
        )
        .await,
        "TASK7AS_HISTORY_OR_WRITTEN_CONTROL_FAILED"
    );
    eprintln!("TASK7AS_STAGE=NEGATIVE_CONTROLS");
    let proof = match BeforeInsertEvidence::validate(
        &scene.rig,
        &scene.ledger,
        reply,
        &before,
        &settled,
        &next,
    )
    .await
    {
        Ok(proof) => proof,
        Err(reason) => panic!("TASK7AS_REASON={reason:?}"),
    };
    eprintln!("TASK7AS_STAGE=VALIDATED");
    proof
}

struct ReleasePrefix(chat::client_insert_fault::PrefixPause);
impl Drop for ReleasePrefix {
    fn drop(&mut self) {
        self.0.release();
    }
}

pub(crate) async fn after_commit() -> AfterCommitEvidence {
    eprintln!("TASK7AS_AFTER_STAGE=START");
    let (blocked, started, release) = gated();
    let mut scene = Scene::start(ProtocolFlavor::V2, vec![blocked, done("NEXT_REAL_REPLY")]).await;
    let session = scene.open().await;
    let before = success_snapshot(&scene, &session).await;
    let mut foreign = Scene::start(ProtocolFlavor::V2, Vec::new()).await;
    let foreign_session = foreign.open().await;
    let foreign_before = success_snapshot(&foreign, &foreign_session).await;
    let mut older = Scene::start(ProtocolFlavor::V1, Vec::new()).await;
    let older_session = older.open().await;
    let older_before = success_snapshot(&older, &older_session).await;
    let pause = ReleasePrefix(chat::client_insert_fault::arm_prefix_pause(
        &scene.path(&session),
    ));
    let id = RpcId::Number(i64::MAX);
    let start = scene.rig.trace().frames.len();
    scene
        .begin(
            &id,
            "session/prompt",
            prompt(&session, "COMMITTED_RPC_CANCEL"),
        )
        .await;
    tokio::time::timeout(WAIT, pause.0.wait_entered())
        .await
        .expect("real persisted prefix before response");
    scene
        .notify("$/cancel_request", json!({"requestId":id.value()}))
        .await;
    scene.input_barrier().await;
    assert!(
        matches!(
            AfterCommitPrefix::capture(
                &scene.rig,
                &scene.ledger,
                &RpcId::String(i64::MAX.to_string()),
                &before
            )
            .await,
            Err(EvidenceError::LiveInputNotProven)
        ),
        "typed id control"
    );
    let prefix = AfterCommitPrefix::capture(&scene.rig, &scene.ledger, &id, &before)
        .await
        .expect("actual durable prefix and original pending response");
    assert!(matches!(
        AfterCommitPrefix::capture(&older.rig, &older.ledger, &id, &older_before).await,
        Err(EvidenceError::WrongProtocolFlavor)
    ));
    assert!(matches!(
        AfterCommitReply::capture(&foreign.rig, &scene.ledger, &prefix).await,
        Err(EvidenceError::WrongConnection)
    ));
    assert!(prefix.rejects_duplicate_user_control(&before));
    assert!(
        AfterCommitReply::capture(&scene.rig, &scene.ledger, &prefix)
            .await
            .is_err(),
        "original response is not admitted before release"
    );
    eprintln!("TASK7AS_AFTER_STAGE=PREFIX");
    pause.0.release();
    let receipt = scene.response(&id).await;
    assert!(
        receipt["result"]["messageId"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "{receipt}"
    );
    let reply = AfterCommitReply::capture(&scene.rig, &scene.ledger, &prefix)
        .await
        .expect("same original response and physical Written");
    entered(&started).await;
    assert_eq!(scene.rig.sampler_counts().active_requests, 1);
    assert_eq!(scene.users(&session, "COMMITTED_RPC_CANCEL").await, 1);
    assert_eq!(
        receipt["result"]["messageId"],
        scene
            .user_message_id(&session, "COMMITTED_RPC_CANCEL")
            .await
    );
    let active = tokio::time::timeout(WAIT, scene.rig.prompt_success_snapshot(&session))
        .await
        .expect("active snapshot timed out")
        .expect("actual active snapshot");
    assert!(matches!(
        AfterCommitEvidence::validate_cancel_input(&scene.rig, &prefix),
        Err(AfterCommitFailure::Cancel)
    ));
    assert!(matches!(
        AfterCommitEvidence::validate_cancelled_idle(&scene.rig, &prefix, &active, &active),
        Err(AfterCommitFailure::Cancel)
    ));
    eprintln!("TASK7AS_AFTER_STAGE=ACTIVE");
    scene
        .notify("session/cancel", json!({"sessionId":session}))
        .await;
    scene.idle(&session, start, "cancelled").await;
    scene.owners_idle(&session).await;
    let settled = success_snapshot(&scene, &session).await;
    assert!(AfterCommitEvidence::validate_cancel_input(&scene.rig, &prefix).is_ok());
    assert!(
        AfterCommitEvidence::validate_cancelled_idle(&scene.rig, &prefix, &active, &settled)
            .is_ok()
    );
    release.notify_one();
    eprintln!("TASK7AS_AFTER_STAGE=SETTLED");
    scene.successful_followup(&session).await;
    let next = success_snapshot(&scene, &session).await;
    assert!(matches!(
        AfterCommitEvidence::validate_retirement(&scene.rig, &prefix, &next),
        Err(AfterCommitFailure::Retired)
    ));
    eprintln!("TASK7AS_AFTER_STAGE=FOLLOWUP");
    scene
        .finish_in_place(
            &session,
            &[("COMMITTED_RPC_CANCEL", 1), ("NEXT_REAL_TURN", 1)],
        )
        .await;
    eprintln!("TASK7AS_AFTER_STAGE=CLOSED");
    assert!(
        AfterCommitReply::capture(&scene.rig, &scene.ledger, &prefix)
            .await
            .is_err(),
        "post-close capture control"
    );
    // The session and transport are gone, but the real sampler observer still
    // owns content credit. Isolate that condition before dropping the observer.
    tokio::time::timeout(WAIT, async {
        loop {
            let counts = scene
                .rig
                .prompt_retired_snapshot(&session)
                .unwrap()
                .retirement_counts();
            if counts[..4].iter().all(|count| *count == 0)
                && counts[4] > 0
                && counts[5..9].iter().all(|count| *count == 0)
                && counts[9] == 2
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("actual retained observer credit after close");
    assert!(matches!(
        AfterCommitEvidence::validate_retirement(&scene.rig, &prefix, &next),
        Err(AfterCommitFailure::Retired)
    ));
    scene
        .rig
        .retire_completed_sampler_observer()
        .await
        .expect("observer retirement");
    tokio::time::timeout(WAIT, async {
        loop {
            if scene
                .rig
                .prompt_retired_snapshot(&session)
                .unwrap()
                .all_owners_and_credits_retired()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("observable retirement");
    assert!(AfterCommitEvidence::validate_retirement(&scene.rig, &prefix, &next).is_ok());
    eprintln!("TASK7AS_AFTER_STAGE=RETIRED");
    let other = reply
        .with_barrier_written_for_control(&scene.rig, &prefix)
        .await
        .expect("real barrier receipt control");
    let states = AfterCommitStates {
        before: &before,
        active: &active,
        settled: &settled,
        next: &next,
    };
    assert!(
        matches!(
            AfterCommitEvidence::validate(
                &scene.rig,
                &scene.ledger,
                prefix.clone(),
                other,
                states,
            )
            .await,
            Err(AfterCommitFailure::RigBoundary)
        ),
        "another response receipt must not establish the original Written"
    );
    assert!(
        matches!(
            AfterCommitEvidence::validate(
                &scene.rig,
                &scene.ledger,
                prefix.clone(),
                reply.clone(),
                AfterCommitStates {
                    active: &settled,
                    ..states
                },
            )
            .await,
            Err(AfterCommitFailure::ActiveState)
        ),
        "inactive snapshot control"
    );
    let wrong_session = prefix
        .with_foreign_session_for_control(&foreign_before)
        .expect("actual foreign session control");
    assert!(matches!(
        AfterCommitEvidence::validate(
            &scene.rig,
            &scene.ledger,
            wrong_session,
            reply.clone(),
            states
        )
        .await,
        Err(AfterCommitFailure::Identity)
    ));
    let wrong_message = prefix
        .with_followup_message_for_control(&scene.rig, &scene.ledger, &settled)
        .expect("actual followup message control");
    assert!(matches!(
        AfterCommitEvidence::validate(
            &scene.rig,
            &scene.ledger,
            wrong_message,
            reply.clone(),
            states
        )
        .await,
        Err(AfterCommitFailure::ActiveState)
    ));
    eprintln!("TASK7AS_AFTER_STAGE=NEGATIVE_CONTROLS");
    let proof =
        match AfterCommitEvidence::validate(&scene.rig, &scene.ledger, prefix, reply, states).await
        {
            Ok(proof) => proof,
            Err(reason) => panic!("TASK7AS_AFTER_REASON={reason:?}"),
        };
    assert!(proof.is_bound());
    foreign.finish_checked(&foreign_session, &[]).await;
    older.finish_checked(&older_session, &[]).await;
    eprintln!("TASK7AS_AFTER_STAGE=VALIDATED");
    proof
}

fn frames(input: &[Value]) -> Vec<&Value> {
    let mut result = Vec::new();
    for frame in input {
        if let Some(batch) = frame.as_array() {
            result.extend(frames(batch));
        } else {
            result.push(frame);
        }
    }
    result
}
pub(crate) fn prompt(session: &str, body: &str) -> Value {
    json!({"sessionId":session,"prompt":[{"type":"text","text":body}]})
}
pub(crate) fn done(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(completed(text))
}
fn completed(text: &str) -> Vec<SamplingEvent> {
    let mut response = ConversationResponse::assistant(text, vec![]);
    response.stop_reason = Some(StopReason::Stop);
    vec![
        SamplingEvent::TextDelta {
            request_id: String::new(),
            text: text.into(),
        },
        SamplingEvent::Completed {
            request_id: String::new(),
            response,
        },
    ]
}
pub(crate) fn gated() -> (ScriptedResponse, Arc<Notify>, Arc<Notify>) {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    (
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: completed("GATED_REAL_REPLY"),
        },
        started,
        release,
    )
}
pub(crate) async fn entered(started: &Notify) {
    tokio::time::timeout(WAIT, started.notified())
        .await
        .expect("actual scripted sampler accepted turn");
}

/// Two ordinary rejection inputs, each followed by an actual successful turn.
/// The fixture switch selects input shape, never a coverage/effect verdict.
pub(crate) async fn rejected_prompt(flavor: ProtocolFlavor, invalid_params: bool) -> Observed {
    let mut scene = Scene::start(flavor, vec![done("NEXT_REAL_REPLY")]).await;
    let session = scene.open().await;
    let missing = "task7-missing-prompt-session";
    assert!(scene.rig.gateway().lifecycle().session(missing).is_none());
    let path = scene.path(&session);
    let before = std::fs::read(&path).unwrap();
    let params = if invalid_params {
        json!({"sessionId":session,"prompt":"not-a-content-array"})
    } else {
        prompt(missing, "REJECTED_PROMPT_INPUT")
    };
    let proof_before = scene.rig.prompt_snapshot(&session, missing);
    let reply = scene.call("session/prompt", params).await;
    let proof_after = scene.rig.prompt_snapshot(&session, missing);
    let rejection_id = RpcId::String(format!("prompt-cancel-{}", scene.sequence));
    assert_eq!(
        reply["error"]["code"],
        if invalid_params { -32602 } else { -32002 }
    );
    assert!(reply.get("result").is_none());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(scene.rig.gateway().lifecycle().session(missing).is_none());
    assert_eq!(scene.rig.session_count(), 1);
    assert_eq!(scene.rig.sampler_counts().submits, 0);
    assert_eq!(scene.rig.sampler_counts().active_requests, 0);
    assert_eq!(scene.rig.gateway().pending_prompt_leases(), 0);
    assert_eq!(scene.rig.pending_reverse_requests(), 0);
    assert_eq!(scene.users(&session, "REJECTED_PROMPT_INPUT").await, 0);
    scene.successful_followup(&session).await;
    assert_eq!(scene.rig.sampler_counts().submits, 1);
    let method = MethodKey::new(flavor.version(), "agent", "session/prompt", "request");
    let dimension = if invalid_params {
        Dimension::InvalidParams
    } else {
        Dimension::UnknownResource
    };
    let case = PromptRejectionCase {
        method: method.clone(),
        dimension,
        id: rejection_id,
        before: proof_before,
        after: proof_after,
        active_request: None,
        followup: Some(RpcId::String(format!("prompt-cancel-{}", scene.sequence))),
    };
    let observed = register_rejection(&scene, case).await;
    scene
        .finish(
            &session,
            &[("REJECTED_PROMPT_INPUT", 0), ("NEXT_REAL_TURN", 1)],
        )
        .await;
    observed
}

pub(crate) async fn overlapping_prompt(flavor: ProtocolFlavor) -> Observed {
    let (blocked, started, release) = gated();
    let mut scene = Scene::start(flavor, vec![blocked, done("NEXT_REAL_REPLY")]).await;
    let session = scene.open().await;
    let id = RpcId::String("task7-first-prompt".into());
    let start = scene.rig.trace().frames.len();
    scene
        .begin(
            &id,
            "session/prompt",
            prompt(&session, "FIRST_PROMPT_INPUT"),
        )
        .await;
    entered(&started).await;
    let receipt = if flavor == ProtocolFlavor::V2 {
        let receipt = scene.response(&id).await;
        assert_eq!(
            receipt["result"]["messageId"],
            scene.user_message_id(&session, "FIRST_PROMPT_INPUT").await
        );
        Some(receipt)
    } else {
        None
    };
    let proof_before = scene.rig.prompt_snapshot(&session, "task7-overlap-missing");
    let reply = scene
        .call(
            "session/prompt",
            prompt(&session, "OVERLAPPING_REJECTED_INPUT"),
        )
        .await;
    let proof_after = scene.rig.prompt_snapshot(&session, "task7-overlap-missing");
    let rejection_id = RpcId::String(format!("prompt-cancel-{}", scene.sequence));
    assert_eq!(reply["error"]["code"], -32600);
    assert!(reply.get("result").is_none());
    assert_eq!(scene.users(&session, "OVERLAPPING_REJECTED_INPUT").await, 0);
    assert_eq!(scene.users(&session, "FIRST_PROMPT_INPUT").await, 1);
    assert_eq!(scene.rig.sampler_counts().submits, 1);
    assert_eq!(scene.rig.sampler_counts().active_requests, 1);
    assert!(scene
        .rig
        .gateway()
        .lifecycle()
        .session(&session)
        .unwrap()
        .handle()
        .running_turn()
        .is_some());
    release.notify_one();
    if flavor == ProtocolFlavor::V1 {
        assert_eq!(
            scene.response(&id).await["result"]["stopReason"],
            "end_turn"
        );
    } else {
        scene.idle(&session, start, "end_turn").await;
        assert_eq!(scene.response(&id).await, receipt.unwrap());
    }
    scene.owners_idle(&session).await;
    // No additional client request: frame bracketing still identifies the
    // rejected RPC, but the genuine first turn has now finished. Its history,
    // sampler and TurnKey no longer satisfy preservation of a running owner.
    let completed_after = scene.rig.prompt_snapshot(&session, "task7-overlap-missing");
    scene.successful_followup(&session).await;
    assert_eq!(scene.rig.sampler_counts().submits, 2);
    let case = PromptRejectionCase {
        method: MethodKey::new(flavor.version(), "agent", "session/prompt", "request"),
        dimension: Dimension::IllegalState,
        id: rejection_id,
        before: proof_before,
        after: proof_after,
        active_request: Some(id),
        followup: Some(RpcId::String(format!("prompt-cancel-{}", scene.sequence))),
    };
    let mut incompatible = case.clone();
    incompatible.after = completed_after;
    assert!(
        matches!(
            Observed::prompt_rejection_written(&scene.rig, &scene.ledger, incompatible).await,
            Err(crate::method_executor::EvidenceError::WrongEffect { effect, .. }) if effect == "PromptRejected"
        ),
        "completed first owner must reach the measured-effect rejection boundary"
    );
    let observed = register_rejection(&scene, case).await;
    scene
        .finish(
            &session,
            &[
                ("FIRST_PROMPT_INPUT", 1),
                ("OVERLAPPING_REJECTED_INPUT", 0),
                ("NEXT_REAL_TURN", 1),
            ],
        )
        .await;
    observed
}

fn route() -> shell::RouteSnapshot {
    shell::RouteSnapshot {
        route_name: "local".into(),
        model_id: "prompt-cancel-fixture".into(),
        endpoint: EndpointUpdate {
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: vec![],
            header_values: Default::default(),
            command_cwd: None,
            query_params: vec![],
            model: "prompt-cancel-fixture".into(),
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
        thinking_map: Default::default(),
    }
}

async fn register_rejection(scene: &Scene, case: PromptRejectionCase) -> Observed {
    let method = case.method.clone();
    let dimension = case.dimension;
    let case_version = method.version;
    let mut wrong = case.clone();
    wrong.method.version = if case_version == 1 { 2 } else { 1 };
    assert!(
        Observed::prompt_rejection_written(&scene.rig, &scene.ledger, wrong)
            .await
            .is_err()
    );
    let mut wrong = case.clone();
    wrong.id = case.followup.clone().unwrap();
    assert!(
        Observed::prompt_rejection_written(&scene.rig, &scene.ledger, wrong)
            .await
            .is_err()
    );
    let mut wrong = case.clone();
    wrong.id = RpcId::String("never-sent-no-proof".into());
    assert!(
        Observed::prompt_rejection_written(&scene.rig, &scene.ledger, wrong)
            .await
            .is_err()
    );
    if case.active_request.is_some() {
        let mut wrong = case.clone();
        wrong.active_request = None;
        assert!(
            Observed::prompt_rejection_written(&scene.rig, &scene.ledger, wrong)
                .await
                .is_err()
        );
        let mut wrong = case.clone();
        wrong.active_request = case.followup.clone();
        assert!(
            Observed::prompt_rejection_written(&scene.rig, &scene.ledger, wrong)
                .await
                .is_err()
        );
    }
    let mut wrong = case.clone();
    wrong.followup = None;
    assert!(
        Observed::prompt_rejection_written(&scene.rig, &scene.ledger, wrong)
            .await
            .is_err()
    );
    let mut wrong = case.clone();
    wrong.after = wrong.before.clone();
    assert!(
        Observed::prompt_rejection_written(&scene.rig, &scene.ledger, wrong)
            .await
            .is_err()
    );
    let observed = Observed::prompt_rejection_written(&scene.rig, &scene.ledger, case)
        .await
        .expect("same-test prompt rejection registers");
    let manifest: Value =
        serde_json::from_str(include_str!("../fixtures/method_manifest.json")).unwrap();
    let mut coverage = ExecutionCoverage::from_manifest(&manifest);
    coverage.register(method.clone());
    coverage.record(observed.clone()).unwrap();
    assert!(coverage.has_dimension(&method, dimension));
    for other in [
        Dimension::Success,
        Dimension::InvalidParams,
        Dimension::UnknownResource,
        Dimension::IllegalState,
        Dimension::Cancel,
        Dimension::Capability,
        Dimension::Security,
        Dimension::ZeroResponse,
    ] {
        assert_eq!(coverage.has_dimension(&method, other), other == dimension);
    }
    assert!(!coverage.has_dimension(
        &MethodKey::new(
            if case_version == 1 { 2 } else { 1 },
            "agent",
            "session/prompt",
            "request"
        ),
        dimension
    ));
    observed
}

async fn success_snapshot(scene: &Scene, session: &str) -> PromptSuccessSnapshot {
    let mut last_counts = None;
    let result = tokio::time::timeout(WAIT, async {
        loop {
            let snapshot = scene.rig.prompt_success_snapshot(session).await.unwrap();
            last_counts = Some(snapshot.retirement_counts());
            if snapshot.owners_and_transport_retired() {
                break snapshot;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    match result {
        Ok(snapshot) => snapshot,
        Err(_) => panic!("success_credit_counts={last_counts:?}"),
    }
}

pub(crate) async fn successful_v1_scene(
    script: Vec<ScriptedResponse>,
) -> (Scene, PromptSuccessCase) {
    let mut scene = Scene::start(ProtocolFlavor::V1, script).await;
    let session = scene.open().await;
    let before = success_snapshot(&scene, &session).await;
    let id = RpcId::Number(701);
    scene
        .begin(
            &id,
            "session/prompt",
            prompt(&session, "SUCCESS_REAL_INPUT"),
        )
        .await;
    let response = scene.response(&id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    scene.owners_idle(&session).await;
    let after = success_snapshot(&scene, &session).await;
    let followup = RpcId::String("success-next-turn".into());
    scene
        .begin(
            &followup,
            "session/prompt",
            prompt(&session, "NEXT_REAL_TURN"),
        )
        .await;
    let response = scene.response(&followup).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    scene.owners_idle(&session).await;
    let followup_after = success_snapshot(&scene, &session).await;
    let case = PromptSuccessCase {
        method: MethodKey::new(1, "agent", "session/prompt", "request"),
        id,
        session,
        before,
        after,
        followup,
        followup_after,
        close: None,
        retired: None,
    };
    (scene, case)
}

pub(crate) fn success_script() -> Vec<ScriptedResponse> {
    vec![done("SUCCESS_REAL_REPLY"), done("NEXT_REAL_REPLY")]
}

pub(crate) async fn close_success(scene: &mut Scene, case: &mut PromptSuccessCase) {
    let id = RpcId::String("success-close-owner".into());
    scene
        .begin(&id, "session/close", json!({"sessionId":case.session}))
        .await;
    assert!(scene.response(&id).await.get("result").is_some());
    scene.rig.close_client().await;
    tokio::time::timeout(WAIT, async {
        while !scene.rig.trace().closed {
            scene.rig.collect().await;
            scene.ingest();
        }
    })
    .await
    .expect("actual close peer EOF");
    assert!(scene.rig.observed_clean_eof());
    assert_eq!(
        tokio::time::timeout(WAIT, scene.rig.gateway().control().wait_termination())
            .await
            .unwrap(),
        agent_client_protocol::TransportTermination::Closed
    );
    scene
        .rig
        .retire_completed_sampler_observer()
        .await
        .expect("normal drop of private sampler recorder releases its request owners");
    let retired = tokio::time::timeout(WAIT, async {
        loop {
            let snapshot = scene.rig.prompt_retired_snapshot(&case.session).unwrap();
            if snapshot.all_owners_and_credits_retired() {
                break snapshot;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    let retired = retired.unwrap_or_else(|_| {
        panic!(
            "success_close_counts={:?}",
            scene
                .rig
                .prompt_retired_snapshot(&case.session)
                .unwrap()
                .retirement_counts()
        )
    });
    case.close = Some(id);
    case.retired = Some(retired);
}

pub(crate) async fn finish_success(mut scene: Scene, _session: &str) {
    if !scene.rig.trace().closed {
        scene.rig.close_client().await;
    }
    tokio::time::timeout(WAIT, async {
        while !scene.rig.trace().closed {
            scene.rig.collect().await;
            scene.ingest();
        }
    })
    .await
    .expect("actual clean peer EOF");
    assert!(scene.rig.observed_clean_eof());
    assert_eq!(
        tokio::time::timeout(WAIT, scene.rig.gateway().control().wait_termination())
            .await
            .unwrap(),
        agent_client_protocol::TransportTermination::Closed
    );
    scene.ledger.validate().unwrap();
}

pub(crate) async fn successful_v1_prompt() -> Observed {
    let (mut scene, mut case) = successful_v1_scene(success_script()).await;
    close_success(&mut scene, &mut case).await;
    let observed = Observed::prompt_success_written(&scene.rig, &scene.ledger, case.clone())
        .await
        .expect("actual v1 end_turn, history, sampler, Written and next turn");
    let manifest: Value =
        serde_json::from_str(include_str!("../fixtures/method_manifest.json")).unwrap();
    let mut coverage = ExecutionCoverage::from_manifest(&manifest);
    coverage.register(case.method.clone());
    coverage.record(observed.clone()).unwrap();
    assert!(coverage.has_dimension(&case.method, Dimension::Success));
    println!(
        "PROMPT_SUCCESS_CREDIT_COUNTS={}",
        serde_json::to_string(&observed.prompt_success_credit_counts().unwrap()).unwrap()
    );
    assert!(!coverage.has_dimension(
        &MethodKey::new(2, "agent", "session/prompt", "request"),
        Dimension::Success
    ));
    finish_success(scene, &case.session).await;
    observed
}

pub(crate) async fn busy_snapshot(
    scene: &Scene,
    session: &str,
    response: Option<&RpcId>,
    busy: bool,
) -> BusyForkSnapshot {
    let processing = (busy && scene.flavor == ProtocolFlavor::V2).then(|| {
        let cell = scene.rig.gateway().lifecycle().session(session).unwrap();
        let admission = cell
            .handle()
            .processing_admission()
            .expect("V2 event processing");
        (cell, admission)
    });
    let pending = || {
        processing.as_ref().map_or((0, 0), |(cell, admission)| {
            (
                admission.pending_claims_for_test(),
                cell.handle().pending_event_content_bytes(),
            )
        })
    };
    tokio::time::timeout(WAIT, async {
        loop {
            if pending() != (0, 0) {
                tokio::task::yield_now().await;
                continue;
            }
            match scene.rig.busy_fork_snapshot(session, response).await {
                Ok(snapshot) if snapshot.ready(busy) && pending() == (0, 0) => break snapshot,
                Ok(_) | Err(crate::method_executor::EvidenceError::UnsettledBoundary) => {
                    tokio::task::yield_now().await;
                }
                Err(error) => panic!("busy-fork snapshot unavailable: {error:?}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        let (claims, bytes) = pending();
        panic!("busy-fork snapshot timed out: busy={busy} claims={claims} pending_bytes={bytes} content_bytes={}", scene.rig.content_bytes())
    })
}

// Written for the prompt RPC does not retire the separate PromptStarted
// notifications. Wait for the actual consumer before measuring the baseline.
async fn busy_v2_baseline(scene: &Scene, session: &str, admission: &RpcId) -> BusyForkSnapshot {
    let cell = scene.rig.gateway().lifecycle().session(session).unwrap();
    tokio::time::timeout(WAIT, cell.handle().wait_for_output_barrier_for_test())
        .await
        .unwrap_or_else(|_| panic!(
            "busy-fork prompt output barrier timed out: claims={:?} pending_bytes={} content_bytes={}",
            cell.handle().processing_admission().map(|a| a.pending_claims_for_test()),
            cell.handle().pending_event_content_bytes(),
            scene.rig.content_bytes(),
        ))
        .expect("busy-fork prompt output barrier");
    busy_snapshot(scene, session, Some(admission), true).await
}

// Owns only the ordinary fixture gate, with cleanup on early fixture failure.
// It cannot change a sampler measurement or manufacture an owner.
struct ReleaseBusyForkGate(Arc<Notify>);
impl Drop for ReleaseBusyForkGate {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

pub(crate) struct BusyForkPending {
    pub(crate) session: String,
    pub(crate) admission: RpcId,
    pub(crate) id: RpcId,
    initial: BusyForkSnapshot,
    pub(crate) before: BusyForkSnapshot,
    pub(crate) after: BusyForkSnapshot,
    release: ReleaseBusyForkGate,
}

pub(crate) async fn begin_busy_v2_fork() -> (Scene, BusyForkPending) {
    let (scene, pending, _) = begin_busy_v2_fork_with_controls(false).await;
    (scene, pending)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_busy_fork_snapshot_waits_for_written_prompt_source_release() {
    let (blocked, started, release) = gated();
    let release = ReleaseBusyForkGate(release);
    let mut scene = Scene::start(ProtocolFlavor::V2, vec![blocked]).await;
    let session = scene.open().await;
    let cell = scene.rig.gateway().lifecycle().session(&session).unwrap();
    let processing = cell.handle().processing_admission().unwrap();
    let (written, resume) = cell.pause_v2_prompt_release_for_test();
    let id = RpcId::Number(1701);
    scene
        .begin(&id, "session/prompt", prompt(&session, "FORK_BUSY_INPUT"))
        .await;
    entered(&started).await;
    let admitted = scene.response(&id).await;
    assert!(admitted["result"]["messageId"].is_string());
    tokio::time::timeout(WAIT, written).await.unwrap().unwrap();
    assert_eq!(scene.rig.outbox_queued_bytes(), 0);
    assert_eq!(scene.rig.queued_bytes(), 0);
    assert!(processing.pending_claims_for_test() > 0);
    let held = scene.rig.content_bytes();
    {
        let snapshot = busy_v2_baseline(&scene, &session, &id);
        tokio::pin!(snapshot);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut snapshot)
                .await
                .is_err(),
            "a written prompt still owns its source credit"
        );
        resume.send(()).unwrap();
        assert!(snapshot.await.ready(true));
    }
    assert_eq!(processing.pending_claims_for_test(), 0);
    assert!(scene.rig.content_bytes() < held);
    let start = scene.rig.trace().frames.len();
    drop(release);
    scene.idle(&session, start, "end_turn").await;
    scene.owners_idle(&session).await;
    drop(cell);
    scene
        .finish_checked(&session, &[("FORK_BUSY_INPUT", 1)])
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_busy_fork_rejects_a_real_change_in_content_credit() {
    let (scene, pending) = begin_busy_v2_fork().await;
    let cell = scene
        .rig
        .gateway()
        .lifecycle()
        .session(&pending.session)
        .unwrap();
    // A real retained history snapshot owns credit independently of event delivery.
    let baseline = scene.rig.content_bytes();
    let retained = cell.handle().items().await.unwrap();
    assert!(scene.rig.content_bytes() > baseline);
    let changed = busy_snapshot(&scene, &pending.session, Some(&pending.id), true).await;
    drop(retained);
    assert_eq!(scene.rig.content_bytes(), baseline);
    drop(cell);
    let (mut scene, mut case) = complete_busy_v2_fork(scene, pending).await;
    retire_busy_v2_fork(&mut scene, &mut case).await;
    let mut wrong = case.clone();
    wrong.after = changed;
    assert!(matches!(
        Observed::busy_fork_written(&scene.rig, &scene.ledger, wrong).await,
        Err(EvidenceError::WrongEffect { effect, .. }) if effect == "BusyForkOwner"
    ));
    Observed::busy_fork_written(&scene.rig, &scene.ledger, case.clone())
        .await
        .unwrap();
    finish_success(scene, &case.session).await;
}

// The opt-in controls capture only real observations made before the fork is
// sent; no ticket, receipt or owner state is manufactured by this flag.
pub(crate) async fn begin_busy_v2_fork_with_controls(
    capture_controls: bool,
) -> (
    Scene,
    BusyForkPending,
    Option<(BusyForkSnapshot, BusyForkSnapshot)>,
) {
    let (blocked, started, release) = gated();
    let release = ReleaseBusyForkGate(release);
    let mut scene = Scene::start(ProtocolFlavor::V2, vec![blocked, done("FORK_NEXT_REPLY")]).await;
    let session = scene.open().await;
    let initial = busy_snapshot(&scene, &session, None, false).await;
    let admission = RpcId::Number(1701);
    scene
        .begin(
            &admission,
            "session/prompt",
            prompt(&session, "FORK_BUSY_INPUT"),
        )
        .await;
    entered(&started).await;
    let admitted = scene.response(&admission).await;
    assert!(
        serde_json::from_value::<agent_client_protocol_schema::v2::PromptResponse>(
            admitted["result"].clone()
        )
        .is_ok()
    );
    assert!(
        admitted["result"]["messageId"] == scene.user_message_id(&session, "FORK_BUSY_INPUT").await
    );
    let before = busy_v2_baseline(&scene, &session, &admission).await;
    let controls = if capture_controls {
        let unobserved = busy_snapshot(&scene, &session, None, true).await;
        // The immediately preceding Scene::call is the actual session/new.
        let open = RpcId::String(format!("prompt-cancel-{}", scene.sequence));
        let other_written = busy_snapshot(&scene, &session, Some(&open), true).await;
        Some((unobserved, other_written))
    } else {
        None
    };
    let id = RpcId::Number(1702);
    scene
        .begin(
            &id,
            "session/fork",
            json!({"sessionId":session,"cwd":scene.rig.cwd(),"mcpServers":[]}),
        )
        .await;
    let response = scene.response(&id).await;
    assert_eq!(response["error"]["code"], -32600);
    assert!(response.get("result").is_none());
    let after = busy_snapshot(&scene, &session, Some(&id), true).await;
    let pending = BusyForkPending {
        session,
        admission,
        id,
        initial,
        before,
        after,
        release,
    };
    (scene, pending, controls)
}

pub(crate) async fn complete_busy_v2_fork(
    mut scene: Scene,
    pending: BusyForkPending,
) -> (Scene, BusyForkCase) {
    let BusyForkPending {
        session,
        admission,
        id,
        initial,
        before,
        after,
        release,
    } = pending;
    let first_end = scene.rig.trace().frames.len();
    drop(release);
    scene.idle(&session, first_end, "end_turn").await;
    scene.owners_idle(&session).await;
    // No client request occurs between rejection and this genuine completed
    // snapshot. Substituting it in a control preserves the fork frame bracket.
    let completed = busy_snapshot(&scene, &session, Some(&id), false).await;
    let followup = RpcId::String("fork-next-turn".into());
    let next_start = scene.rig.trace().frames.len();
    scene
        .begin(
            &followup,
            "session/prompt",
            prompt(&session, "FORK_NEXT_INPUT"),
        )
        .await;
    let followed = scene.response(&followup).await;
    assert!(
        followed["result"]["messageId"] == scene.user_message_id(&session, "FORK_NEXT_INPUT").await
    );
    scene.idle(&session, next_start, "end_turn").await;
    scene.owners_idle(&session).await;
    let next = busy_snapshot(&scene, &session, Some(&followup), false).await;
    let close = RpcId::String("fork-close-owner".into());
    scene
        .begin(&close, "session/close", json!({"sessionId":session}))
        .await;
    assert!(scene.response(&close).await.get("result").is_some());
    scene.rig.close_client().await;
    tokio::time::timeout(WAIT, async {
        while !scene.rig.trace().closed {
            scene.rig.collect().await;
            scene.ingest();
        }
    })
    .await
    .expect("actual busy-fork clean EOF");
    assert!(scene.rig.observed_clean_eof());
    assert_eq!(
        tokio::time::timeout(WAIT, scene.rig.gateway().control().wait_termination())
            .await
            .unwrap(),
        agent_client_protocol::TransportTermination::Closed
    );
    let retired = scene.rig.prompt_retired_snapshot(&session).unwrap();
    let case = BusyForkCase {
        method: MethodKey::new(2, "agent", "session/fork", "request"),
        id,
        session,
        admission,
        initial,
        before,
        after,
        completed,
        followup,
        next,
        close,
        retired,
    };
    (scene, case)
}

pub(crate) async fn retire_busy_v2_fork(scene: &mut Scene, case: &mut BusyForkCase) {
    scene
        .rig
        .retire_completed_sampler_observer()
        .await
        .expect("normal private recorder retirement");
    let retired = tokio::time::timeout(WAIT, async {
        loop {
            let snapshot = scene.rig.prompt_retired_snapshot(&case.session).unwrap();
            if snapshot.all_owners_and_credits_retired() {
                break snapshot;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("busy-fork owners retired");
    case.retired = retired;
}

pub(crate) async fn busy_v2_fork_scene() -> (Scene, BusyForkCase) {
    let (scene, pending) = begin_busy_v2_fork().await;
    let (mut scene, mut case) = complete_busy_v2_fork(scene, pending).await;
    retire_busy_v2_fork(&mut scene, &mut case).await;
    (scene, case)
}

pub(crate) async fn busy_v2_fork_and_prompt() -> (Observed, Observed) {
    let (scene, case) = busy_v2_fork_scene().await;
    let observed = Observed::busy_fork_written(&scene.rig, &scene.ledger, case.clone())
        .await
        .expect("actual busy owner rejects fork with typed response Written");
    let manifest: Value =
        serde_json::from_str(include_str!("../fixtures/method_manifest.json")).unwrap();
    let mut coverage = ExecutionCoverage::from_manifest(&manifest);
    coverage.register(case.method.clone());
    coverage.record(observed.clone()).unwrap();
    for dimension in [
        Dimension::Success,
        Dimension::InvalidParams,
        Dimension::UnknownResource,
        Dimension::IllegalState,
        Dimension::Cancel,
        Dimension::Capability,
        Dimension::Security,
        Dimension::ZeroResponse,
    ] {
        assert_eq!(
            coverage.has_dimension(&case.method, dimension),
            dimension == Dimension::IllegalState
        );
    }
    assert!(!coverage.has_dimension(
        &MethodKey::new(1, "agent", "session/fork", "request"),
        Dimension::IllegalState
    ));
    let prompt = Observed::busy_v2_prompt_written(&scene.rig, &scene.ledger, case.clone())
        .await
        .expect("actual v2 prompt response Written, history, live updates and idle");
    let prompt_method = MethodKey::new(2, "agent", "session/prompt", "request");
    coverage.register(prompt_method.clone());
    coverage.record(prompt.clone()).unwrap();
    assert!(coverage.has_dimension(&prompt_method, Dimension::Success));
    assert!(!coverage.has_dimension(
        &MethodKey::new(1, "agent", "session/prompt", "request"),
        Dimension::Success
    ));
    finish_success(scene, &case.session).await;
    (observed, prompt)
}

// V1 responds to the first prompt only after the sampler is released.
pub(crate) async fn busy_v1_fork_scene() -> (Scene, BusyForkCase) {
    let (blocked, started, gate) = gated();
    let release = ReleaseBusyForkGate(gate);
    let mut scene = Scene::start_isolated_v1(vec![blocked, done("FORK_NEXT_REPLY")]).await;
    let session = scene.open().await;
    let initial = busy_snapshot(&scene, &session, None, false).await;
    let admission = RpcId::Number(1701);
    scene
        .begin(
            &admission,
            "session/prompt",
            prompt(&session, "FORK_BUSY_INPUT"),
        )
        .await;
    entered(&started).await;
    let before = busy_snapshot(&scene, &session, None, true).await;
    let id = RpcId::Number(1702);
    scene
        .begin(
            &id,
            "session/fork",
            json!({"sessionId":session,"cwd":scene.rig.cwd()}),
        )
        .await;
    let response = scene.response(&id).await;
    assert_eq!(response["error"]["code"], -32600);
    let after = busy_snapshot(&scene, &session, Some(&id), true).await;
    let absent_written = busy_snapshot(&scene, &session, None, true).await;
    let open_id = RpcId::String(format!("prompt-cancel-{}", scene.sequence));
    let wrong_written = busy_snapshot(&scene, &session, Some(&open_id), true).await;
    let mut sidecar =
        RestoreBusyForkFile::capture(scene.path(&session).with_extension("config.json"));
    std::fs::write(
        &sidecar.path,
        b"{\"mode\":\"Default\",\"compact_threshold\":7}\n",
    )
    .unwrap();
    let changed_sidecar = busy_snapshot(&scene, &session, Some(&id), true).await;
    sidecar.restore().unwrap();
    let mut history = RestoreBusyForkFile::capture(scene.path(&session));
    let original = history.original.as_ref().unwrap();
    let stripped = std::str::from_utf8(original)
        .unwrap()
        .lines()
        .filter(|line| {
            let row: Value = serde_json::from_str(line).unwrap();
            row["type"] != "user"
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    assert_ne!(stripped.as_bytes(), original);
    std::fs::write(&history.path, stripped).unwrap();
    let missing_user = busy_snapshot(&scene, &session, Some(&id), true).await;
    history.restore().unwrap();
    drop(release);
    let first = scene.response(&admission).await;
    let typed: agent_client_protocol_schema::v1::PromptResponse =
        serde_json::from_value(first["result"].clone()).unwrap();
    assert_eq!(
        typed.stop_reason,
        agent_client_protocol_schema::v1::StopReason::EndTurn
    );
    scene.owners_idle(&session).await;
    let completed = busy_snapshot(&scene, &session, Some(&admission), false).await;
    let followup = RpcId::String("fork-next-turn".into());
    scene
        .begin(
            &followup,
            "session/prompt",
            prompt(&session, "FORK_NEXT_INPUT"),
        )
        .await;
    let followed = scene.response(&followup).await;
    let typed: agent_client_protocol_schema::v1::PromptResponse =
        serde_json::from_value(followed["result"].clone()).unwrap();
    assert_eq!(
        typed.stop_reason,
        agent_client_protocol_schema::v1::StopReason::EndTurn
    );
    scene.owners_idle(&session).await;
    let next = busy_snapshot(&scene, &session, Some(&followup), false).await;
    let close = RpcId::String("fork-close-owner".into());
    scene
        .begin(&close, "session/close", json!({"sessionId":session}))
        .await;
    assert!(scene.response(&close).await.get("result").is_some());
    scene.rig.close_client().await;
    tokio::time::timeout(WAIT, async {
        while !scene.rig.trace().closed {
            scene.rig.collect().await;
            scene.ingest();
        }
    })
    .await
    .unwrap();
    assert!(scene.rig.observed_clean_eof());
    assert_eq!(
        tokio::time::timeout(WAIT, scene.rig.gateway().control().wait_termination())
            .await
            .unwrap(),
        agent_client_protocol::TransportTermination::Closed
    );
    let retired = scene.rig.prompt_retired_snapshot(&session).unwrap();
    let mut case = BusyForkCase {
        method: MethodKey::new(1, "agent", "session/fork", "request"),
        id,
        session,
        admission,
        initial,
        before,
        after,
        completed,
        followup,
        next,
        close,
        retired,
    };
    assert!(
        matches!(Observed::busy_v1_fork_written(&scene.rig, &scene.ledger, case.clone()).await,
        Err(crate::method_executor::EvidenceError::WrongEffect { effect, .. }) if effect == "BusyForkObserver")
    );
    retire_busy_v2_fork(&mut scene, &mut case).await;
    for (snapshot, expected) in [
        (absent_written, "written"),
        (wrong_written, "written"),
        (changed_sidecar, "config"),
        (missing_user, "history"),
    ] {
        let mut wrong = case.clone();
        wrong.after = snapshot;
        let result = Observed::busy_v1_fork_written(&scene.rig, &scene.ledger, wrong).await;
        match expected {
            "written" => assert!(matches!(
                result,
                Err(crate::method_executor::EvidenceError::WrittenNotConfirmed)
            )),
            "config" => assert!(
                matches!(result, Err(crate::method_executor::EvidenceError::WrongEffect { effect, .. }) if effect == "BusyForkConfig")
            ),
            "history" => assert!(
                matches!(result, Err(crate::method_executor::EvidenceError::WrongEffect { effect, .. }) if effect == "BusyForkHistory")
            ),
            _ => unreachable!(),
        }
    }
    (scene, case)
}

// Only fixture-owned files are touched, and original bytes/absence are restored.
// These controls never modify a captured snapshot or sampler measurement.
pub(crate) struct RestoreBusyForkFile {
    pub(crate) path: std::path::PathBuf,
    pub(crate) original: Option<Vec<u8>>,
    restored: bool,
}

impl RestoreBusyForkFile {
    pub(crate) fn capture(path: std::path::PathBuf) -> Self {
        let original = match std::fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => panic!("fixture file unavailable"),
        };
        Self {
            path,
            original,
            restored: false,
        }
    }

    pub(crate) fn restore(&mut self) -> std::io::Result<()> {
        match &self.original {
            Some(bytes) => std::fs::write(&self.path, bytes)?,
            None => std::fs::remove_file(&self.path)?,
        }
        self.restored = true;
        Ok(())
    }
}

impl Drop for RestoreBusyForkFile {
    fn drop(&mut self) {
        if !self.restored {
            let _ = self.restore();
        }
    }
}

// This shared module is also compiled by method_prompt_cancel_evidence, where
// the detailed busy_v1_fork_scene is exercised directly instead of this wrapper.
#[allow(dead_code)]
pub(crate) async fn busy_v1_fork() -> Observed {
    let (scene, case) = busy_v1_fork_scene().await;
    let observed = Observed::busy_v1_fork_written(&scene.rig, &scene.ledger, case.clone())
        .await
        .expect("actual v1 busy owner rejects fork with typed response Written");
    finish_success(scene, &case.session).await;
    observed
}
