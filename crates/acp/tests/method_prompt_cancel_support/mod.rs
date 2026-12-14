//! Evidence-only cancellation scenarios and negative controls.
use acp::ProtocolFlavor;
use serde_json::{json, Value};

use crate::method_executor::{Observed, PromptRig, PromptSuccessSnapshot, RpcId};

pub(crate) mod shared;
pub(super) use shared::{
    after_commit, before_insert, busy_v2_fork_and_prompt, overlapping_prompt, rejected_prompt,
    successful_v1_prompt,
};
use shared::{
    close_success, done, entered, finish_success, gated, prompt, success_script,
    successful_v1_scene, RestoreBusyForkFile, Scene,
};

/// Unknown-session cancellation must neither target the active owner nor add a
/// response to this notification. The following real reply is the input barrier;
/// the complete ledger is checked again after EOF, not after a quiet timeout.
pub(super) async fn unknown_session_cancel(flavor: ProtocolFlavor) {
    let (blocked, started, release) = gated();
    let mut scene = Scene::start(flavor, vec![blocked, done("NEXT_REAL_REPLY")]).await;
    let session = scene.open().await;
    let missing = "task7-absent-session";
    assert!(scene.rig.gateway().lifecycle().session(missing).is_none());
    let id = RpcId::String("task7-running-turn".into());
    let start = scene.rig.trace().frames.len();
    scene
        .begin(
            &id,
            "session/prompt",
            prompt(&session, "UNKNOWN_CANCEL_INPUT"),
        )
        .await;
    entered(&started).await;
    let receipt = if flavor == ProtocolFlavor::V2 {
        let receipt = scene.response(&id).await;
        assert_eq!(
            receipt["result"]["messageId"],
            scene
                .user_message_id(&session, "UNKNOWN_CANCEL_INPUT")
                .await
        );
        Some(receipt)
    } else {
        None
    };
    scene
        .notify("session/cancel", json!({"sessionId":missing}))
        .await;
    scene.input_barrier().await;
    assert!(scene.rig.gateway().lifecycle().session(missing).is_none());
    assert_eq!(scene.rig.session_count(), 1);
    assert!(scene
        .rig
        .gateway()
        .lifecycle()
        .session(&session)
        .unwrap()
        .handle()
        .running_turn()
        .is_some());
    assert_eq!(scene.rig.sampler_counts().active_requests, 1);
    assert_eq!(scene.rig.sampler_counts().submits, 1);
    assert_eq!(scene.users(&session, "UNKNOWN_CANCEL_INPUT").await, 1);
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
    scene.successful_followup(&session).await;
    assert_eq!(scene.rig.sampler_counts().submits, 2);
    scene
        .finish(
            &session,
            &[("UNKNOWN_CANCEL_INPUT", 1), ("NEXT_REAL_TURN", 1)],
        )
        .await;
}

pub(super) async fn accepted_turn_cancel(flavor: ProtocolFlavor) {
    let (blocked, started, release) = gated();
    let mut scene = Scene::start(flavor, vec![blocked, done("NEXT_REAL_REPLY")]).await;
    let session = scene.open().await;
    let id = if flavor == ProtocolFlavor::V1 {
        RpcId::Null
    } else {
        RpcId::Number(-7)
    };
    let start = scene.rig.trace().frames.len();
    scene
        .begin(
            &id,
            "session/prompt",
            prompt(&session, "ACCEPTED_CANCEL_INPUT"),
        )
        .await;
    entered(&started).await;
    assert!(scene
        .rig
        .gateway()
        .lifecycle()
        .session(&session)
        .unwrap()
        .handle()
        .running_turn()
        .is_some());
    assert_eq!(scene.rig.sampler_counts().active_requests, 1);
    assert_eq!(scene.users(&session, "ACCEPTED_CANCEL_INPUT").await, 1);
    let receipt = if flavor == ProtocolFlavor::V2 {
        let receipt = scene.response(&id).await;
        assert!(
            receipt["result"]["messageId"]
                .as_str()
                .is_some_and(|id| !id.is_empty()),
            "{receipt}"
        );
        assert_eq!(
            receipt["result"]["messageId"],
            scene
                .user_message_id(&session, "ACCEPTED_CANCEL_INPUT")
                .await
        );
        Some(receipt)
    } else {
        None
    };
    scene
        .notify("session/cancel", json!({"sessionId":session}))
        .await;
    if flavor == ProtocolFlavor::V1 {
        let terminal = scene.response(&id).await;
        assert_eq!(terminal["result"]["stopReason"], "cancelled", "{terminal}");
    } else {
        scene.idle(&session, start, "cancelled").await;
        assert_eq!(
            scene.response(&id).await,
            receipt.unwrap(),
            "turn cancel cannot replace insertion receipt"
        );
    }
    scene.owners_idle(&session).await;
    release.notify_one();
    // Idle cancel cannot create a new turn or poison a later accepted generation.
    let cancels = scene.rig.cancel_count();
    scene
        .notify("session/cancel", json!({"sessionId":session}))
        .await;
    scene.input_barrier().await;
    assert_eq!(scene.rig.cancel_count(), cancels + 1);
    assert_eq!(scene.rig.gateway().pending_prompt_leases(), 0);
    scene.successful_followup(&session).await;
    assert_eq!(scene.rig.sampler_counts().submits, 2);
    scene
        .finish(
            &session,
            &[("ACCEPTED_CANCEL_INPUT", 1), ("NEXT_REAL_TURN", 1)],
        )
        .await;
}

