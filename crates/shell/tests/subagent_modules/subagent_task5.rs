//! Task 5: shutdown, parent rewind, store recovery, eviction, and disk reload.
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chat::rewind::{load_points, rewind_points_path, CheckpointTaint, FileSnapshot, RewindPoint};
use protocol::{TokenUsage, UsageCompleteness};
use sampler::{SamplingError, SamplingEvent, ScriptedResponse};
use shell::session::{RewindRecheckHold, RewindReport, ShutdownTestHold};
use shell::{
    AgentRecord, AgentTreeManager, ChildConfigResolver, ChildSessionConfig, ConfigRef,
    ConfigSourceRef, CredentialRef, PersistedChildConfig, ReloadConfigError, SessionCommand,
    SpawnPause, SubagentBoot, SubagentError, SubagentStore, AGENT_RECORD_VERSION,
};
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tools::{AgentMessageMode, AgentSnapshot, AgentStatus, ForkTurns, PermissionHandle};

use super::{completed, gate, wait_until, ParentFixture};

const REFUSAL: &str = "Rewind refused: the range contains a subagent checkpoint. Subagents are still running. File edits already made are kept.";

fn test_uuid(index: u128) -> String {
    format!(
        "{:08x}-{:04x}-4{:03x}-8{:03x}-{:012x}",
        (index >> 96) as u32,
        ((index >> 80) & 0xffff) as u16,
        ((index >> 64) & 0x0fff) as u16,
        ((index >> 48) & 0x0fff) as u16,
        index & 0xffff_ffff_ffff
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_shutdown() {
    Box::pin(double_unload_frees_one_slot()).await;
    Box::pin(shutdown_failure_keeps_resident()).await;
    Box::pin(full_pool_unloads_oldest_idle_only()).await;
    Box::pin(unloaded_completed_reloads_from_store()).await;
    Box::pin(unloaded_terminated_send_is_not_resumable()).await;
    Box::pin(resident_interrupted_send_returns_to_running()).await;
    Box::pin(close_all_aggregates_and_reopens()).await;
    Box::pin(shutdown_rejects_new_spawns()).await;
    Box::pin(dropped_stop_future_still_finishes()).await;
    Box::pin(batch_stop_shares_one_budget()).await;
    Box::pin(batch_stop_untracks_finished_child_when_budget_is_spent()).await;
    Box::pin(delete_does_not_start_when_shutdown_fails()).await;
    Box::pin(dropped_session_shutdown_still_collects()).await;
    Box::pin(failed_session_shutdown_stays_visible()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_parent_rewind() {
    Box::pin(subagent_taint_refuses_without_stopping_children()).await;
    Box::pin(clean_rewind_keeps_files_usage_and_resumable_children()).await;
    Box::pin(other_taints_still_rewind_conversation_and_usage()).await;
    Box::pin(recheck_mark_refuses_and_restores_admission()).await;
    Box::pin(uncommitted_reservation_without_mark_is_cancelled()).await;
    Box::pin(open_agents_taint_new_turns_until_unload()).await;
    Box::pin(failed_close_barrier_survives_rewind()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_store() {
    subagent_store_recovery_and_reload().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_spawn_remains_available_after_64_healthy_records() {
    let fixture = ParentFixture::boot_with_scripts(1, many_completed(68)).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let mut paths = Vec::new();
    for index in 0..64 {
        let path = spawn_ok(&manager, &format!("healthy_{index}")).await;
        wait_status(&manager, &path, AgentStatus::Completed).await;
        paths.push(path);
    }
    let snaps = manager.snapshots().await.expect("64 healthy records");
    let children: Vec<_> = snaps
        .iter()
        .filter(|row| row.canonical_path != "/root")
        .collect();
    assert_eq!(children.len(), 64);
    assert!(children.iter().all(|row| row.resumable));

    let path_65 = spawn_ok(&manager, "sixty_fifth").await;
    wait_status(&manager, &path_65, AgentStatus::Completed).await;
    paths.push(path_65);
    fixture.factory.fail_next_creates(1);
    let failed = spawn_raw(&manager, "factory_fail_full", &CancellationToken::new())
        .await
        .expect_err("factory failure");
    assert!(matches!(failed, SubagentError::Runtime(_)));
    let path_after_fail = spawn_ok(&manager, "after_factory_failure").await;
    wait_status(&manager, &path_after_fail, AgentStatus::Completed).await;
    paths.push(path_after_fail);

    let pause = gate(SpawnPause::BeforeFactoryReturn);
    fixture.factory.set_return_gate(Some(pause.clone()));
    let cancel = CancellationToken::new();
    let cancelled = {
        let manager = manager.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move { spawn_raw(&manager, "cancel_full", &cancel).await })
    };
    timeout(Duration::from_secs(5), pause.entered.notified())
        .await
        .expect("child factory entered");
    cancel.cancel();
    fixture.factory.set_return_gate(None);
    pause.release.notify_waiters();
    assert_eq!(
        timeout(Duration::from_secs(5), cancelled)
            .await
            .expect("cancelled spawn settled")
            .expect("spawn task")
            .expect_err("cancelled spawn"),
        SubagentError::Cancelled
    );
    let path_after_cancel = spawn_ok(&manager, "after_cancelled_create").await;
    wait_status(&manager, &path_after_cancel, AgentStatus::Completed).await;
    paths.push(path_after_cancel);

    let all_snaps = manager.snapshots().await.expect("all snapshots");
    let non_root: Vec<_> = all_snaps
        .iter()
        .filter(|row| row.canonical_path != "/root")
        .collect();
    assert_eq!(non_root.len(), 67);
    assert_eq!(non_root.iter().filter(|row| row.resident).count(), 4);
    for path in paths {
        assert!(lookup_by_path(&manager, &path).await.resumable, "{path}");
    }
    let report = manager
        .on_host_shutdown_flush()
        .await
        .expect("shutdown after retries");
    assert!(report.is_clean(), "{report:?}");
    assert!(!manager.has_open_agents());
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_pending_recovery_is_idempotent() {
    let fixture = ParentFixture::boot().await;
    let spec = fixture
        .handle
        .snapshot_for_subagent()
        .await
        .unwrap()
        .reload_spec;
    let sid = test_uuid(0x3001);
    let store = SubagentStore::open(fixture.handle.session_path()).unwrap();
    let record = sample_record(
        &fixture.handle.session_id(),
        &sid,
        "pending_orphan",
        spec,
        AgentStatus::PendingInit,
        false,
        None,
        "2026-10-11T00:00:00.000Z",
    );
    store.write_record(&record).unwrap();

    for pass in 1..=3 {
        let boot = SubagentBoot::load(fixture.handle.session_path(), fixture.resolver.as_ref())
            .await
            .unwrap_or_else(|err| panic!("recovery pass {pass}: {err:?}"));
        let manager = fixture.manager_with_boot(boot, Arc::clone(&fixture.resolver));
        let recovered = manager.snapshot(&sid).expect("uncommitted tombstone");
        assert_eq!(recovered.status, AgentStatus::Interrupted);
        assert!(!recovered.resident);
        assert!(!recovered.resumable);
        assert!(recovered.session_path.is_none());
        let send = manager
            .send_agent_message(
                &fixture.handle.session_id(),
                "/root/pending_orphan",
                AgentMessageMode::Steer,
                "cannot resume an uncommitted child".into(),
                None,
                &format!("call-pend-{pass}"),
                &CancellationToken::new(),
            )
            .await
            .expect_err("uncommitted tombstone");
        assert!(matches!(send, SubagentError::NotResumable(_)), "{send:?}");
        let _ = manager.on_host_shutdown_flush().await.unwrap();
    }
    assert_eq!(fixture.factory.create_count(), 0);
    fixture.handle.shutdown().await.unwrap();
    fixture.handle.shutdown_history().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_recovery_rejects_missing_paths_outside_uncommitted_tombstones() {
    let fixture = ParentFixture::boot().await;
    let spec = fixture
        .handle
        .snapshot_for_subagent()
        .await
        .unwrap()
        .reload_spec;
    let store = SubagentStore::open(fixture.handle.session_path()).unwrap();
    let sid = test_uuid(0x3002);
    let base = sample_record(
        &fixture.handle.session_id(),
        &sid,
        "bad_missing_path",
        spec,
        AgentStatus::Interrupted,
        false,
        None,
        "2026-10-11T00:00:00.000Z",
    );
    let mut cases = Vec::new();
    for status in [
        AgentStatus::Completed,
        AgentStatus::Errored,
        AgentStatus::Running,
    ] {
        for resumable in [false, true] {
            let mut record = base.clone();
            record.status = status;
            record.snapshot.status = status;
            record.resumable = resumable;
            record.snapshot.resumable = resumable;
            cases.push(record);
        }
    }
    // Interrupted + resumable=true without session_path is corrupt.
    let mut interrupted_resumable = base.clone();
    interrupted_resumable.resumable = true;
    interrupted_resumable.snapshot.resumable = true;
    cases.push(interrupted_resumable);
    // Record status != snapshot status is corrupt.
    let mut mismatch = base.clone();
    mismatch.snapshot.status = AgentStatus::Completed;
    cases.push(mismatch);
    // Record failure present when session_path is None is corrupt.
    let mut record_failure = base.clone();
    record_failure.reload_failure = Some(ReloadConfigError::SourceMissing);
    cases.push(record_failure);
    let mut snapshot_failure = base;
    snapshot_failure.snapshot.reload_failure = Some("source_missing".into());
    cases.push(snapshot_failure);

    for record in cases {
        store.write_record(&record).unwrap();
        let error = SubagentBoot::load(fixture.handle.session_path(), fixture.resolver.as_ref())
            .await
            .err()
            .expect("missing transcript is corrupt");
        assert!(matches!(error, SubagentError::Persistence(_)), "{record:?}");
    }
    fixture.handle.shutdown().await.unwrap();
    fixture.handle.shutdown_history().await.unwrap();
}

async fn double_unload_frees_one_slot() {
    let fixture = ParentFixture::boot_with_scripts(1, many_completed(8)).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let mut paths = Vec::new();
    for index in 0..4 {
        let p = spawn_ok(&manager, &format!("idle_{index}")).await;
        wait_status(&manager, &p, AgentStatus::Completed).await;
        paths.push(p);
    }
    let first = manager.clone();
    let second = manager.clone();
    let cancel_a = CancellationToken::new();
    let cancel_b = CancellationToken::new();
    let (left, right) = tokio::join!(
        spawn_raw(&first, "extra_a", &cancel_a),
        spawn_raw(&second, "extra_b", &cancel_b),
    );
    assert!(left.is_ok(), "{left:?}");
    assert!(right.is_ok(), "{right:?}");
    let snaps = manager.snapshots().await.expect("snapshots");
    let children: Vec<_> = snaps
        .iter()
        .filter(|row| row.canonical_path != "/root")
        .collect();
    let resident = children.iter().filter(|row| row.resident).count();
    let unloaded = children.iter().filter(|row| !row.resident).count();
    assert_eq!(resident, 4, "{children:?}");
    assert_eq!(unloaded, 2, "{children:?}");
    assert!(manager.has_open_agents());
    let _ = manager.shutdown_descendants().await.unwrap();
    fixture.close().await;
}

async fn shutdown_failure_keeps_resident() {
    let fixture = ParentFixture::boot_with_scripts(
        1,
        vec![
            vec![completed("oldest")],
            vec![ScriptedResponse::HangUntilCancel],
            vec![ScriptedResponse::HangUntilCancel],
            vec![ScriptedResponse::HangUntilCancel],
            vec![completed("needs_a_slot")],
            vec![completed("still_full")],
        ],
    )
    .await;
    fixture.open_checkpoint().await;
    arm_failed_shutdown(&fixture);
    let manager = fixture.manager();
    let oldest = spawn_ok(&manager, "oldest").await;
    wait_status(&manager, &oldest, AgentStatus::Completed).await;
    for index in 0..3 {
        let p = spawn_ok(&manager, &format!("peer_{index}")).await;
        wait_status(&manager, &p, AgentStatus::Running).await;
    }
    let blocked = spawn_raw(&manager, "needs_a_slot", &CancellationToken::new())
        .await
        .expect_err("unload must fail");
    assert!(
        matches!(blocked, SubagentError::Runtime(ref text) if text.contains("cleanup") || text.contains("oldest")),
        "{blocked:?}"
    );
    let kept = lookup_by_path(&manager, &oldest).await;
    assert!(kept.resident);
    assert!(kept.resumable);
    assert_eq!(kept.status, AgentStatus::Completed);
    let again = spawn_raw(&manager, "still_full", &CancellationToken::new())
        .await
        .expect_err("failed resident still occupies a slot");
    assert!(matches!(
        again,
        SubagentError::Runtime(_) | SubagentError::CapacityExceeded
    ));
    assert!(lookup_by_path(&manager, &oldest).await.resident);
    let _ = manager.shutdown_descendants().await;
    close_with_failed_child(&fixture, &oldest).await;
}

async fn full_pool_unloads_oldest_idle_only() {
    let scripts = vec![
        vec![completed("old")],
        vec![failed_script()],
        vec![ScriptedResponse::HangUntilCancel],
        vec![ScriptedResponse::HangUntilCancel],
        vec![completed("new")],
    ];
    let fixture = ParentFixture::boot_with_scripts(1, scripts).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let oldest = spawn_ok(&manager, "oldest_idle").await;
    wait_status(&manager, &oldest, AgentStatus::Completed).await;
    let errored = spawn_ok(&manager, "errored_idle").await;
    wait_status(&manager, &errored, AgentStatus::Errored).await;
    let interrupted = spawn_ok(&manager, "interrupted_idle").await;
    wait_status(&manager, &interrupted, AgentStatus::Running).await;
    manager
        .interrupt_agent(
            &fixture.handle.session_id(),
            &interrupted,
            None,
            "int-1",
            &CancellationToken::new(),
        )
        .await
        .expect("interrupt");
    wait_status(&manager, &interrupted, AgentStatus::Interrupted).await;
    let running = spawn_ok(&manager, "still_running").await;
    wait_status(&manager, &running, AgentStatus::Running).await;
    manager
        .send_agent_message(
            &fixture.handle.session_id(),
            &running,
            AgentMessageMode::Queue,
            "stay queued".into(),
            Some("t1"),
            "q-stay",
            &CancellationToken::new(),
        )
        .await
        .expect("queue follow-up");
    let created = spawn_ok(&manager, "fifth").await;
    let oldest_snap = lookup_by_path(&manager, &oldest).await;
    assert!(!oldest_snap.resident);
    assert!(oldest_snap.resumable);
    assert_eq!(oldest_snap.status, AgentStatus::Completed);
    for path in [&errored, &interrupted, &running, &created] {
        assert!(lookup_by_path(&manager, path).await.resident, "{path}");
    }
    assert_eq!(
        lookup_by_path(&manager, &running).await.status,
        AgentStatus::Running
    );
    assert_eq!(
        lookup_by_path(&manager, &interrupted).await.status,
        AgentStatus::Interrupted
    );
    let _ = manager.shutdown_descendants().await;
    fixture.close().await;
}

struct KeepTemplateResolver(ChildSessionConfig);

#[async_trait]
impl ChildConfigResolver for KeepTemplateResolver {
    async fn resolve(
        &self,
        saved: &PersistedChildConfig,
    ) -> Result<ChildSessionConfig, ReloadConfigError> {
        let mut rebuilt = self.0.clone();
        rebuilt.reload_spec = saved.clone();
        Ok(rebuilt)
    }
}

async fn unloaded_completed_reloads_from_store() {
    let fixture = ParentFixture::boot_with_scripts(2, many_completed(6)).await;
    fixture.open_checkpoint().await;
    let template = fixture.handle.snapshot_for_subagent().await.unwrap();
    let resolver: Arc<dyn ChildConfigResolver> = Arc::new(KeepTemplateResolver(template));
    let store = SubagentStore::open(fixture.handle.session_path()).unwrap();
    let manager = fixture.manager_with_boot(SubagentBoot::empty(store), resolver);
    let target = spawn_ok(&manager, "remember_config").await;
    wait_status(&manager, &target, AgentStatus::Completed).await;
    for index in 0..3 {
        let peer = spawn_ok(&manager, &format!("fill_{index}")).await;
        wait_status(&manager, &peer, AgentStatus::Completed).await;
    }
    let _fifth = spawn_ok(&manager, "evict_oldest").await;
    let unloaded = lookup_by_path(&manager, &target).await;
    assert!(!unloaded.resident);
    assert!(unloaded.resumable);
    let path = unloaded.session_path.clone().expect("session path");
    let jsonl_before = jsonl_count(&fixture.store_dir);
    let creates = fixture.factory.create_count();
    fixture.finish_turn().await;
    fixture
        .handle
        .set_route("startup".into(), "startup-model".into())
        .await
        .expect("switch parent");
    fixture.open_checkpoint().await;
    let sent = manager
        .send_agent_message(
            &fixture.handle.session_id(),
            &target,
            AgentMessageMode::Steer,
            "reload from store".into(),
            Some("t2"),
            "call-reload-store",
            &CancellationToken::new(),
        )
        .await
        .expect("store reload");
    assert!(sent.accepted && !sent.message_id.is_empty());
    assert_eq!(fixture.factory.create_count(), creates);
    assert_eq!(jsonl_count(&fixture.store_dir), jsonl_before);
    let restored = lookup_by_path(&manager, &target).await;
    assert_eq!(restored.session_path.as_deref(), Some(path.as_str()));
    assert!(restored.resident);
    assert!(restored.resumable);
    assert_eq!(restored.status, AgentStatus::Running);
    {
        let models = fixture.seen_models.lock().expect("models");
        assert_eq!(models.last().map(String::as_str), Some("switched-model"));
    }
    let _ = manager.shutdown_descendants().await;
    fixture.close().await;
}

async fn unloaded_terminated_send_is_not_resumable() {
    let scripts = vec![
        vec![ScriptedResponse::HangUntilCancel],
        vec![completed("b")],
    ];
    let fixture = ParentFixture::boot_with_scripts(1, scripts).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let target = spawn_ok(&manager, "terminate_me").await;
    wait_status(&manager, &target, AgentStatus::Running).await;
    let report = manager.terminate_agent(&target).await.expect("terminate");
    assert!(report.is_clean(), "{report:?}");
    let snap = lookup_by_path(&manager, &target).await;
    assert_eq!(snap.status, AgentStatus::Shutdown);
    assert!(!snap.resident);
    assert!(!snap.resumable);
    let error = manager
        .send_agent_message(
            &fixture.handle.session_id(),
            &target,
            AgentMessageMode::Steer,
            "again".into(),
            Some("t1"),
            "call-after-term",
            &CancellationToken::new(),
        )
        .await
        .expect_err("terminated is not resumable");
    assert!(matches!(error, SubagentError::NotResumable(_)), "{error:?}");
    let _ = manager.shutdown_descendants().await;
    fixture.close().await;
}

async fn resident_interrupted_send_returns_to_running() {
    let fixture = ParentFixture::boot_with_scripts(1, many_hang(2)).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let target = spawn_ok(&manager, "cancel_resident").await;
    wait_status(&manager, &target, AgentStatus::Running).await;
    manager
        .interrupt_agent(
            &fixture.handle.session_id(),
            &target,
            None,
            "int-res",
            &CancellationToken::new(),
        )
        .await
        .expect("interrupt");
    wait_status(&manager, &target, AgentStatus::Interrupted).await;
    let before = lookup_by_path(&manager, &target).await;
    assert!(before.resident);
    assert!(before.resumable);
    manager
        .send_agent_message(
            &fixture.handle.session_id(),
            &target,
            AgentMessageMode::Steer,
            "resume resident".into(),
            Some("t1"),
            "call-res-int",
            &CancellationToken::new(),
        )
        .await
        .expect("resident interrupted accepts send");
    wait_status(&manager, &target, AgentStatus::Running).await;
    let after = lookup_by_path(&manager, &target).await;
    assert!(after.resident);
    assert!(after.resumable);
    let _ = manager.shutdown_descendants().await;
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_internal_stop_of_running_turn_stays_interrupted_resumable_and_shutdown_is_not() {
    let fixture =
        ParentFixture::boot_with_scripts(1, vec![vec![ScriptedResponse::HangUntilCancel]]).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let target = spawn_ok(&manager, "unfinished").await;
    wait_status(&manager, &target, AgentStatus::Running).await;
    let report = manager.shutdown_descendants().await.expect("stop");
    assert!(report.is_clean(), "{report:?}");
    let snapshot = lookup_by_path(&manager, &target).await;
    assert_eq!(snapshot.status, AgentStatus::Interrupted);
    assert!(!snapshot.resident);
    assert!(snapshot.resumable);

    // Terminated record cannot be resumed.
    let term_report = manager.terminate_agent(&target).await.expect("terminate");
    assert!(term_report.is_clean(), "{term_report:?}");
    let send = manager
        .send_agent_message(
            &fixture.handle.session_id(),
            &target,
            AgentMessageMode::Queue,
            "must be rejected".into(),
            Some("t1"),
            "call-term-send",
            &CancellationToken::new(),
        )
        .await
        .expect_err("terminated stop");
    assert!(matches!(send, SubagentError::NotResumable(_)), "{send:?}");
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_shutdown_record_crash_recovery_is_not_resumable() {
    let fixture = ParentFixture::boot().await;
    let spec = fixture
        .handle
        .snapshot_for_subagent()
        .await
        .unwrap()
        .reload_spec;
    let sid = test_uuid(0x4001);
    let tx_path = fixture.store_dir.join("child.jsonl");
    std::fs::write(&tx_path, "{\"schema_version\":4}\n").unwrap();
    let record = sample_record(
        &fixture.handle.session_id(),
        &sid,
        "shutdown_node",
        spec,
        AgentStatus::Shutdown,
        true,
        Some(tx_path.display().to_string()),
        "2026-10-12T00:00:00.000Z",
    );
    let store = SubagentStore::open(fixture.handle.session_path()).unwrap();
    store.write_record(&record).unwrap();

    for pass in 1..=2 {
        let boot = SubagentBoot::load(fixture.handle.session_path(), fixture.resolver.as_ref())
            .await
            .unwrap_or_else(|err| panic!("recovery pass {pass}: {err:?}"));
        let manager = fixture.manager_with_boot(boot, Arc::clone(&fixture.resolver));
        let recovered = manager.snapshot(&sid).expect("shutdown record");
        assert_eq!(recovered.status, AgentStatus::Shutdown);
        assert!(!recovered.resident);
        assert!(!recovered.resumable);
        let send = manager
            .send_agent_message(
                &fixture.handle.session_id(),
                "/root/shutdown_node",
                AgentMessageMode::Steer,
                "must be rejected".into(),
                None,
                &format!("call-sd-{pass}"),
                &CancellationToken::new(),
            )
            .await
            .expect_err("recovered shutdown");
        assert!(matches!(send, SubagentError::NotResumable(_)), "{send:?}");
        let _ = manager.on_host_shutdown_flush().await.unwrap();
    }
    assert_eq!(fixture.factory.create_count(), 0);
    fixture.handle.shutdown().await.unwrap();
    fixture.handle.shutdown_history().await.unwrap();
}

async fn close_all_aggregates_and_reopens() {
    let fixture = ParentFixture::boot_with_scripts(1, many_completed(4)).await;
    fixture.open_checkpoint().await;
    arm_failed_shutdown(&fixture);
    let manager = fixture.manager();
    let failed = spawn_ok(&manager, "fails_stop").await;
    wait_status(&manager, &failed, AgentStatus::Completed).await;
    let stopped = spawn_ok(&manager, "stops_clean").await;
    wait_status(&manager, &stopped, AgentStatus::Completed).await;
    let report = manager
        .shutdown_descendants()
        .await
        .expect("descendant cleanup returns report");
    assert!(!report.is_clean(), "{report:?}");
    assert!(
        report.unconfirmed_agent_paths.contains(&failed),
        "{report:?}"
    );
    assert!(
        !report.unconfirmed_agent_paths.contains(&stopped),
        "{report:?}"
    );
    assert!(lookup_by_path(&manager, &failed).await.resident);
    assert!(!lookup_by_path(&manager, &stopped).await.resident);
    // Reopened admission allows spawning again after shutdown_descendants barrier exits.
    let reopened = spawn_ok(&manager, "reopened_spawn").await;
    assert_eq!(reopened, "/root/reopened_spawn");
    let _ = manager.on_host_shutdown_flush().await;
    close_with_failed_child(&fixture, &failed).await;

    let fixture = ParentFixture::boot_with_scripts(1, many_completed(3)).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let id = spawn_ok(&manager, "close_me").await;
    wait_status(&manager, &id, AgentStatus::Completed).await;
    let report = manager
        .shutdown_descendants()
        .await
        .expect("shutdown_descendants");
    assert!(report.is_clean(), "{report:?}");
    assert!(!lookup_by_path(&manager, &id).await.resident);
    spawn_ok(&manager, "after_reopen").await;
    let host_report = manager
        .on_host_shutdown_flush()
        .await
        .expect("permanent flush");
    assert!(host_report.is_clean(), "{host_report:?}");
    let denied = spawn_raw(&manager, "after_shutdown", &CancellationToken::new())
        .await
        .expect_err("closed");
    assert_eq!(denied, SubagentError::ShuttingDown);
    fixture.close().await;
}

async fn shutdown_rejects_new_spawns() {
    let fixture = ParentFixture::boot().await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let id = spawn_ok(&manager, "one").await;
    wait_status(&manager, &id, AgentStatus::Completed).await;
    manager.on_host_shutdown_flush().await.expect("shutdown");
    let error = spawn_raw(&manager, "nope", &CancellationToken::new())
        .await
        .expect_err("shutdown");
    assert_eq!(error, SubagentError::ShuttingDown);
    let send = manager
        .send_agent_message(
            &fixture.handle.session_id(),
            &id,
            AgentMessageMode::Steer,
            "nope".into(),
            Some("t1"),
            "call-after-host-sd",
            &CancellationToken::new(),
        )
        .await
        .expect_err("send closed");
    assert_eq!(send, SubagentError::ShuttingDown);
    fixture.close().await;
}

async fn dropped_stop_future_still_finishes() {
    let fixture = ParentFixture::boot_with_scripts(1, vec![vec![completed("drop")]]).await;
    fixture.open_checkpoint().await;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    *fixture.next_shutdown_hold.lock().expect("hold") = Some(ShutdownTestHold {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
        fail_with: None,
    });
    let manager = fixture.manager();
    let target = spawn_ok(&manager, "held").await;
    wait_status(&manager, &target, AgentStatus::Completed).await;
    let worker = manager.clone();
    let task = tokio::spawn(async move {
        worker
            .evict_lru_victim(&std::collections::HashSet::new(), &CancellationToken::new())
            .await
    });
    timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("stop started");
    task.abort();
    let _ = task.await;
    release.notify_waiters();
    wait_until(|| manager.resident_subagent_count() == 0).await;
    let snap = lookup_by_path(&manager, &target).await;
    assert!(!snap.resident);
    assert!(snap.resumable);
    fixture.close().await;
}

async fn batch_stop_shares_one_budget() {
    let fixture = ParentFixture::boot_with_scripts(1, many_completed(2)).await;
    fixture.open_checkpoint().await;
    let release_a = Arc::new(Notify::new());
    let release_b = Arc::new(Notify::new());
    *fixture.next_shutdown_hold.lock().expect("hold") = Some(ShutdownTestHold {
        started: Arc::new(Notify::new()),
        release: Arc::clone(&release_a),
        fail_with: None,
    });
    let manager = fixture.manager();
    let first = spawn_ok(&manager, "hang_stop_a").await;
    wait_status(&manager, &first, AgentStatus::Completed).await;
    *fixture.next_shutdown_hold.lock().expect("hold") = Some(ShutdownTestHold {
        started: Arc::new(Notify::new()),
        release: Arc::clone(&release_b),
        fail_with: None,
    });
    let second = spawn_ok(&manager, "hang_stop_b").await;
    wait_status(&manager, &second, AgentStatus::Completed).await;
    let started_at = Instant::now();
    let report = manager
        .shutdown_descendants()
        .await
        .expect("cleanup report");
    let elapsed = started_at.elapsed();
    assert!(
        elapsed < Duration::from_secs(20),
        "budget too slow: {elapsed:?}"
    );
    assert!(
        elapsed >= Duration::from_secs(14),
        "budget too fast: {elapsed:?}"
    );
    assert!(report.timed_out, "{report:?}");
    assert!(
        report.unconfirmed_agent_paths.contains(&first),
        "{report:?}"
    );
    assert!(
        report.unconfirmed_agent_paths.contains(&second),
        "{report:?}"
    );
    assert!(lookup_by_path(&manager, &first).await.resident);
    assert!(lookup_by_path(&manager, &second).await.resident);
    release_a.notify_waiters();
    release_b.notify_waiters();
    fixture.close().await;
}

async fn batch_stop_untracks_finished_child_when_budget_is_spent() {
    let fixture = ParentFixture::boot_with_scripts(1, many_completed(2)).await;
    fixture.open_checkpoint().await;
    let release = Arc::new(Notify::new());
    *fixture.next_shutdown_hold.lock().expect("hold") = Some(ShutdownTestHold {
        started: Arc::new(Notify::new()),
        release: Arc::clone(&release),
        fail_with: None,
    });
    let manager = fixture.manager();
    let slow = spawn_ok(&manager, "slow_stop").await;
    wait_status(&manager, &slow, AgentStatus::Completed).await;
    let fast = spawn_ok(&manager, "fast_stop").await;
    wait_status(&manager, &fast, AgentStatus::Completed).await;
    let started_at = Instant::now();
    let report = manager
        .shutdown_descendants()
        .await
        .expect("slow child cleanup report");
    let elapsed = started_at.elapsed();
    assert!(
        elapsed < Duration::from_secs(20),
        "budget too slow: {elapsed:?}"
    );
    assert!(
        elapsed >= Duration::from_secs(14),
        "budget too fast: {elapsed:?}"
    );
    assert!(report.timed_out, "{report:?}");
    assert!(report.unconfirmed_agent_paths.contains(&slow), "{report:?}");
    assert!(
        !report.unconfirmed_agent_paths.contains(&fast),
        "{report:?}"
    );
    assert!(!lookup_by_path(&manager, &fast).await.resident);
    assert!(lookup_by_path(&manager, &slow).await.resident);
    release.notify_one();
    let slow_probe = fixture.observed.lock().expect("obs")[0].probe.clone();
    wait_until(|| slow_probe.exited()).await;
    let retry = manager.shutdown_descendants().await.expect("late retry ok");
    assert!(retry.is_clean(), "{retry:?}");
    assert!(!lookup_by_path(&manager, &slow).await.resident);
    fixture.close().await;
}

async fn failed_session_shutdown_stays_visible() {
    let fixture = ParentFixture::boot().await;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    fixture
        .handle
        .set_shutdown_test_hold(Some(ShutdownTestHold {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            fail_with: Some("cleanup failed".into()),
        }));
    let first_handle = Arc::clone(&fixture.handle);
    let first = tokio::spawn(async move { first_handle.shutdown().await });
    timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("shutdown held");
    let second_handle = Arc::clone(&fixture.handle);
    let second = tokio::spawn(async move { second_handle.shutdown().await });
    tokio::task::yield_now().await;
    release.notify_one();
    let first_result = timeout(Duration::from_secs(3), first)
        .await
        .expect("first shutdown")
        .expect("join");
    let second_result = timeout(Duration::from_secs(3), second)
        .await
        .expect("second shutdown")
        .expect("join");
    assert_eq!(first_result, Err("cleanup failed".into()));
    assert_eq!(second_result, Err("cleanup failed".into()));
    let third = timeout(Duration::from_secs(3), fixture.handle.shutdown())
        .await
        .expect("stopped shutdown");
    assert_eq!(third, Err("cleanup failed".into()));
    fixture.handle.shutdown_history().await.unwrap();
}

async fn delete_does_not_start_when_shutdown_fails() {
    let fixture = ParentFixture::boot_with_scripts(1, vec![vec![completed("delete")]]).await;
    fixture.open_checkpoint().await;
    arm_failed_shutdown(&fixture);
    let manager = fixture.manager();
    let target = spawn_ok(&manager, "keep_artifacts").await;
    wait_status(&manager, &target, AgentStatus::Completed).await;
    let sid = lookup_by_path(&manager, &target).await.session_id;
    let error = fixture.handle.delete().await.expect_err("delete");
    assert!(!error.is_empty());
    assert!(fixture.handle.session_path().exists());
    assert!(fixture.store_dir.join(format!("{sid}.meta.json")).exists());
    close_with_failed_child(&fixture, &target).await;
}

async fn dropped_session_shutdown_still_collects() {
    let fixture = ParentFixture::boot().await;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    fixture
        .handle
        .set_shutdown_test_hold(Some(ShutdownTestHold {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            fail_with: None,
        }));
    let handle = Arc::clone(&fixture.handle);
    let task = tokio::spawn(async move { handle.shutdown().await });
    timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("parent shutdown held");
    task.abort();
    let _ = task.await;
    release.notify_waiters();
    let probe = fixture.handle.actor_exit_probe();
    wait_until(|| probe.exited()).await;
    let second = timeout(Duration::from_secs(3), fixture.handle.shutdown())
        .await
        .expect("second shutdown did not stick");
    assert!(second.is_ok());
    fixture.handle.shutdown_history().await.unwrap();
}

async fn subagent_taint_refuses_without_stopping_children() {
    let fixture =
        ParentFixture::boot_with_scripts(1, vec![vec![ScriptedResponse::HangUntilCancel]]).await;
    let manager = fixture.manager();
    fixture.open_checkpoint().await;
    let target = spawn_ok(&manager, "keep_running").await;
    wait_status(&manager, &target, AgentStatus::Running).await;
    let taints = fixture.finish_turn().await;
    assert!(taints
        .iter()
        .any(|taint| matches!(taint, CheckpointTaint::Subagent { .. })));
    seed_usage(&fixture).await;
    let edited = fixture.handle.cwd().join("edited.txt");
    std::fs::write(&edited, b"new-bytes").expect("edit");
    let items_before = fixture.handle.items().await.expect("items");
    let points_before = load_points(&rewind_points_path(&fixture.handle.session_path()))
        .await
        .expect("points");
    let target_idx = points_before[0].prompt_index;
    rewrite_point_before(
        &fixture.handle.session_path(),
        target_idx,
        &edited,
        "old-bytes",
    )
    .await;
    let report = rewind(&fixture.handle, target_idx).await;
    assert_eq!(report.message, REFUSAL);
    assert!(report.restored.is_empty());
    assert!(report.deleted.is_empty());
    assert_eq!(std::fs::read(&edited).expect("file"), b"new-bytes");
    assert_eq!(fixture.handle.items().await.expect("items"), items_before);
    assert_eq!(auth_total(&fixture).await, Some(42));
    let points_after = load_points(&rewind_points_path(&fixture.handle.session_path()))
        .await
        .expect("points");
    assert_eq!(points_after.len(), points_before.len());
    assert!(points_after.iter().any(|point| {
        point
            .taints
            .iter()
            .any(|taint| matches!(taint, CheckpointTaint::Subagent { .. }))
    }));
    let child = lookup_by_path(&manager, &target).await;
    assert_eq!(child.status, AgentStatus::Running);
    assert!(child.resident);
    assert!(!fixture.observed.lock().expect("obs")[0].probe.exited());
    assert!(manager.has_open_agents());

    // Once the child is interrupted (all subagents exited), rewind across the checkpoint succeeds
    // while keeping existing subagent records and files intact.
    let outcome = manager
        .cancel_agent_turn(&fixture.handle.session_id(), &child.session_id, None)
        .await
        .expect("cancel_agent_turn");
    assert_eq!(outcome, tools::HostCancelOutcome::Confirmed);
    wait_status(&manager, &target, AgentStatus::Interrupted).await;
    assert!(!manager.has_open_agents());
    let rewound = rewind(&fixture.handle, target_idx).await;
    assert_eq!(rewound.message, "rewound", "{rewound:?}");
    assert!(
        rewound
            .taints
            .iter()
            .any(|taint| matches!(taint, CheckpointTaint::Subagent { .. })),
        "rewinding across subagent checkpoint should report advisory taint: {:?}",
        rewound.taints
    );
    assert_eq!(std::fs::read(&edited).expect("file"), b"new-bytes");
    let child_after = lookup_by_path(&manager, &target).await;
    assert_eq!(child_after.status, AgentStatus::Interrupted);
    assert!(child_after.resident);

    let _ = manager.shutdown_descendants().await;
    fixture.close().await;
}

async fn clean_rewind_keeps_files_usage_and_resumable_children() {
    let fixture = ParentFixture::boot_with_turns(3).await;
    let manager = fixture.manager();
    fixture.open_checkpoint().await;
    let target = spawn_ok(&manager, "unload_me").await;
    wait_status(&manager, &target, AgentStatus::Completed).await;
    let child_path = lookup_by_path(&manager, &target)
        .await
        .session_path
        .expect("path");
    manager.shutdown_descendants().await.expect("unload");
    let unloaded = lookup_by_path(&manager, &target).await;
    assert!(unloaded.resumable);
    assert!(!unloaded.resident);
    fixture.finish_turn().await;
    fixture.open_checkpoint().await;
    fixture.finish_turn().await;
    let points = load_points(&rewind_points_path(&fixture.handle.session_path()))
        .await
        .expect("points");
    let target_idx = points.last().expect("clean point").prompt_index;
    assert!(points.iter().any(|point| {
        point.prompt_index < target_idx
            && point
                .taints
                .iter()
                .any(|taint| matches!(taint, CheckpointTaint::Subagent { .. }))
    }));
    let edited = fixture.handle.cwd().join("kept.txt");
    std::fs::write(&edited, b"new-bytes").expect("edit");
    rewrite_point_before(
        &fixture.handle.session_path(),
        target_idx,
        &edited,
        "old-bytes",
    )
    .await;
    seed_usage(&fixture).await;
    let report = rewind(&fixture.handle, target_idx).await;
    assert_eq!(report.message, "rewound");
    assert!(report.restored.is_empty());
    assert_eq!(std::fs::read(&edited).expect("kept"), b"new-bytes");
    assert_eq!(auth_total(&fixture).await, None);
    let kept = lookup_by_path(&manager, &target).await;
    assert!(kept.resumable);
    assert!(!kept.resident);
    assert!(Path::new(&child_path).exists());
    fixture.open_checkpoint().await;
    spawn_ok(&manager, "admission_open").await;
    let _ = manager.shutdown_descendants().await;
    fixture.close().await;
}

async fn other_taints_still_rewind_conversation_and_usage() {
    let samples = [
        CheckpointTaint::IncompleteCheckpoint {
            reason: "partial".into(),
        },
        CheckpointTaint::UnsupportedFile {
            path: PathBuf::from("odd"),
            reason: "fifo".into(),
        },
        CheckpointTaint::SnapshotIo {
            path: PathBuf::from("odd"),
            message: "io".into(),
        },
        CheckpointTaint::BashExecuted,
    ];
    for taint in samples {
        let fixture = ParentFixture::boot().await;
        // The inbox slot holds a weak tree reference even for a childless turn.
        let _manager = fixture.manager();
        fixture.open_checkpoint().await;
        fixture.finish_turn().await;
        let points = load_points(&rewind_points_path(&fixture.handle.session_path()))
            .await
            .expect("points");
        let target = points[0].prompt_index;
        rewrite_taint(&fixture.handle.session_path(), target, taint).await;
        seed_usage(&fixture).await;
        let report = rewind(&fixture.handle, target).await;
        assert_eq!(report.message, "rewound", "other taint blocked rewind");
        assert_eq!(auth_total(&fixture).await, None);
        fixture.close().await;
    }
}

async fn recheck_mark_refuses_and_restores_admission() {
    let fixture = ParentFixture::boot_with_scripts(
        3,
        vec![
            vec![ScriptedResponse::HangUntilCancel],
            vec![completed("admission_restored")],
        ],
    )
    .await;
    let manager = fixture.manager();
    fixture.open_checkpoint().await;
    let id = spawn_ok(&manager, "before_clean").await;
    wait_status(&manager, &id, AgentStatus::Running).await;
    let child_path = lookup_by_path(&manager, &id).await.session_path.unwrap();
    fixture.finish_turn().await;
    fixture.open_checkpoint().await;
    fixture.finish_turn().await;
    strip_subagent_taints(&fixture.handle.session_path()).await;
    let points = load_points(&rewind_points_path(&fixture.handle.session_path()))
        .await
        .expect("points");
    let target = points.last().unwrap().prompt_index;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    fixture
        .handle
        .set_rewind_recheck_hold(Some(RewindRecheckHold {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        }));
    let handle = Arc::clone(&fixture.handle);
    let task = tokio::spawn(async move { rewind(&handle, target).await });
    timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("recheck hold");
    rewrite_taint(
        &fixture.handle.session_path(),
        target,
        CheckpointTaint::Subagent {
            reason: "late".into(),
        },
    )
    .await;
    release.notify_waiters();
    let report = timeout(Duration::from_secs(3), task)
        .await
        .expect("recheck")
        .expect("join");
    assert_eq!(report.message, REFUSAL);
    assert!(Path::new(&child_path).exists());
    assert_eq!(
        lookup_by_path(&manager, &id).await.status,
        AgentStatus::Running
    );
    fixture.handle.set_rewind_recheck_hold(None);
    fixture.open_checkpoint().await;
    spawn_ok(&manager, "admission_restored").await;
    let _ = manager.shutdown_descendants().await;
    fixture.close().await;
}

async fn uncommitted_reservation_without_mark_is_cancelled() {
    let fixture = ParentFixture::boot_with_turns(2).await;
    let manager = fixture.manager();
    fixture.open_checkpoint().await;
    let pause = gate(SpawnPause::BeforeFactoryReturn);
    fixture.factory.set_return_gate(Some(pause.clone()));
    let worker = manager.clone();
    let root_id = fixture.handle.session_id();
    let task = tokio::spawn(async move {
        worker
            .spawn_agent(
                &root_id,
                "uncommitted",
                "uncommitted".into(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                Some("t1"),
                "call-uncommit",
                &CancellationToken::new(),
            )
            .await
    });
    timeout(Duration::from_secs(3), pause.entered.notified())
        .await
        .expect("before factory return");
    fixture.finish_turn().await;
    let points = load_points(&rewind_points_path(&fixture.handle.session_path()))
        .await
        .expect("points");
    let target = points[0].prompt_index;
    strip_subagent_taints(&fixture.handle.session_path()).await;
    let report = rewind(&fixture.handle, target).await;
    assert_eq!(report.message, "rewound");
    fixture.factory.set_return_gate(None);
    pause.release.notify_waiters();
    let result = timeout(Duration::from_secs(3), task)
        .await
        .expect("spawn finished")
        .expect("join");
    assert!(
        matches!(
            result,
            Err(SubagentError::Cancelled | SubagentError::ShuttingDown)
        ),
        "{result:?}"
    );
    assert_eq!(manager.resident_subagent_count(), 0);
    fixture.open_checkpoint().await;
    spawn_ok(&manager, "slot_free").await;
    let _ = manager.shutdown_descendants().await;
    fixture.close().await;
}

async fn open_agents_taint_new_turns_until_unload() {
    let fixture =
        ParentFixture::boot_with_scripts(3, vec![vec![ScriptedResponse::HangUntilCancel]]).await;
    let manager = fixture.manager();
    fixture.open_checkpoint().await;
    let id = spawn_ok(&manager, "resident").await;
    wait_status(&manager, &id, AgentStatus::Running).await;
    fixture.finish_turn().await;
    fixture.open_checkpoint().await;
    let open = fixture.handle.open_checkpoint_taints().unwrap_or_default();
    assert!(
        open.iter()
            .any(|taint| matches!(taint, CheckpointTaint::Subagent { .. })),
        "open agent must taint the new turn: {open:?}"
    );
    fixture.finish_turn().await;
    let points_running = load_points(&rewind_points_path(&fixture.handle.session_path()))
        .await
        .expect("points");
    let tainted_index = points_running
        .iter()
        .find(|point| {
            point
                .taints
                .iter()
                .any(|taint| matches!(taint, CheckpointTaint::Subagent { .. }))
        })
        .expect("old mark")
        .prompt_index;
    let refused_while_running = rewind(&fixture.handle, tainted_index).await;
    assert_eq!(refused_while_running.message, REFUSAL);

    manager.shutdown_descendants().await.expect("unload");
    assert!(!manager.has_open_agents());
    fixture.open_checkpoint().await;
    let clean = fixture.handle.open_checkpoint_taints().unwrap_or_default();
    assert!(
        clean
            .iter()
            .all(|taint| !matches!(taint, CheckpointTaint::Subagent { .. })),
        "unloaded records must not taint a new turn: {clean:?}"
    );
    fixture.finish_turn().await;
    let points = load_points(&rewind_points_path(&fixture.handle.session_path()))
        .await
        .expect("points");
    let clean_index = points.last().unwrap().prompt_index;
    let rewound_clean = rewind(&fixture.handle, clean_index).await;
    assert_eq!(rewound_clean.message, "rewound");
    assert!(
        rewound_clean
            .taints
            .iter()
            .all(|taint| !matches!(taint, CheckpointTaint::Subagent { .. })),
        "clean rewind must not carry subagent advisory taint: {:?}",
        rewound_clean.taints
    );

    let rewound_tainted = rewind(&fixture.handle, tainted_index).await;
    assert_eq!(rewound_tainted.message, "rewound");
    assert!(
        rewound_tainted
            .taints
            .iter()
            .any(|taint| matches!(taint, CheckpointTaint::Subagent { .. })),
        "rewinding across unloaded subagent checkpoint should carry advisory taint: {:?}",
        rewound_tainted.taints
    );
    fixture.close().await;
}

async fn failed_close_barrier_survives_rewind() {
    let fixture = ParentFixture::boot_with_turns(2).await;
    let manager = fixture.manager();
    fixture.open_checkpoint().await;
    fixture.finish_turn().await;
    let points = load_points(&rewind_points_path(&fixture.handle.session_path()))
        .await
        .expect("points");
    let target = points[0].prompt_index;
    fixture.open_checkpoint().await;
    arm_failed_shutdown(&fixture);
    let id = spawn_ok(&manager, "fails_stop").await;
    wait_status(&manager, &id, AgentStatus::Completed).await;
    // Permanent shutdown closes turn admission, including the final inbox check.
    fixture.finish_turn().await;
    let report = manager.on_host_shutdown_flush().await.expect("report");
    assert!(report.unconfirmed_agent_paths.contains(&id), "{report:?}");
    assert!(lookup_by_path(&manager, &id).await.resident);
    strip_subagent_taints(&fixture.handle.session_path()).await;
    let rw = rewind(&fixture.handle, target).await;
    assert_eq!(rw.message, "rewound", "rewind must finish");
    assert!(lookup_by_path(&manager, &id).await.resident);
    fixture.open_idle_checkpoint();
    let denied = spawn_raw(&manager, "after_rewind", &CancellationToken::new())
        .await
        .expect_err("permanent flush barrier stays");
    assert_eq!(denied, SubagentError::ShuttingDown);
    close_with_failed_child(&fixture, &id).await;
}

async fn subagent_store_recovery_and_reload() {
    let fixture = ParentFixture::boot_with_turns(2).await;
    fixture.open_checkpoint().await;
    let spec = fixture
        .handle
        .snapshot_for_subagent()
        .await
        .expect("snapshot")
        .reload_spec;
    let parent_id = fixture.handle.session_id();
    let source = fixture.handle.cwd().join("provider.toml");
    std::fs::write(&source, b"provider").unwrap();
    let missing = fixture.handle.cwd().join("missing.toml");
    let resolver = Arc::new(FlipResolver {
        template: fixture
            .handle
            .snapshot_for_subagent()
            .await
            .expect("template"),
        calls: Arc::new(AtomicUsize::new(0)),
        fail: Arc::new(AtomicBool::new(false)),
        revision: "rev-saved".into(),
        allow_env: Arc::new(AtomicBool::new(true)),
    });
    let (_child_id, child_path) = chat::create_session_file(&fixture.store_dir).expect("jsonl");
    let child_path_text = child_path.to_string_lossy().into_owned();
    let store = SubagentStore::open(fixture.handle.session_path()).unwrap();

    let sid_good = test_uuid(0x101);
    let sid_good_again = test_uuid(0x102);
    let sid_ephemeral = test_uuid(0x103);
    let sid_changed = test_uuid(0x104);
    let sid_source_missing = test_uuid(0x105);
    let sid_credential = test_uuid(0x106);
    let sid_pending = test_uuid(0x107);
    let sid_missing_tx = test_uuid(0x108);
    let sid_shutdown = test_uuid(0x109);
    let sid_interrupted = test_uuid(0x10a);
    let sid_env_rotated = test_uuid(0x10b);

    let mut good = sample_record(
        &parent_id,
        &sid_good,
        "good",
        spec_with(&spec, &source, "rev-saved", "saved-model", vec![]),
        AgentStatus::Completed,
        true,
        Some(child_path_text.clone()),
        "2026-03-01T00:00:10.000Z",
    );
    good.creation_config.definition.permission_mode = "bypass_permissions".into();
    let good_again = sample_record(
        &parent_id,
        &sid_good_again,
        "good_again",
        spec_with(&spec, &source, "rev-saved", "saved-model", vec![]),
        AgentStatus::Errored,
        true,
        Some(child_path_text.clone()),
        "2026-03-01T00:00:11.000Z",
    );
    let ephemeral = sample_record(
        &parent_id,
        &sid_ephemeral,
        "ephemeral",
        spec.clone(),
        AgentStatus::Completed,
        true,
        Some(child_path_text.clone()),
        "2026-03-01T00:00:12.000Z",
    );
    let changed = sample_record(
        &parent_id,
        &sid_changed,
        "changed",
        spec_with(&spec, &source, "rev-other", "saved-model", vec![]),
        AgentStatus::Completed,
        true,
        Some(child_path_text.clone()),
        "2026-03-01T00:00:13.000Z",
    );
    let source_missing = sample_record(
        &parent_id,
        &sid_source_missing,
        "source_missing",
        spec_with(&spec, &missing, "rev-saved", "saved-model", vec![]),
        AgentStatus::Errored,
        true,
        Some(child_path_text.clone()),
        "2026-03-01T00:00:14.000Z",
    );
    let credential = sample_record(
        &parent_id,
        &sid_credential,
        "credential",
        spec_with(
            &spec,
            &source,
            "rev-saved",
            "saved-model",
            vec![CredentialRef::Unavailable],
        ),
        AgentStatus::Completed,
        true,
        Some(child_path_text.clone()),
        "2026-03-01T00:00:15.000Z",
    );
    let (_env_child_id, env_child_path) =
        chat::create_session_file(&fixture.store_dir).expect("env credential jsonl");
    let mut env_rotated = sample_record(
        &parent_id,
        &sid_env_rotated,
        "env_rotated",
        spec_with(
            &spec,
            &source,
            "rev-saved",
            "saved-model",
            vec![CredentialRef::Env {
                name: "API_TOKEN".into(),
            }],
        ),
        AgentStatus::Completed,
        true,
        Some(child_path_display(&env_child_path)),
        "2026-03-01T00:00:19.000Z",
    );
    env_rotated.creation_config.definition.permission_mode = "auto".into();
    let pending = sample_record(
        &parent_id,
        &sid_pending,
        "pending",
        spec.clone(),
        AgentStatus::PendingInit,
        false,
        None,
        "2026-03-01T00:00:16.000Z",
    );
    let mut missing_tx = sample_record(
        &parent_id,
        &sid_missing_tx,
        "missing_tx",
        spec.clone(),
        AgentStatus::Running,
        true,
        Some(
            fixture
                .store_dir
                .join("missing-child.jsonl")
                .to_string_lossy()
                .into_owned(),
        ),
        "2026-03-01T00:00:17.000Z",
    );
    let shutdown_rec = sample_record(
        &parent_id,
        &sid_shutdown,
        "shutdown_node",
        spec.clone(),
        AgentStatus::Shutdown,
        false,
        Some(child_path_display(&child_path)),
        "2026-03-01T00:00:18.000Z",
    );
    let interrupted_rec = sample_record(
        &parent_id,
        &sid_interrupted,
        "interrupted_node",
        spec.clone(),
        AgentStatus::Interrupted,
        false,
        Some(child_path_display(&child_path)),
        "2026-03-01T00:00:18.000Z",
    );
    for record in [
        &good,
        &good_again,
        &ephemeral,
        &changed,
        &source_missing,
        &credential,
        &env_rotated,
        &pending,
        &shutdown_rec,
        &interrupted_rec,
    ] {
        store.write_record(record).unwrap();
    }
    for index in 1..=65u128 {
        let mut filler = good.clone();
        let f_sid = test_uuid(0x5000 + index);
        filler.session_id = f_sid.clone();
        filler.snapshot.session_id = f_sid;
        filler.task_name = format!("filler_{index}");
        filler.canonical_path = format!("/root/filler_{index}");
        filler.snapshot.task_name = filler.task_name.clone();
        filler.snapshot.canonical_path = filler.canonical_path.clone();
        filler.resumable = false;
        filler.snapshot.resumable = false;
        filler.updated_at = format!("2026-01-01T00:00:{:02}.000Z", index % 60);
        filler.created_at = filler.updated_at.clone();
        store.write_record(&filler).unwrap();
    }

    // Check corrupt / bad files abort SubagentBoot::load cleanly.
    let bad_sid = test_uuid(0xb001);
    missing_tx.session_id = bad_sid.clone();
    missing_tx.snapshot.session_id = bad_sid.clone();
    store.write_record(&missing_tx).unwrap();
    let missing_file_err =
        SubagentBoot::load(fixture.handle.session_path(), resolver.as_ref()).await;
    assert!(missing_file_err.is_err(), "missing transcript must abort");
    store.remove_record(&bad_sid).unwrap();

    let mut other_parent = good.clone();
    other_parent.session_id = bad_sid.clone();
    other_parent.snapshot.session_id = bad_sid.clone();
    other_parent.task_name = "other_parent".into();
    other_parent.canonical_path = "/root/other_parent".into();
    other_parent.snapshot.task_name = "other_parent".into();
    other_parent.snapshot.canonical_path = "/root/other_parent".into();
    other_parent.parent_session_id = "other-parent".into();
    other_parent.snapshot.parent_session_id = "other-parent".into();
    store.write_record(&other_parent).unwrap();
    let wrong_parent = SubagentBoot::load(fixture.handle.session_path(), resolver.as_ref()).await;
    assert!(wrong_parent.is_err(), "unreachable parent must abort");
    store.remove_record(&bad_sid).unwrap();

    std::fs::write(fixture.store_dir.join(format!("{bad_sid}.meta.json")), b"{").unwrap();
    let corrupt = SubagentBoot::load(fixture.handle.session_path(), resolver.as_ref()).await;
    assert!(corrupt.is_err(), "corrupt metadata must abort");
    std::fs::remove_file(fixture.store_dir.join(format!("{bad_sid}.meta.json"))).unwrap();

    std::fs::write(
        fixture.store_dir.join(format!("{bad_sid}.meta.json")),
        br#"{"version":99}"#,
    )
    .unwrap();
    let unsupported = SubagentBoot::load(fixture.handle.session_path(), resolver.as_ref()).await;
    assert!(unsupported.is_err(), "unsupported metadata must abort");
    std::fs::remove_file(fixture.store_dir.join(format!("{bad_sid}.meta.json"))).unwrap();

    let creates = fixture.factory.create_count();
    let seen_before = fixture.seen_models.lock().expect("models").len();
    let bypass_before = fixture.counting.bypass_sets();
    let accept_before = fixture.counting.accept_sets();
    let auto_before = fixture.counting.auto_sets();

    let good_disk =
        std::fs::read_to_string(fixture.store_dir.join(format!("{sid_good}.meta.json"))).unwrap();
    assert!(
        good_disk.contains("\"permission_mode\":\"bypass_permissions\""),
        "disk fixture must retain historical bypass_permissions: {good_disk}"
    );
    let env_disk = std::fs::read_to_string(
        fixture
            .store_dir
            .join(format!("{sid_env_rotated}.meta.json")),
    )
    .unwrap();
    assert!(
        env_disk.contains("\"permission_mode\":\"auto\""),
        "disk fixture must retain historical auto mode: {env_disk}"
    );

    let boot = SubagentBoot::load(fixture.handle.session_path(), resolver.as_ref())
        .await
        .expect("boot");
    assert_eq!(fixture.factory.create_count(), creates);
    assert_eq!(
        fixture.seen_models.lock().expect("models").len(),
        seen_before
    );
    assert_eq!(fixture.counting.bypass_sets(), bypass_before);
    assert_eq!(fixture.counting.accept_sets(), accept_before);
    assert_eq!(fixture.counting.auto_sets(), auto_before);
    let manager =
        fixture.manager_with_boot(boot, Arc::clone(&resolver) as Arc<dyn ChildConfigResolver>);
    assert!(!manager.has_open_agents());
    let snaps = manager.snapshots().await.expect("snapshots");
    assert_eq!(snaps.len(), 76); // /root + 10 records + 65 fillers
    assert!(snaps
        .iter()
        .filter(|r| r.canonical_path != "/root")
        .all(|r| !r.resident));

    assert_eq!(
        manager.snapshot(&sid_pending).expect("pending").status,
        AgentStatus::Interrupted
    );
    assert!(!manager.snapshot(&sid_pending).unwrap().resumable);
    let good_snap = manager.snapshot(&sid_good).unwrap();
    assert!(good_snap.resumable);
    assert!(!good_snap.resident);
    assert_eq!(
        good_snap.session_path.as_deref(),
        Some(child_path_display(&child_path).as_str())
    );
    assert_failure(
        &manager,
        &fixture.handle.session_id(),
        "/root/ephemeral",
        &sid_ephemeral,
        "ephemeral_config",
    )
    .await;
    assert_failure(
        &manager,
        &fixture.handle.session_id(),
        "/root/changed",
        &sid_changed,
        "config_changed",
    )
    .await;
    assert_failure(
        &manager,
        &fixture.handle.session_id(),
        "/root/source_missing",
        &sid_source_missing,
        "source_missing",
    )
    .await;
    assert_failure(
        &manager,
        &fixture.handle.session_id(),
        "/root/credential",
        &sid_credential,
        "credential_missing",
    )
    .await;

    let shutdown_send = manager
        .send_agent_message(
            &fixture.handle.session_id(),
            "/root/shutdown_node",
            AgentMessageMode::Steer,
            "no".into(),
            Some("t1"),
            "call-sd-send",
            &CancellationToken::new(),
        )
        .await
        .expect_err("shutdown");
    assert!(
        matches!(shutdown_send, SubagentError::NotResumable(_)),
        "{shutdown_send:?}"
    );
    let wait = manager
        .wait_agent(
            &fixture.handle.session_id(),
            Some(1),
            &CancellationToken::new(),
        )
        .await
        .expect("wait");
    assert!(wait.timed_out);
    for meta in std::fs::read_dir(&fixture.store_dir).unwrap() {
        let path = meta.unwrap().path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains("sk-test-secret"), "{path:?}");
        assert!(!text.contains("rotated-secret-value"), "{path:?}");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{path:?}");
    }
    assert!(resolver.calls.load(Ordering::SeqCst) >= 2);
    fixture.counting.set_accept_edits(true);
    let jsonl_before = jsonl_count(&fixture.store_dir);
    let sent = manager
        .send_agent_message(
            &fixture.handle.session_id(),
            "/root/good",
            AgentMessageMode::Steer,
            "use saved config".into(),
            Some("t1"),
            "call-reload-good",
            &CancellationToken::new(),
        )
        .await
        .expect("reload saved config");
    assert!(sent.accepted && !sent.message_id.is_empty());
    assert_eq!(fixture.factory.create_count(), creates);
    assert_eq!(jsonl_count(&fixture.store_dir), jsonl_before);
    let boots = fixture.seen_models.lock().expect("models").clone();
    assert!(
        boots.iter().any(|line| line.contains("saved-model")),
        "{boots:?}"
    );
    assert_eq!(fixture.counting.bypass_sets(), bypass_before);
    assert_eq!(fixture.counting.accept_sets(), accept_before + 1);
    assert_eq!(fixture.counting.auto_sets(), auto_before);
    assert!(fixture.counting.accept_edits());
    assert!(!fixture.counting.bypass());
    assert!(!fixture.counting.auto_approve());
    let child_good_perm = fixture
        .observed
        .lock()
        .expect("obs")
        .iter()
        .find(|obs| obs.session_path == child_path)
        .expect("observed good child")
        .permission
        .clone();
    assert!(child_good_perm.accept_edits());
    assert!(!child_good_perm.bypass());
    assert!(!child_good_perm.auto_approve());
    child_good_perm.set_bypass(true);
    child_good_perm.set_accept_edits(false);
    child_good_perm.set_auto_approve(true);
    assert_eq!(fixture.counting.bypass_sets(), bypass_before);
    assert_eq!(fixture.counting.accept_sets(), accept_before + 1);
    assert_eq!(fixture.counting.auto_sets(), auto_before);
    assert!(fixture.counting.accept_edits());
    assert!(!fixture.counting.bypass());
    assert!(!fixture.counting.auto_approve());
    manager
        .send_agent_message(
            &fixture.handle.session_id(),
            "/root/env_rotated",
            AgentMessageMode::Steer,
            "rotated env credential".into(),
            Some("t1"),
            "call-reload-env",
            &CancellationToken::new(),
        )
        .await
        .expect("env name matches after value rotation");
    assert_eq!(fixture.counting.bypass_sets(), bypass_before);
    assert_eq!(fixture.counting.accept_sets(), accept_before + 1);
    assert_eq!(fixture.counting.auto_sets(), auto_before);
    let child_env_perm = fixture
        .observed
        .lock()
        .expect("obs")
        .iter()
        .find(|obs| obs.session_path == env_child_path)
        .expect("observed env_rotated child")
        .permission
        .clone();
    assert!(child_env_perm.accept_edits());
    assert!(!child_env_perm.bypass());
    assert!(!child_env_perm.auto_approve());

    // Parent live mode update propagates to all cold-recovered children, and creation
    // does not mutate parent setter counts while keeping session grants isolated.
    fixture.counting.set_auto_approve(true);
    assert_eq!(fixture.counting.auto_sets(), auto_before + 1);
    assert!(child_good_perm.auto_approve());
    assert!(child_env_perm.auto_approve());

    let fresh_path = spawn_ok(&manager, "fresh_perm_check").await;
    wait_status(&manager, &fresh_path, AgentStatus::Completed).await;
    assert_eq!(fixture.counting.bypass_sets(), bypass_before);
    assert_eq!(fixture.counting.accept_sets(), accept_before + 1);
    assert_eq!(fixture.counting.auto_sets(), auto_before + 1);
    let fresh_snap = lookup_by_path(&manager, &fresh_path).await;
    let fresh_path_on_disk = PathBuf::from(fresh_snap.session_path.expect("fresh session_path"));
    let child_fresh_perm = fixture
        .observed
        .lock()
        .expect("obs")
        .iter()
        .find(|obs| obs.session_path == fresh_path_on_disk)
        .expect("observed fresh child")
        .permission
        .clone();
    assert!(!child_fresh_perm.accept_edits());
    assert!(child_fresh_perm.auto_approve());
    assert!(!child_fresh_perm.bypass());

    let good_grant = tools::PermissionGrant::Command {
        command: "good-only-cmd".into(),
    };
    child_good_perm.grant(good_grant.clone());
    assert!(child_good_perm.is_granted(&good_grant));
    assert!(!fixture.counting.is_granted(&good_grant));
    assert!(!child_env_perm.is_granted(&good_grant));
    assert!(!child_fresh_perm.is_granted(&good_grant));

    let fresh_grant = tools::PermissionGrant::Command {
        command: "fresh-only-cmd".into(),
    };
    child_fresh_perm.grant(fresh_grant.clone());
    assert!(child_fresh_perm.is_granted(&fresh_grant));
    assert!(!fixture.counting.is_granted(&fresh_grant));
    assert!(!child_good_perm.is_granted(&fresh_grant));
    assert!(!child_env_perm.is_granted(&fresh_grant));
    let calls_before_flip = resolver.calls.load(Ordering::SeqCst);
    resolver.fail.store(true, Ordering::SeqCst);
    let open_taints = fixture
        .handle
        .open_checkpoint_taints()
        .unwrap_or_default()
        .len();
    let flipped = manager
        .send_agent_message(
            &fixture.handle.session_id(),
            "/root/good_again",
            AgentMessageMode::Steer,
            "resolve again".into(),
            Some("t1"),
            "call-reload-flip",
            &CancellationToken::new(),
        )
        .await
        .expect_err("second resolve");
    assert!(
        matches!(flipped, SubagentError::NotResumable(_)),
        "{flipped:?}"
    );
    assert!(resolver.calls.load(Ordering::SeqCst) > calls_before_flip);
    assert_eq!(
        fixture
            .handle
            .open_checkpoint_taints()
            .unwrap_or_default()
            .len(),
        open_taints
    );
    assert!(manager.snapshot(&sid_good).unwrap().resident);
    assert_eq!(
        manager
            .snapshot(&sid_good_again)
            .unwrap()
            .reload_failure
            .as_deref(),
        Some("config_changed")
    );
    let _ = manager.shutdown_descendants().await;
    fixture.close().await;
}

fn child_path_display(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

async fn assert_failure(
    manager: &AgentTreeManager,
    root_id: &str,
    canonical_path: &str,
    sid: &str,
    reason: &str,
) {
    let snap = manager.snapshot(sid).expect("sid");
    assert!(!snap.resumable, "{canonical_path}");
    assert_eq!(
        snap.reload_failure.as_deref(),
        Some(reason),
        "{canonical_path}"
    );
    let error = manager
        .send_agent_message(
            root_id,
            canonical_path,
            AgentMessageMode::Steer,
            "no".into(),
            None,
            &format!("call-fail-{sid}"),
            &CancellationToken::new(),
        )
        .await
        .expect_err("not resumable");
    assert!(matches!(error, SubagentError::NotResumable(_)), "{error:?}");
}

fn spec_with(
    base: &PersistedChildConfig,
    source: &Path,
    revision: &str,
    model: &str,
    credential_refs: Vec<CredentialRef>,
) -> PersistedChildConfig {
    let mut spec = base.clone();
    spec.provider = ConfigRef {
        source: ConfigSourceRef::File {
            path: source.to_path_buf(),
        },
        selector: "saved".into(),
        revision: revision.into(),
    };
    spec.route.model_id = model.into();
    spec.credential_refs = credential_refs;
    spec.skills.paths = vec!["saved-skill".into()];
    spec
}

#[allow(clippy::too_many_arguments)]
fn sample_record(
    root_id: &str,
    sid: &str,
    task_name: &str,
    spec: PersistedChildConfig,
    status: AgentStatus,
    resumable: bool,
    session_path: Option<String>,
    stamp: &str,
) -> AgentRecord {
    let canonical_path = format!("/root/{task_name}");
    AgentRecord {
        history_only: false,
        version: AGENT_RECORD_VERSION,
        root_session_id: root_id.into(),
        session_id: sid.into(),
        parent_session_id: root_id.into(),
        canonical_path: canonical_path.clone(),
        task_name: task_name.into(),
        role_name: spec.role_name.clone(),
        fork_turns: ForkTurns::None,
        last_turn_id: None,
        turn_effects: Vec::new(),
        status,
        resumable,
        reload_failure: None,
        creation_config: spec.clone(),
        snapshot: AgentSnapshot {
            root_session_id: root_id.into(),
            session_id: sid.into(),
            parent_session_id: root_id.into(),
            canonical_path,
            task_name: task_name.into(),
            role_name: spec.role_name,
            status,
            resident: false,
            resumable,
            last_turn_id: None,
            active_turn_id: None,
            message: None,
            result_truncated: false,
            session_path,
            reload_failure: None,
            task_line: None,
            activity_name: None,
            activity_summary: None,
            segment_started_at: None,
            segment_elapsed_ms: None,
            waiting_for_approval: false,
        },
        created_at: stamp.into(),
        updated_at: stamp.into(),
        last_used_seq: 0,
        persist_seq: 0,
        uninitialized_tombstone: false,
        undelivered_result_reason: None,
        last_turn_full_message: None,
        last_turn_background_report: None,
        last_turn_full_truncated: false,
    }
}

struct FlipResolver {
    template: ChildSessionConfig,
    calls: Arc<AtomicUsize>,
    fail: Arc<AtomicBool>,
    revision: String,
    allow_env: Arc<AtomicBool>,
}

#[async_trait]
impl ChildConfigResolver for FlipResolver {
    async fn resolve(
        &self,
        saved: &PersistedChildConfig,
    ) -> Result<ChildSessionConfig, ReloadConfigError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            return Err(ReloadConfigError::ConfigChanged);
        }
        match &saved.provider.source {
            ConfigSourceRef::Ephemeral => return Err(ReloadConfigError::EphemeralConfig),
            ConfigSourceRef::File { path } => {
                if !path.exists() {
                    return Err(ReloadConfigError::SourceMissing);
                }
            }
            ConfigSourceRef::Builtin { .. } => {}
        }
        if saved.provider.revision != self.revision {
            return Err(ReloadConfigError::ConfigChanged);
        }
        for credential in &saved.credential_refs {
            match credential {
                CredentialRef::Unavailable => return Err(ReloadConfigError::CredentialMissing),
                CredentialRef::Env { name } => {
                    if name != "API_TOKEN" || !self.allow_env.load(Ordering::SeqCst) {
                        return Err(ReloadConfigError::CredentialMissing);
                    }
                }
                CredentialRef::ConfigEntry {
                    source, revision, ..
                } => {
                    if matches!(source, ConfigSourceRef::Ephemeral) {
                        return Err(ReloadConfigError::EphemeralConfig);
                    }
                    if revision != &self.revision {
                        return Err(ReloadConfigError::ConfigChanged);
                    }
                }
            }
        }
        let mut rebuilt = self.template.clone();
        rebuilt.route.model_id = saved.route.model_id.clone();
        rebuilt.route.endpoint.model = saved.route.model_id.clone();
        rebuilt.skills = saved.skills.clone();
        rebuilt.reload_spec = saved.clone();
        Ok(rebuilt)
    }
}

fn arm_failed_shutdown(fixture: &ParentFixture) {
    let release = Arc::new(Notify::new());
    release.notify_one();
    *fixture.next_shutdown_hold.lock().expect("hold") = Some(ShutdownTestHold {
        started: Arc::new(Notify::new()),
        release,
        fail_with: Some("cleanup failed".into()),
    });
}

// These cases deliberately keep a failed resident. Confirm the exact failure
// once and close the test writer without starting an endless retirement retry.
async fn close_with_failed_child(fixture: &ParentFixture, path: &str) {
    fixture.release_turn.notify_waiters();
    let report = fixture.handle.shutdown_tree_with_report().await.unwrap();
    assert_eq!(report.unconfirmed_agent_paths, [path], "{report:?}");
    fixture.handle.shutdown_history().await.unwrap();
}

fn many_completed(count: usize) -> Vec<Vec<ScriptedResponse>> {
    (0..count).map(|_| vec![completed("idle")]).collect()
}

fn many_hang(count: usize) -> Vec<Vec<ScriptedResponse>> {
    (0..count)
        .map(|_| vec![ScriptedResponse::HangUntilCancel])
        .collect()
}

fn failed_script() -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Error {
        request_id: String::new(),
        error: SamplingError::Config {
            message: "boom".into(),
        },
    }])
}

async fn spawn_raw(
    manager: &AgentTreeManager,
    task_name: &str,
    cancel: &CancellationToken,
) -> Result<String, SubagentError> {
    let root_id = manager.root_session_id().to_string();
    let call_id = format!("call-{}-{}", task_name, uuid::Uuid::now_v7());
    manager
        .spawn_agent(
            &root_id,
            task_name,
            format!("task {task_name}"),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t-open"),
            &call_id,
            cancel,
        )
        .await
        .map(|res| res.task_name)
}

async fn spawn_ok(manager: &AgentTreeManager, task_name: &str) -> String {
    spawn_raw(manager, task_name, &CancellationToken::new())
        .await
        .unwrap_or_else(|err| panic!("spawn {task_name}: {err:?}"))
}

async fn lookup_by_path(manager: &AgentTreeManager, path: &str) -> AgentSnapshot {
    manager
        .snapshots()
        .await
        .expect("snapshots")
        .into_iter()
        .find(|s| s.canonical_path == path)
        .unwrap_or_else(|| panic!("missing snapshot for {path}"))
}

async fn wait_status(manager: &AgentTreeManager, path: &str, want: AgentStatus) {
    let manager = manager.clone();
    let watched = path.to_string();
    timeout(Duration::from_secs(5), async move {
        loop {
            if let Ok(snaps) = manager.snapshots().await {
                if snaps
                    .into_iter()
                    .find(|s| s.canonical_path == watched)
                    .is_some_and(|s| s.status == want)
                {
                    return;
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("status {want:?} for {path}"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_busy_accept_is_not_evicted() {
    let scripts = vec![
        vec![completed("oldest"), completed("follow-up")],
        vec![completed("b")],
        vec![completed("c")],
        vec![completed("d")],
        vec![completed("fifth")],
    ];
    let fixture = ParentFixture::boot_with_scripts(1, scripts).await;
    fixture.open_checkpoint().await;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    *fixture.next_shutdown_hold.lock().expect("hold") = Some(ShutdownTestHold {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
        fail_with: None,
    });
    let manager = fixture.manager();
    let oldest = spawn_ok(&manager, "oldest").await;
    wait_status(&manager, &oldest, AgentStatus::Completed).await;
    *fixture.next_shutdown_hold.lock().expect("hold") = None;
    let _peer_started = Arc::new(Notify::new());
    let _peer_release = Arc::new(Notify::new());
    let mut peers = Vec::new();
    for index in 0..3 {
        let path = spawn_ok(&manager, &format!("peer_{index}")).await;
        wait_status(&manager, &path, AgentStatus::Completed).await;
        peers.push(path);
    }
    let gate = gate(SpawnPause::BeforeAcceptObserve);
    manager.set_test_gate(Some(gate.clone()));
    let send_manager = manager.clone();
    let send_path = oldest.clone();
    let root_id = fixture.handle.session_id();
    let send_task = tokio::spawn(async move {
        send_manager
            .send_agent_message(
                &root_id,
                &send_path,
                AgentMessageMode::Queue,
                "keep-this".into(),
                Some("t1"),
                "call-keep-this",
                &CancellationToken::new(),
            )
            .await
    });
    timeout(Duration::from_secs(3), gate.entered.notified())
        .await
        .expect("accept observe held");
    let spawn_manager = manager.clone();
    let fifth =
        tokio::spawn(
            async move { spawn_raw(&spawn_manager, "fifth", &CancellationToken::new()).await },
        );
    let mut shutdown_started = std::pin::pin!(started.notified());
    tokio::select! {
        _ = &mut shutdown_started => panic!("busy agent was shut down while its accept was in flight"),
        _ = tokio::time::sleep(Duration::from_millis(400)) => {}
    }
    gate.release.notify_waiters();
    manager.set_test_gate(None);
    let sent = timeout(Duration::from_secs(3), send_task)
        .await
        .expect("send join")
        .expect("task")
        .expect("accepted");
    assert!(sent.accepted && !sent.message_id.is_empty());
    let created = timeout(Duration::from_secs(3), fifth)
        .await
        .expect("fifth")
        .expect("join")
        .expect("evicted an idle sibling");
    assert_ne!(created, oldest);
    let oldest_snap = lookup_by_path(&manager, &oldest).await;
    assert!(oldest_snap.resident);
    let mut non_resident_peers = 0;
    for p in &peers {
        if !lookup_by_path(&manager, p).await.resident {
            non_resident_peers += 1;
        }
    }
    assert_eq!(non_resident_peers, 1);
    let path = oldest_snap.session_path.expect("path");
    wait_until(|| {
        std::fs::read_to_string(&path)
            .unwrap_or_default()
            .contains("keep-this")
    })
    .await;
    assert!(!fixture.observed.lock().expect("obs")[0].probe.exited());
    release.notify_one();
    let _ = manager.shutdown_descendants().await;
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_cancelled_unload_returns_without_waiting() {
    let fixture = ParentFixture::boot_with_scripts(1, many_completed(5)).await;
    fixture.open_checkpoint().await;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    *fixture.next_shutdown_hold.lock().expect("hold") = Some(ShutdownTestHold {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
        fail_with: None,
    });
    let manager = fixture.manager();
    let oldest = spawn_ok(&manager, "oldest").await;
    wait_status(&manager, &oldest, AgentStatus::Completed).await;
    *fixture.next_shutdown_hold.lock().expect("hold") = None;
    for index in 0..3 {
        let p = spawn_ok(&manager, &format!("peer_{index}")).await;
        wait_status(&manager, &p, AgentStatus::Completed).await;
    }
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let worker = manager.clone();
    let task = tokio::spawn(async move { spawn_raw(&worker, "fifth", &task_cancel).await });
    timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("unload shutdown started");
    let began = Instant::now();
    cancel.cancel();
    let error = timeout(Duration::from_secs(2), task)
        .await
        .expect("caller returned before the hung shutdown")
        .expect("join");
    assert!(
        began.elapsed() < Duration::from_secs(2),
        "caller waited for the hung unload"
    );
    assert_eq!(error, Err(SubagentError::Cancelled));
    assert!(lookup_by_path(&manager, &oldest).await.resident);
    release.notify_waiters();
    wait_until(|| fixture.observed.lock().expect("obs")[0].probe.exited()).await;
    let _ = manager.shutdown_descendants().await;
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_disk_only_resumable_record_accepts_send() {
    let fixture = ParentFixture::boot_with(1, vec![completed("from-disk")]).await;
    fixture.open_checkpoint().await;
    let spec = fixture
        .handle
        .snapshot_for_subagent()
        .await
        .expect("snapshot")
        .reload_spec;
    let parent_id = fixture.handle.session_id();
    let source = fixture.handle.cwd().join("provider.toml");
    std::fs::write(&source, b"provider").unwrap();
    let resolver = Arc::new(FlipResolver {
        template: fixture
            .handle
            .snapshot_for_subagent()
            .await
            .expect("template"),
        calls: Arc::new(AtomicUsize::new(0)),
        fail: Arc::new(AtomicBool::new(false)),
        revision: "rev-saved".into(),
        allow_env: Arc::new(AtomicBool::new(true)),
    });
    let (_child_id, child_path) = chat::create_session_file(&fixture.store_dir).expect("jsonl");
    let target_sid = test_uuid(0x2001);
    let target = sample_record(
        &parent_id,
        &target_sid,
        "disk_target",
        spec_with(&spec, &source, "rev-saved", "saved-model", vec![]),
        AgentStatus::Completed,
        true,
        Some(child_path.to_string_lossy().into_owned()),
        "2020-01-01T00:00:00.000Z",
    );
    let store = SubagentStore::open(fixture.handle.session_path()).unwrap();
    store.write_record(&target).unwrap();
    for index in 1..=64u128 {
        let mut filler = target.clone();
        let fid = test_uuid(0x2100 + index);
        filler.session_id = fid.clone();
        filler.snapshot.session_id = fid;
        filler.task_name = format!("filler_{index}");
        filler.canonical_path = format!("/root/filler_{index}");
        filler.snapshot.task_name = filler.task_name.clone();
        filler.snapshot.canonical_path = filler.canonical_path.clone();
        filler.resumable = false;
        filler.snapshot.resumable = false;
        filler.updated_at = format!("2024-06-01T00:00:{:02}.000Z", index % 60);
        filler.created_at = filler.updated_at.clone();
        store.write_record(&filler).unwrap();
    }
    let boot = SubagentBoot::load(fixture.handle.session_path(), resolver.as_ref())
        .await
        .expect("boot");
    let manager = fixture.manager_with_boot(boot, resolver.clone() as Arc<dyn ChildConfigResolver>);
    let disk = manager.snapshot(&target_sid).expect("disk record");
    assert!(!disk.resident);
    assert!(disk.resumable);
    let sent = manager
        .send_agent_message(
            &fixture.handle.session_id(),
            "/root/disk_target",
            AgentMessageMode::Steer,
            "from disk".into(),
            Some("t1"),
            "call-disk-reload",
            &CancellationToken::new(),
        )
        .await
        .expect("reload from disk");
    assert!(sent.accepted && !sent.message_id.is_empty());
    let loaded = manager.snapshot(&target_sid).expect("resident");
    assert!(loaded.resident);
    let listed = manager
        .list_agents(&fixture.handle.session_id(), None)
        .await
        .expect("resident listed");
    assert!(listed
        .agents
        .iter()
        .any(|row| row.agent_name == "/root/disk_target"));
    let _ = manager.shutdown_descendants().await;
    fixture.close().await;
}

fn jsonl_count(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .filter(|entry| {
            entry.as_ref().ok().is_some_and(|entry| {
                entry.path().extension().and_then(|ext| ext.to_str()) == Some("jsonl")
            })
        })
        .count()
}

async fn rewind(handle: &shell::SessionHandle, target: u64) -> RewindReport {
    let (tx, rx) = tokio::sync::oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target: Some(target),
        respond_to: tx,
    });
    timeout(Duration::from_secs(5), rx)
        .await
        .expect("rewind")
        .expect("rewind reply")
}

async fn seed_usage(fixture: &ParentFixture) {
    fixture
        .chat
        .record_usage(Some(TokenUsage {
            total_tokens: Some(42),
            completeness: UsageCompleteness::Complete,
            ..Default::default()
        }))
        .await
        .unwrap();
}

async fn auth_total(fixture: &ParentFixture) -> Option<u64> {
    fixture
        .chat
        .usage_snapshot()
        .await
        .unwrap()
        .authoritative_total
}

async fn rewrite_point_before(session: &Path, target: u64, file: &Path, old: &str) {
    let mut points = load_points(&rewind_points_path(session)).await.unwrap();
    let point = points
        .iter_mut()
        .find(|point| point.prompt_index == target)
        .unwrap();
    point.before.insert(
        file.to_path_buf(),
        FileSnapshot {
            path: file.to_path_buf(),
            content: Some(old.into()),
            unix_mode: None,
        },
    );
    save_points(session, &points).await;
}

async fn rewrite_taint(session: &Path, target: u64, taint: CheckpointTaint) {
    let mut points = load_points(&rewind_points_path(session)).await.unwrap();
    let point = points
        .iter_mut()
        .find(|point| point.prompt_index == target)
        .unwrap();
    point
        .taints
        .retain(|existing| !matches!(existing, CheckpointTaint::Subagent { .. }));
    point.mark_taint(taint);
    save_points(session, &points).await;
}

async fn strip_subagent_taints(session: &Path) {
    let mut points = load_points(&rewind_points_path(session)).await.unwrap();
    for point in &mut points {
        point
            .taints
            .retain(|taint| !matches!(taint, CheckpointTaint::Subagent { .. }));
    }
    save_points(session, &points).await;
}

async fn save_points(session: &Path, points: &[RewindPoint]) {
    let mut bytes = Vec::new();
    for point in points {
        serde_json::to_writer(&mut bytes, point).unwrap();
        bytes.push(b'\n');
    }
    std::fs::write(rewind_points_path(session), bytes).unwrap();
}