pub(super) async fn v1_rpc_cancel() {
    let (blocked, started, release) = gated();
    let mut scene = Scene::start(ProtocolFlavor::V1, vec![blocked, done("NEXT_REAL_REPLY")]).await;
    let session = scene.open().await;
    let id = RpcId::Number(-8);
    scene
        .begin(
            &id,
            "session/prompt",
            prompt(&session, "V1_RPC_CANCEL_PROBE"),
        )
        .await;
    entered(&started).await;
    scene
        .notify("$/cancel_request", json!({"requestId":id.value()}))
        .await;
    scene.input_barrier().await;
    release.notify_one();
    let reply = scene.response(&id).await;
    // Protocol CancelRequestNotification permits normal data OR RequestCancelled.
    // Completion is released after the real input barrier; normal data is still
    // explicitly legal. This does not prove forced turn cancellation.
    assert!(
        reply["error"]["code"] == -32800
            || (reply.get("error").is_none()
                && matches!(
                    reply["result"]["stopReason"].as_str(),
                    Some("end_turn" | "cancelled")
                )),
        "{reply}"
    );
    scene.owners_idle(&session).await;
    scene.successful_followup(&session).await;
    scene
        .finish(
            &session,
            &[("V1_RPC_CANCEL_PROBE", 1), ("NEXT_REAL_TURN", 1)],
        )
        .await;
}

// Method resolution checks the externally callable API, not source spelling.
// A public inherent probe() wins over this harmless fallback and exposes its
// actual return type. Once that escape hatch is removed only this marker exists.
pub(super) async fn probe_is_private() {
    struct PrivateProbe;
    trait NoPublicProbe {
        fn probe(&self) -> PrivateProbe {
            PrivateProbe
        }
    }
    impl NoPublicProbe for PromptRig {}
    let mut scene = Scene::start(ProtocolFlavor::V1, vec![]).await;
    let session = scene.open().await;
    let returned = scene.rig.probe();
    assert_eq!(
        std::any::type_name_of_val(&returned),
        std::any::type_name::<PrivateProbe>(),
        "PromptRig must not expose the mutable sampler probe"
    );
    scene.finish(&session, &[]).await;
}

pub(super) async fn successful_v1_identity_controls() {
    let (mut scene, mut case) = successful_v1_scene(success_script()).await;
    close_success(&mut scene, &mut case).await;
    for id in [RpcId::String("701".into()), case.followup.clone()] {
        let mut wrong = case.clone();
        wrong.id = id;
        assert!(
            Observed::prompt_success_written(&scene.rig, &scene.ledger, wrong)
                .await
                .is_err()
        );
    }
    let mut wrong = case.clone();
    wrong.session = "success-absent-session".into();
    assert!(
        Observed::prompt_success_written(&scene.rig, &scene.ledger, wrong)
            .await
            .is_err()
    );
    let mut wrong = case.clone();
    wrong.method.version = 2;
    assert!(matches!(
        Observed::prompt_success_written(&scene.rig, &scene.ledger, wrong).await,
        Err(crate::method_executor::EvidenceError::WrongProtocolFlavor)
    ));
    let (mut other_scene, mut other_case) = successful_v1_scene(success_script()).await;
    close_success(&mut other_scene, &mut other_case).await;
    let mut wrong = case.clone();
    wrong.before = other_case.before;
    assert!(matches!(
        Observed::prompt_success_written(&scene.rig, &scene.ledger, wrong).await,
        Err(crate::method_executor::EvidenceError::WrongConnection)
    ));
    finish_success(other_scene, &other_case.session).await;
    Observed::prompt_success_written(&scene.rig, &scene.ledger, case.clone())
        .await
        .unwrap();
    finish_success(scene, &case.session).await;
}

pub(super) async fn successful_v1_missing_history_control(kind: &str) {
    let (mut scene, mut case) = successful_v1_scene(success_script()).await;
    let path = scene.path(&case.session);
    close_success(&mut scene, &mut case).await;
    let original = std::fs::read(&path).unwrap();
    let stripped = std::str::from_utf8(&original)
        .unwrap()
        .lines()
        .filter(|line| {
            let row: Value = serde_json::from_str(line).unwrap();
            row["type"] != kind
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(&path, stripped).unwrap();
    let rejected = Observed::prompt_success_written(&scene.rig, &scene.ledger, case.clone()).await;
    std::fs::write(&path, original).unwrap();
    assert!(matches!(rejected,
        Err(crate::method_executor::EvidenceError::WrongEffect { effect, .. })
            if effect == "PromptSucceeded"
    ));
    Observed::prompt_success_written(&scene.rig, &scene.ledger, case.clone())
        .await
        .unwrap();
    finish_success(scene, &case.session).await;
}

pub(super) async fn successful_v1_sampler_snapshot_control() {
    let (mut scene, mut case) = successful_v1_scene(success_script()).await;
    close_success(&mut scene, &mut case).await;
    assert!(PromptSuccessSnapshot::sampler_effect_matches(
        &case.before,
        &case.after,
        &case.followup_after
    ));
    assert!(
        !PromptSuccessSnapshot::sampler_effect_matches(
            &case.before,
            &case.before,
            &case.followup_after
        ),
        "a genuine no-submit snapshot cannot prove the completed sampler effect"
    );
    Observed::prompt_success_written(&scene.rig, &scene.ledger, case.clone())
        .await
        .unwrap();
    finish_success(scene, &case.session).await;
}

pub(super) async fn successful_v1_unfinished_owner_control() {
    let (blocked, started, release) = gated();
    let mut script = success_script();
    script.push(blocked);
    let (mut scene, case) = successful_v1_scene(script).await;
    let pending = RpcId::String("success-unfinished-owner".into());
    scene
        .begin(
            &pending,
            "session/prompt",
            prompt(&case.session, "OWNER_CONTROL_INPUT"),
        )
        .await;
    entered(&started).await;
    assert_eq!(scene.rig.sampler_counts().active_requests, 1);
    let rejected = Observed::prompt_success_written(&scene.rig, &scene.ledger, case.clone()).await;
    release.notify_one();
    assert_eq!(
        scene.response(&pending).await["result"]["stopReason"],
        "end_turn"
    );
    scene.owners_idle(&case.session).await;
    assert!(matches!(
        rejected,
        Err(crate::method_executor::EvidenceError::UnsettledBoundary)
    ));
    scene
        .finish(&case.session, &[("OWNER_CONTROL_INPUT", 1)])
        .await;
}

pub(super) async fn successful_v2_prompt_identity_controls() {
    let (scene, case) = shared::busy_v2_fork_scene().await;
    for id in [
        RpcId::String("1701".into()),
        case.id.clone(),
        case.followup.clone(),
    ] {
        let mut wrong = case.clone();
        wrong.admission = id;
        assert!(
            Observed::busy_v2_prompt_written(&scene.rig, &scene.ledger, wrong)
                .await
                .is_err()
        );
    }
    let mut wrong = case.clone();
    wrong.session = "prompt-absent-session".into();
    assert!(
        Observed::busy_v2_prompt_written(&scene.rig, &scene.ledger, wrong)
            .await
            .is_err()
    );
    let mut wrong = case.clone();
    wrong.method.version = 1;
    assert!(matches!(
        Observed::busy_v2_prompt_written(&scene.rig, &scene.ledger, wrong).await,
        Err(crate::method_executor::EvidenceError::WrongProtocolFlavor)
    ));
    let (other, other_case) = shared::busy_v2_fork_scene().await;
    let mut wrong = case.clone();
    wrong.before = other_case.before.clone();
    assert!(matches!(
        Observed::busy_v2_prompt_written(&scene.rig, &scene.ledger, wrong).await,
        Err(crate::method_executor::EvidenceError::WrongConnection)
    ));
    finish_success(other, &other_case.session).await;
    Observed::busy_v2_prompt_written(&scene.rig, &scene.ledger, case.clone())
        .await
        .unwrap();
    finish_success(scene, &case.session).await;
}

pub(super) async fn successful_v2_prompt_written_attribution_controls() {
    let (scene, pending, controls) = shared::begin_busy_v2_fork_with_controls(true).await;
    let (unobserved, other_written) = controls.expect("real pre-fork observations");
    let (mut scene, mut case) = shared::complete_busy_v2_fork(scene, pending).await;
    shared::retire_busy_v2_fork(&mut scene, &mut case).await;
    for before in [unobserved, other_written] {
        let mut wrong = case.clone();
        wrong.before = before;
        assert!(matches!(
            Observed::busy_v2_prompt_written(&scene.rig, &scene.ledger, wrong).await,
            Err(crate::method_executor::EvidenceError::WrittenNotConfirmed)
        ));
    }
    Observed::busy_v2_prompt_written(&scene.rig, &scene.ledger, case.clone())
        .await
        .unwrap();
    finish_success(scene, &case.session).await;
}

pub(super) async fn successful_v2_prompt_live_assistant_boundary_control() {
    let (scene, pending) = shared::begin_busy_v2_fork().await;
    assert!(pending.before.ready(true) && pending.after.ready(true));
    // The sampler gate is still held and both immutable snapshots were taken
    // by this actual rig. Call the live guard itself, before the fork validator.
    assert!(
        !crate::method_executor::busy_v2_prompt_live_assistant_matches(
            &scene.rig,
            &pending.before,
            &pending.after,
        )
    );
    let (mut scene, mut case) = shared::complete_busy_v2_fork(scene, pending).await;
    shared::retire_busy_v2_fork(&mut scene, &mut case).await;
    // The very same guard now sees the real completed same-session windows.
    assert!(
        crate::method_executor::busy_v2_prompt_live_assistant_matches(
            &scene.rig,
            &case.after,
            &case.completed,
        )
    );
    assert!(
        crate::method_executor::busy_v2_prompt_live_assistant_matches(
            &scene.rig,
            &case.completed,
            &case.next,
        )
    );
    // These are synthetic sensitivity controls: copy the real trace and remove
    // only its unique matching assistant frame; the rig/ledger stay unchanged.
    assert_eq!(
        crate::method_executor::busy_v2_prompt_live_assistant_removed_frame_control(
            &scene.rig,
            &case.after,
            &case.completed,
        ),
        Some(true),
        "synthetic removal of the unique first-turn assistant frame must be rejected"
    );
    assert_eq!(
        crate::method_executor::busy_v2_prompt_live_assistant_removed_frame_control(
            &scene.rig,
            &case.completed,
            &case.next,
        ),
        Some(true),
        "synthetic removal of the unique follow-up assistant frame must be rejected"
    );
    Observed::busy_v2_prompt_written(&scene.rig, &scene.ledger, case.clone())
        .await
        .unwrap();
    finish_success(scene, &case.session).await;
}

pub(super) async fn successful_v2_prompt_unfinished_owner_control() {
    let (scene, case) = shared::busy_v2_fork_scene().await;
    let mut wrong = case.clone();
    // This is the real sampler-gated owner before completion, not a fabricated
    // state or a claim that the already admitted response was not Written.
    wrong.completed = case.after.clone();
    assert!(matches!(
        Observed::busy_v2_prompt_written(&scene.rig, &scene.ledger, wrong).await,
        Err(crate::method_executor::EvidenceError::WrongEffect { effect, .. })
            if effect == "BusyForkRejected"
    ));
    Observed::busy_v2_prompt_written(&scene.rig, &scene.ledger, case.clone())
        .await
        .unwrap();
    finish_success(scene, &case.session).await;
}

pub(super) async fn busy_v2_fork_identity_controls() {
    let (scene, case) = shared::busy_v2_fork_scene().await;
    for id in [
        RpcId::String("1702".into()),
        case.admission.clone(),
        case.followup.clone(),
    ] {
        let mut wrong = case.clone();
        wrong.id = id;
        assert!(
            Observed::busy_fork_written(&scene.rig, &scene.ledger, wrong)
                .await
                .is_err()
        );
    }
    let mut wrong = case.clone();
    wrong.admission = RpcId::String("1701".into());
    assert!(
        Observed::busy_fork_written(&scene.rig, &scene.ledger, wrong)
            .await
            .is_err()
    );
    let mut wrong = case.clone();
    wrong.session = "busy-fork-absent-session".into();
    assert!(
        Observed::busy_fork_written(&scene.rig, &scene.ledger, wrong)
            .await
            .is_err()
    );
    let mut wrong = case.clone();
    wrong.method.version = 1;
    assert!(matches!(
        Observed::busy_fork_written(&scene.rig, &scene.ledger, wrong).await,
        Err(crate::method_executor::EvidenceError::WrongProtocolFlavor)
    ));
    let (other, other_case) = shared::busy_v2_fork_scene().await;
    let mut wrong = case.clone();
    wrong.before = other_case.before;
    assert!(matches!(
        Observed::busy_fork_written(&scene.rig, &scene.ledger, wrong).await,
        Err(crate::method_executor::EvidenceError::WrongConnection)
    ));
    finish_success(other, &other_case.session).await;
    Observed::busy_fork_written(&scene.rig, &scene.ledger, case.clone())
        .await
        .unwrap();
    finish_success(scene, &case.session).await;
}

pub(super) async fn busy_v2_fork_completed_owner_control() {
    let (scene, case) = shared::busy_v2_fork_scene().await;
    let mut wrong = case.clone();
    wrong.after = case.completed.clone();
    assert!(
        matches!(Observed::busy_fork_written(&scene.rig, &scene.ledger, wrong).await,
        Err(crate::method_executor::EvidenceError::WrongEffect { effect, .. }) if effect == "BusyForkOwner"),
        "genuine completed owner must reach the busy preservation guard"
    );
    Observed::busy_fork_written(&scene.rig, &scene.ledger, case.clone())
        .await
        .unwrap();
    finish_success(scene, &case.session).await;
}

pub(super) async fn busy_v2_fork_changed_sidecar_control() {
    let (scene, pending) = shared::begin_busy_v2_fork().await;
    let mut file =
        RestoreBusyForkFile::capture(scene.path(&pending.session).with_extension("config.json"));
    let changed = b"{\"mode\":\"Default\",\"compact_threshold\":7}\n";
    assert!(file.original.as_deref() != Some(changed.as_slice()));
    std::fs::write(&file.path, changed).unwrap();
    let changed_after =
        shared::busy_snapshot(&scene, &pending.session, Some(&pending.id), true).await;
    file.restore()
        .expect("restore actual sidecar bytes or absence");
    let (mut scene, mut case) = shared::complete_busy_v2_fork(scene, pending).await;
    shared::retire_busy_v2_fork(&mut scene, &mut case).await;
    let mut wrong = case.clone();
    wrong.after = changed_after;
    assert!(
        matches!(Observed::busy_fork_written(&scene.rig, &scene.ledger, wrong).await,
        Err(crate::method_executor::EvidenceError::WrongEffect { effect, .. }) if effect == "BusyForkConfig")
    );
    Observed::busy_fork_written(&scene.rig, &scene.ledger, case.clone())
        .await
        .unwrap();
    finish_success(scene, &case.session).await;
}

pub(super) async fn busy_v2_fork_missing_durable_user_control() {
    let (scene, pending) = shared::begin_busy_v2_fork().await;
    let mut file = RestoreBusyForkFile::capture(scene.path(&pending.session));
    let original = file.original.as_ref().expect("actual durable history");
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
    assert!(stripped.as_bytes() != original);
    std::fs::write(&file.path, stripped).unwrap();
    let changed_after =
        shared::busy_snapshot(&scene, &pending.session, Some(&pending.id), true).await;
    file.restore()
        .expect("restore actual JSONL before releasing sampler gate");
    let (mut scene, mut case) = shared::complete_busy_v2_fork(scene, pending).await;
    shared::retire_busy_v2_fork(&mut scene, &mut case).await;
    let mut wrong = case.clone();
    wrong.after = changed_after;
    assert!(
        matches!(Observed::busy_fork_written(&scene.rig, &scene.ledger, wrong).await,
        Err(crate::method_executor::EvidenceError::WrongEffect { effect, .. }) if effect == "BusyForkHistory")
    );
    Observed::busy_fork_written(&scene.rig, &scene.ledger, case.clone())
        .await
        .unwrap();
    finish_success(scene, &case.session).await;
}

pub(super) async fn busy_v2_fork_written_attribution_controls() {
    let (scene, pending) = shared::begin_busy_v2_fork().await;
    // Real state with an omitted observation, then the real admission's Written;
    // neither is invented or a claim that the fork response was not flushed.
    let unobserved = shared::busy_snapshot(&scene, &pending.session, None, true).await;
    let wrong_response =
        shared::busy_snapshot(&scene, &pending.session, Some(&pending.admission), true).await;
    let (mut scene, mut case) = shared::complete_busy_v2_fork(scene, pending).await;
    shared::retire_busy_v2_fork(&mut scene, &mut case).await;
    for after in [unobserved, wrong_response] {
        let mut wrong = case.clone();
        wrong.after = after;
        assert!(matches!(
            Observed::busy_fork_written(&scene.rig, &scene.ledger, wrong).await,
            Err(crate::method_executor::EvidenceError::WrittenNotConfirmed)
        ));
    }
    Observed::busy_fork_written(&scene.rig, &scene.ledger, case.clone())
        .await
        .unwrap();
    finish_success(scene, &case.session).await;
}

pub(super) async fn busy_v2_fork_live_private_recorder_control() {
    let (scene, pending) = shared::begin_busy_v2_fork().await;
    let (mut scene, mut case) = shared::complete_busy_v2_fork(scene, pending).await;
    // Actual closed connection/session, but the whole private recorder is still
    // alive. Its retained RequestPayload owners have not been manually cleared.
    assert!(
        matches!(Observed::busy_fork_written(&scene.rig, &scene.ledger, case.clone()).await,
        Err(crate::method_executor::EvidenceError::WrongEffect { effect, .. }) if effect == "BusyForkObserver")
    );
    shared::retire_busy_v2_fork(&mut scene, &mut case).await;
    Observed::busy_fork_written(&scene.rig, &scene.ledger, case.clone())
        .await
        .unwrap();
    finish_success(scene, &case.session).await;
}

pub(super) async fn busy_v1_fork_real_dimension() {
    let (scene, case) = shared::busy_v1_fork_scene().await;
    let observed = Observed::busy_v1_fork_written(&scene.rig, &scene.ledger, case.clone())
        .await
        .expect("real v1 busy fork registers");
    let manifest: Value =
        serde_json::from_str(include_str!("../fixtures/method_manifest.json")).unwrap();
    let mut coverage = crate::method_executor::ExecutionCoverage::from_manifest(&manifest);
    coverage.register(case.method.clone());
    coverage.record(observed).unwrap();
    use crate::method_executor::{Dimension, MethodKey};
    let v2 = MethodKey::new(2, "agent", "session/fork", "request");
    coverage.register(v2.clone());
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
        assert!(!coverage.has_dimension(&v2, dimension));
    }
    for id in [
        RpcId::String("1702".into()),
        case.admission.clone(),
        case.followup.clone(),
    ] {
        let mut wrong = case.clone();
        wrong.id = id;
        assert!(
            Observed::busy_v1_fork_written(&scene.rig, &scene.ledger, wrong)
                .await
                .is_err()
        );
    }
    let mut wrong = case.clone();
    wrong.method.version = 2;
    assert!(matches!(
        Observed::busy_v1_fork_written(&scene.rig, &scene.ledger, wrong).await,
        Err(crate::method_executor::EvidenceError::WrongProtocolFlavor)
    ));
    assert!(matches!(
        Observed::busy_v1_completed_owner_control(&scene.rig, &scene.ledger, case.clone()).await,
        Err(crate::method_executor::EvidenceError::WrongEffect { effect, .. }) if effect == "BusyForkOwner"
    ));
    let mut wrong = case.clone();
    wrong.before = case.completed.clone();
    assert!(matches!(
        Observed::busy_v1_fork_written(&scene.rig, &scene.ledger, wrong).await,
        Err(crate::method_executor::EvidenceError::LiveSequenceNotProven)
    ));
    let (other, other_case) = shared::busy_v1_fork_scene().await;
    let mut wrong = case.clone();
    wrong.before = other_case.before.clone();
    assert!(matches!(
        Observed::busy_v1_fork_written(&scene.rig, &scene.ledger, wrong).await,
        Err(crate::method_executor::EvidenceError::WrongConnection)
    ));
    finish_success(other, &other_case.session).await;
    let (v2, v2_case) = shared::busy_v2_fork_scene().await;
    assert!(matches!(
        Observed::busy_v1_fork_written(&v2.rig, &v2.ledger, v2_case.clone()).await,
        Err(crate::method_executor::EvidenceError::WrongProtocolFlavor)
    ));
    finish_success(v2, &v2_case.session).await;
    finish_success(scene, &case.session).await;
}
