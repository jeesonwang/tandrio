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
    ChildConfigResolver, ChildSessionConfig, ConfigRef, ConfigSourceRef, CredentialRef,
    PersistedChildConfig, ReloadConfigError, SessionCommand, SubagentBoot, SubagentError,
    SubagentManager, SubagentParent, SubagentRecord, SubagentStatus,
};
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tools::{PermissionHandle, SubagentDelivery, SubagentSnapshot};

use super::{completed, gate, wait_until, ParentFixture, SpawnPause};

const REFUSAL: &str = "Rewind refused: the range contains a subagent checkpoint. Subagents are still running. File edits already made are kept.";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_shutdown() {
    double_unload_frees_one_slot().await;
    shutdown_failure_keeps_resident().await;
    full_pool_unloads_oldest_idle_only().await;
    unloaded_completed_reloads_from_memory().await;
    unloaded_cancelled_send_is_not_resumable().await;
    resident_cancelled_send_returns_to_running().await;
    close_all_aggregates_and_reopens().await;
    shutdown_rejects_new_spawns().await;
    dropped_stop_future_still_finishes().await;
    batch_stop_shares_one_budget().await;
    batch_stop_untracks_finished_child_when_budget_is_spent().await;
    delete_does_not_start_when_shutdown_fails().await;
    dropped_session_shutdown_still_collects().await;
    failed_session_shutdown_stays_visible().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_parent_rewind() {
    subagent_taint_refuses_without_stopping_children().await;
    clean_rewind_keeps_files_usage_and_reloadable_children().await;
    other_taints_still_rewind_conversation_and_usage().await;
    recheck_mark_refuses_and_restores_admission().await;
    uncommitted_reservation_without_mark_is_cancelled().await;
    open_agents_taint_new_turns_until_unload().await;
    failed_close_barrier_survives_rewind().await;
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
    let mut ids = Vec::new();
    for index in 0..64 {
        let id = spawn_ok(&manager, &format!("healthy-{index}")).await;
        wait_status(&manager, &id, SubagentStatus::Completed).await;
        ids.push(id);
    }
    let listed = manager.list().await.expect("64 healthy records");
    assert_eq!(listed.agents.len(), 64);
    assert!(listed.agents.iter().all(|row| row.reloadable));

    let id = spawn_ok(&manager, "sixty-fifth").await;
    wait_status(&manager, &id, SubagentStatus::Completed).await;
    ids.push(id);
    fixture.factory.fail_next_creates(1);
    let failed = manager
        .spawn(
            "factory failure at full cache".into(),
            &CancellationToken::new(),
        )
        .await
        .expect_err("factory failure");
    assert!(matches!(failed, SubagentError::Runtime(_)));
    let id = spawn_ok(&manager, "after factory failure").await;
    wait_status(&manager, &id, SubagentStatus::Completed).await;
    ids.push(id);

    let pause = gate(SpawnPause::AfterActorCreated);
    manager.set_spawn_test_gate(Some(pause.clone()));
    let cancel = CancellationToken::new();
    let cancelled = {
        let manager = manager.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move { manager.spawn("cancel at full cache".into(), &cancel).await })
    };
    timeout(Duration::from_secs(5), pause.entered.notified())
        .await
        .expect("child actor created");
    cancel.cancel();
    assert_eq!(
        timeout(Duration::from_secs(5), cancelled)
            .await
            .expect("cancelled spawn settled")
            .expect("spawn task")
            .expect_err("cancelled spawn"),
        SubagentError::Cancelled
    );
    manager.set_spawn_test_gate(None);
    let id = spawn_ok(&manager, "after cancelled create").await;
    wait_status(&manager, &id, SubagentStatus::Completed).await;
    ids.push(id);

    let listed = manager.list().await.expect("bounded visible history");
    assert_eq!(listed.agents.len(), 64);
    assert!(listed.truncated);
    assert_eq!(listed.agents.iter().filter(|row| row.resident).count(), 4);
    for id in ids {
        assert!(manager.lookup(&id).expect("historical identity").reloadable);
    }
    manager.shutdown().await.expect("shutdown after retries");
    assert!(!manager.has_open_agents());
    fixture.release_turn.notify_waiters();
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
    let id = "a3000000000000000000000000000001";
    let mut record = sample_record(
        &fixture.handle.session_id(),
        id,
        spec,
        SubagentStatus::Pending,
        false,
        None,
        "2026-10-11T00:00:00.000Z",
    );
    record.resident = false;
    record.snapshot.resident = false;
    write_meta(&fixture.store_dir, &record);

    for pass in 1..=3 {
        let boot = SubagentBoot::load(fixture.handle.session_path(), fixture.resolver.as_ref())
            .await
            .unwrap_or_else(|err| panic!("recovery pass {pass}: {err:?}"));
        let manager = SubagentManager::new(
            SubagentParent::from_session(&fixture.handle, fixture.resolver.clone()).unwrap(),
            fixture.factory.clone(),
            boot,
        );
        let recovered = manager.lookup(id).expect("uncommitted tombstone");
        assert_eq!(recovered.status, SubagentStatus::Interrupted);
        assert!(!recovered.resident);
        assert!(!recovered.reloadable);
        assert!(recovered.session_path.is_none());
        let send = manager
            .send_message(
                id,
                "cannot resume an uncommitted child".into(),
                SubagentDelivery::Steer,
                &CancellationToken::new(),
            )
            .await
            .expect_err("uncommitted tombstone");
        assert_eq!(send, SubagentError::NotResumable);
        manager.shutdown().await.expect("empty recovered manager");
    }
    assert_eq!(fixture.factory.create_count(), 0);
    fixture.handle.shutdown().await.unwrap();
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
    let id = "a3000000000000000000000000000002";
    let base = sample_record(
        &fixture.handle.session_id(),
        id,
        spec,
        SubagentStatus::Interrupted,
        false,
        None,
        "2026-10-11T00:00:00.000Z",
    );
    let mut cases = Vec::new();
    for status in [
        SubagentStatus::Completed,
        SubagentStatus::Failed,
        SubagentStatus::Running,
        SubagentStatus::Cancelled,
    ] {
        for reloadable in [false, true] {
            let mut record = base.clone();
            record.snapshot.status = status;
            record.resident = false;
            record.snapshot.resident = false;
            record.reloadable = reloadable;
            record.snapshot.reloadable = reloadable;
            cases.push(record);
        }
    }
    cases.push(base.clone()); // Resident Interrupted is not an uncommitted tombstone.
    let mut snapshot_resident = base.clone();
    snapshot_resident.resident = false;
    cases.push(snapshot_resident);
    let mut record_resident = base.clone();
    record_resident.snapshot.resident = false;
    cases.push(record_resident);
    let mut submitted = base.clone();
    submitted.resident = false;
    submitted.snapshot.resident = false;
    submitted.snapshot.submission_id = Some("accepted-without-transcript".into());
    cases.push(submitted);
    for reloadable_snapshot in [false, true] {
        let mut reloadable = base.clone();
        reloadable.resident = false;
        reloadable.snapshot.resident = false;
        reloadable.reloadable = !reloadable_snapshot;
        reloadable.snapshot.reloadable = reloadable_snapshot;
        cases.push(reloadable);
    }
    let mut record_failure = base.clone();
    record_failure.resident = false;
    record_failure.snapshot.resident = false;
    record_failure.reload_failure = Some(ReloadConfigError::SourceMissing);
    cases.push(record_failure);
    let mut snapshot_failure = base;
    snapshot_failure.resident = false;
    snapshot_failure.snapshot.resident = false;
    snapshot_failure.snapshot.reload_failure = Some("source_missing".into());
    cases.push(snapshot_failure);

    for record in cases {
        write_meta(&fixture.store_dir, &record);
        let error = SubagentBoot::load(fixture.handle.session_path(), fixture.resolver.as_ref())
            .await
            .err()
            .expect("missing transcript is corrupt");
        assert!(matches!(error, SubagentError::Persistence(_)), "{record:?}");
    }
    fixture.handle.shutdown().await.unwrap();
}

async fn double_unload_frees_one_slot() {
    let fixture = ParentFixture::boot_with_scripts(1, many_completed(8)).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let mut ids = Vec::new();
    for index in 0..4 {
        ids.push(spawn_ok(&manager, &format!("idle-{index}")).await);
        wait_status(&manager, &ids[index], SubagentStatus::Completed).await;
    }
    let first = manager.clone();
    let second = manager.clone();
    let cancel_a = CancellationToken::new();
    let cancel_b = CancellationToken::new();
    let (left, right) = tokio::join!(
        first.spawn("extra-a".into(), &cancel_a),
        second.spawn("extra-b".into(), &cancel_b),
    );
    assert!(left.is_ok(), "{left:?}");
    assert!(right.is_ok(), "{right:?}");
    let listed = manager.list().await.expect("list");
    let resident = listed.agents.iter().filter(|row| row.resident).count();
    let unloaded = listed.agents.iter().filter(|row| !row.resident).count();
    assert_eq!(resident, 4, "{listed:?}");
    assert_eq!(unloaded, 2, "{listed:?}");
    assert!(manager.has_open_agents());
    fixture.release_turn.notify_waiters();
}

async fn shutdown_failure_keeps_resident() {
    let fixture = ParentFixture::boot_with_scripts(1, many_completed(8)).await;
    fixture.open_checkpoint().await;
    arm_failed_shutdown(&fixture);
    let manager = fixture.manager();
    let oldest = spawn_ok(&manager, "oldest").await;
    wait_status(&manager, &oldest, SubagentStatus::Completed).await;
    for index in 0..3 {
        let id = spawn_ok(&manager, &format!("peer-{index}")).await;
        wait_status(&manager, &id, SubagentStatus::Completed).await;
    }
    let blocked = manager
        .spawn("needs-a-slot".into(), &CancellationToken::new())
        .await
        .expect_err("unload must fail");
    assert!(matches!(blocked, SubagentError::Runtime(ref text) if text.contains(&oldest)));
    let kept = manager.lookup(&oldest).expect("oldest");
    assert!(kept.resident);
    assert!(kept.reloadable);
    assert_eq!(kept.status, SubagentStatus::Completed);
    let again = manager
        .spawn("still-full".into(), &CancellationToken::new())
        .await
        .expect_err("failed resident still occupies a slot");
    assert!(matches!(
        again,
        SubagentError::Runtime(_) | SubagentError::CapacityExceeded
    ));
    assert!(manager.lookup(&oldest).expect("still").resident);
    fixture.release_turn.notify_waiters();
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
    let oldest = spawn_ok(&manager, "oldest-idle").await;
    wait_status(&manager, &oldest, SubagentStatus::Completed).await;
    let failed = spawn_ok(&manager, "failed-idle").await;
    wait_status(&manager, &failed, SubagentStatus::Failed).await;
    let cancelled = spawn_ok(&manager, "cancelled-idle").await;
    wait_status(&manager, &cancelled, SubagentStatus::Running).await;
    manager.interrupt(&cancelled).await.expect("interrupt");
    wait_status(&manager, &cancelled, SubagentStatus::Cancelled).await;
    let running = spawn_ok(&manager, "still-running").await;
    wait_status(&manager, &running, SubagentStatus::Running).await;
    manager
        .send_message(
            &running,
            "stay queued".into(),
            SubagentDelivery::Queue,
            &CancellationToken::new(),
        )
        .await
        .expect("queue follow-up");
    let created = spawn_ok(&manager, "fifth").await;
    let oldest_snap = manager.lookup(&oldest).expect("oldest");
    assert!(!oldest_snap.resident);
    assert!(oldest_snap.reloadable);
    assert_eq!(oldest_snap.status, SubagentStatus::Completed);
    for id in [&failed, &cancelled, &running, &created] {
        assert!(manager.lookup(id).expect("kept").resident, "{id}");
    }
    assert_eq!(
        manager.lookup(&running).expect("running").status,
        SubagentStatus::Running
    );
    assert_eq!(
        manager.lookup(&cancelled).expect("cancelled").status,
        SubagentStatus::Cancelled
    );
    fixture.release_turn.notify_waiters();
}

async fn unloaded_completed_reloads_from_memory() {
    let fixture = ParentFixture::boot_with_scripts(2, many_completed(6)).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let id = spawn_ok(&manager, "remember-config").await;
    wait_status(&manager, &id, SubagentStatus::Completed).await;
    for index in 0..3 {
        let peer = spawn_ok(&manager, &format!("fill-{index}")).await;
        wait_status(&manager, &peer, SubagentStatus::Completed).await;
    }
    let _fifth = spawn_ok(&manager, "evict-oldest").await;
    let unloaded = manager.lookup(&id).expect("unloaded");
    assert!(!unloaded.resident);
    assert!(unloaded.reloadable);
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
    let submission = manager
        .send_message(
            &id,
            "reload from memory".into(),
            SubagentDelivery::Steer,
            &CancellationToken::new(),
        )
        .await
        .expect("memory reload");
    assert!(!submission.is_empty());
    assert_eq!(fixture.factory.create_count(), creates);
    assert_eq!(jsonl_count(&fixture.store_dir), jsonl_before);
    let restored = manager.lookup(&id).expect("restored");
    assert_eq!(restored.session_path.as_deref(), Some(path.as_str()));
    assert!(restored.resident);
    assert!(restored.reloadable);
    assert_eq!(restored.status, SubagentStatus::Running);
    let models = fixture.seen_models.lock().expect("models");
    assert_eq!(models.last().map(String::as_str), Some("switched-model"));
    fixture.release_turn.notify_waiters();
}

async fn unloaded_cancelled_send_is_not_resumable() {
    let scripts = vec![
        vec![ScriptedResponse::HangUntilCancel],
        vec![completed("b")],
        vec![completed("c")],
        vec![completed("d")],
        vec![completed("e")],
    ];
    let fixture = ParentFixture::boot_with_scripts(1, scripts).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let cancelled = spawn_ok(&manager, "cancel-me").await;
    wait_status(&manager, &cancelled, SubagentStatus::Running).await;
    manager.interrupt(&cancelled).await.expect("interrupt");
    wait_status(&manager, &cancelled, SubagentStatus::Cancelled).await;
    for index in 0..3 {
        let id = spawn_ok(&manager, &format!("fill-{index}")).await;
        wait_status(&manager, &id, SubagentStatus::Completed).await;
    }
    let _ = spawn_ok(&manager, "evict-cancelled").await;
    let snap = manager.lookup(&cancelled).expect("tombstone");
    assert!(!snap.resident);
    assert!(!snap.reloadable);
    let error = manager
        .send_message(
            &cancelled,
            "again".into(),
            SubagentDelivery::Steer,
            &CancellationToken::new(),
        )
        .await
        .expect_err("unloaded cancelled");
    assert_eq!(error, SubagentError::NotResumable);
    fixture.release_turn.notify_waiters();
}

async fn resident_cancelled_send_returns_to_running() {
    let fixture = ParentFixture::boot_with_scripts(1, many_hang(2)).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let id = spawn_ok(&manager, "cancel-resident").await;
    wait_status(&manager, &id, SubagentStatus::Running).await;
    manager.interrupt(&id).await.expect("interrupt");
    wait_status(&manager, &id, SubagentStatus::Cancelled).await;
    let before = manager.lookup(&id).expect("cancelled");
    assert!(before.resident);
    assert!(before.reloadable);
    manager
        .send_message(
            &id,
            "resume resident".into(),
            SubagentDelivery::Steer,
            &CancellationToken::new(),
        )
        .await
        .expect("resident cancelled accepts send");
    wait_status(&manager, &id, SubagentStatus::Running).await;
    let after = manager.lookup(&id).expect("running");
    assert!(after.resident);
    assert!(after.reloadable);
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_internal_stop_of_running_turn_is_not_reloadable() {
    let fixture =
        ParentFixture::boot_with_scripts(1, vec![vec![ScriptedResponse::HangUntilCancel]]).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let id = spawn_ok(&manager, "unfinished").await;
    wait_status(&manager, &id, SubagentStatus::Running).await;
    manager.close_all().await.expect("stop");
    let snapshot = manager.lookup(&id).expect("stopped");
    let send = manager
        .send_message(
            &id,
            "must be rejected".into(),
            SubagentDelivery::Queue,
            &CancellationToken::new(),
        )
        .await
        .expect_err("unfinished stop");
    assert_eq!(snapshot.status, SubagentStatus::Interrupted);
    assert!(!snapshot.resident);
    assert!(!snapshot.reloadable);
    assert_eq!(send, SubagentError::NotResumable);
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_internal_stop_cancelled_crash_is_not_reloadable() {
    let fixture = ParentFixture::boot().await;
    let spec = fixture
        .handle
        .snapshot_for_subagent()
        .await
        .unwrap()
        .reload_spec;
    let id = "a4000000000000000000000000000001";
    let mut record = sample_record(
        &fixture.handle.session_id(),
        id,
        spec,
        SubagentStatus::Cancelled,
        true,
        Some(fixture.store_dir.join("child.jsonl").display().to_string()),
        "2026-10-12T00:00:00.000Z",
    );
    record.resident = true;
    record.snapshot.resident = true;
    record.reloadable = true;
    record.snapshot.reloadable = true;
    write_meta(&fixture.store_dir, &record);

    for pass in 1..=2 {
        let boot = SubagentBoot::load(fixture.handle.session_path(), fixture.resolver.as_ref())
            .await
            .unwrap_or_else(|err| panic!("recovery pass {pass}: {err:?}"));
        let manager = SubagentManager::new(
            SubagentParent::from_session(&fixture.handle, fixture.resolver.clone()).unwrap(),
            fixture.factory.clone(),
            boot,
        );
        let recovered = manager.lookup(id).expect("cancelled tombstone");
        assert_eq!(recovered.status, SubagentStatus::Cancelled);
        assert!(!recovered.resident);
        assert!(!recovered.reloadable);
        let send = manager
            .send_message(
                id,
                "must be rejected".into(),
                SubagentDelivery::Steer,
                &CancellationToken::new(),
            )
            .await
            .expect_err("recovered cancelled");
        assert_eq!(send, SubagentError::NotResumable);
        manager.shutdown().await.expect("recovered manager");
    }
    assert_eq!(fixture.factory.create_count(), 0);
    fixture.handle.shutdown().await.unwrap();
}

async fn close_all_aggregates_and_reopens() {
    let fixture = ParentFixture::boot_with_scripts(1, many_completed(4)).await;
    fixture.open_checkpoint().await;
    arm_failed_shutdown(&fixture);
    let manager = fixture.manager();
    let failed = spawn_ok(&manager, "fails-stop").await;
    wait_status(&manager, &failed, SubagentStatus::Completed).await;
    let stopped = spawn_ok(&manager, "stops-clean").await;
    wait_status(&manager, &stopped, SubagentStatus::Completed).await;
    let error = manager.close_all().await.expect_err("aggregated");
    match error {
        SubagentError::Runtime(text) => {
            assert!(text.contains(&failed), "{text}");
            assert!(text.contains(&stopped) || !manager.lookup(&stopped).unwrap().resident);
        }
        other => panic!("expected runtime aggregate, got {other:?}"),
    }
    assert!(manager.lookup(&failed).expect("failed").resident);
    assert!(!manager.lookup(&stopped).expect("stopped").resident);
    let rejected = manager
        .spawn("during-barrier".into(), &CancellationToken::new())
        .await
        .expect_err("barrier");
    assert_eq!(rejected, SubagentError::ShuttingDown);
    fixture.release_turn.notify_waiters();

    let fixture = ParentFixture::boot_with_scripts(1, many_completed(3)).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let id = spawn_ok(&manager, "close-me").await;
    wait_status(&manager, &id, SubagentStatus::Completed).await;
    manager.close_all().await.expect("close_all");
    assert!(!manager.lookup(&id).expect("unloaded").resident);
    spawn_ok(&manager, "after-reopen").await;
    manager.shutdown().await.expect("shutdown");
    let denied = manager
        .spawn("after-shutdown".into(), &CancellationToken::new())
        .await
        .expect_err("closed");
    assert_eq!(denied, SubagentError::ShuttingDown);
    manager.close_all().await.expect("close after shutdown");
    let still = manager
        .spawn("still-closed".into(), &CancellationToken::new())
        .await
        .expect_err("permanent");
    assert_eq!(still, SubagentError::ShuttingDown);
    fixture.release_turn.notify_waiters();
}

async fn shutdown_rejects_new_spawns() {
    let fixture = ParentFixture::boot().await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let id = spawn_ok(&manager, "one").await;
    wait_status(&manager, &id, SubagentStatus::Completed).await;
    manager.shutdown().await.expect("shutdown");
    let error = manager
        .spawn("nope".into(), &CancellationToken::new())
        .await
        .expect_err("shutdown");
    assert_eq!(error, SubagentError::ShuttingDown);
    let send = manager
        .send_message(
            &id,
            "nope".into(),
            SubagentDelivery::Steer,
            &CancellationToken::new(),
        )
        .await
        .expect_err("send closed");
    assert_eq!(send, SubagentError::ShuttingDown);
    fixture.release_turn.notify_waiters();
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
    let id = spawn_ok(&manager, "held").await;
    wait_status(&manager, &id, SubagentStatus::Completed).await;
    let worker = manager.clone();
    let task = tokio::spawn(async move { worker.close_all().await });
    timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("stop started");
    task.abort();
    let _ = task.await;
    release.notify_waiters();
    wait_until(|| manager.lookup(&id).is_ok_and(|snap| !snap.resident)).await;
    assert!(manager.lookup(&id).expect("record").reloadable);
    fixture.release_turn.notify_waiters();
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
    let first = spawn_ok(&manager, "hang-stop-a").await;
    wait_status(&manager, &first, SubagentStatus::Completed).await;
    *fixture.next_shutdown_hold.lock().expect("hold") = Some(ShutdownTestHold {
        started: Arc::new(Notify::new()),
        release: Arc::clone(&release_b),
        fail_with: None,
    });
    let second = spawn_ok(&manager, "hang-stop-b").await;
    wait_status(&manager, &second, SubagentStatus::Completed).await;
    let started_at = Instant::now();
    let error = manager.close_all().await.expect_err("timeout");
    let elapsed = started_at.elapsed();
    assert!(
        elapsed < Duration::from_secs(15),
        "budget too slow: {elapsed:?}"
    );
    assert!(
        elapsed >= Duration::from_secs(9),
        "budget too fast: {elapsed:?}"
    );
    match error {
        SubagentError::Runtime(text) => {
            assert!(text.contains(&first), "{text}");
            assert!(text.contains(&second), "{text}");
        }
        other => panic!("{other:?}"),
    }
    assert!(manager.lookup(&first).expect("a").resident);
    assert!(manager.lookup(&second).expect("b").resident);
    release_a.notify_waiters();
    release_b.notify_waiters();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(manager.lookup(&first).expect("a late").resident);
    assert!(manager.lookup(&second).expect("b late").resident);
    fixture.release_turn.notify_waiters();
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
    let slow = spawn_ok(&manager, "slow-stop").await;
    wait_status(&manager, &slow, SubagentStatus::Completed).await;
    let fast = spawn_ok(&manager, "fast-stop").await;
    wait_status(&manager, &fast, SubagentStatus::Completed).await;
    assert!(
        slow < fast,
        "slow id must be waited on first so the shared budget is already spent"
    );
    let started_at = Instant::now();
    let error = manager.close_all().await.expect_err("slow child times out");
    let elapsed = started_at.elapsed();
    assert!(
        elapsed < Duration::from_secs(15),
        "budget too slow: {elapsed:?}"
    );
    assert!(
        elapsed >= Duration::from_secs(9),
        "budget too fast: {elapsed:?}"
    );
    match error {
        SubagentError::Runtime(text) => {
            assert!(text.contains(&slow), "{text}");
            assert!(!text.contains(&fast), "{text}");
        }
        other => panic!("{other:?}"),
    }
    assert!(!manager.lookup(&fast).expect("fast").resident);
    assert!(manager.lookup(&slow).expect("slow").resident);
    release.notify_one();
    let slow_probe = fixture.observed.lock().expect("obs")[0].probe.clone();
    wait_until(|| slow_probe.exited()).await;
    manager.close_all().await.expect("late ok untracks");
    assert!(!manager.lookup(&slow).expect("slow late").resident);
    fixture.release_turn.notify_waiters();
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
}

async fn delete_does_not_start_when_shutdown_fails() {
    let fixture = ParentFixture::boot_with_scripts(1, vec![vec![completed("delete")]]).await;
    fixture.open_checkpoint().await;
    arm_failed_shutdown(&fixture);
    let manager = fixture.manager();
    let id = spawn_ok(&manager, "keep-artifacts").await;
    wait_status(&manager, &id, SubagentStatus::Completed).await;
    let error = fixture.handle.delete().await.expect_err("delete");
    assert!(!error.is_empty());
    assert!(fixture.handle.session_path().exists());
    assert!(fixture.store_dir.join(format!("{id}.meta.json")).exists());
    fixture.release_turn.notify_waiters();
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
}

async fn subagent_taint_refuses_without_stopping_children() {
    let fixture =
        ParentFixture::boot_with_scripts(1, vec![vec![ScriptedResponse::HangUntilCancel]]).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let id = spawn_ok(&manager, "keep-running").await;
    wait_status(&manager, &id, SubagentStatus::Running).await;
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
    let target = points_before[0].prompt_index;
    rewrite_point_before(&fixture.handle.session_path(), target, &edited, "old-bytes").await;
    let report = rewind(&fixture.handle, target).await;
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
    let child = manager.lookup(&id).expect("child");
    assert_eq!(child.status, SubagentStatus::Running);
    assert!(child.resident);
    assert!(!fixture.observed.lock().expect("obs")[0].probe.exited());
    assert!(manager.has_open_agents());
}

async fn clean_rewind_keeps_files_usage_and_reloadable_children() {
    let fixture = ParentFixture::boot_with_turns(3).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let id = spawn_ok(&manager, "unload-me").await;
    wait_status(&manager, &id, SubagentStatus::Completed).await;
    let child_path = manager
        .lookup(&id)
        .expect("child")
        .session_path
        .clone()
        .expect("path");
    manager.close_all().await.expect("unload");
    assert!(manager.lookup(&id).expect("unloaded").reloadable);
    assert!(!manager.lookup(&id).expect("unloaded").resident);
    fixture.finish_turn().await;
    fixture.open_checkpoint().await;
    fixture.finish_turn().await;
    let points = load_points(&rewind_points_path(&fixture.handle.session_path()))
        .await
        .expect("points");
    let target = points.last().expect("clean point").prompt_index;
    assert!(points.iter().any(|point| {
        point.prompt_index < target
            && point
                .taints
                .iter()
                .any(|taint| matches!(taint, CheckpointTaint::Subagent { .. }))
    }));
    let edited = fixture.handle.cwd().join("kept.txt");
    std::fs::write(&edited, b"new-bytes").expect("edit");
    rewrite_point_before(&fixture.handle.session_path(), target, &edited, "old-bytes").await;
    seed_usage(&fixture).await;
    let report = rewind(&fixture.handle, target).await;
    assert_eq!(report.message, "rewound");
    assert!(report.restored.is_empty());
    assert_eq!(std::fs::read(&edited).expect("kept"), b"new-bytes");
    assert_eq!(auth_total(&fixture).await, None);
    let kept = manager.lookup(&id).expect("reloadable");
    assert!(kept.reloadable);
    assert!(!kept.resident);
    assert!(Path::new(&child_path).exists());
    fixture.open_checkpoint().await;
    spawn_ok(&manager, "admission-open").await;
    fixture.release_turn.notify_waiters();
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
    }
}

async fn recheck_mark_refuses_and_restores_admission() {
    let fixture = ParentFixture::boot_with_turns(3).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let id = spawn_ok(&manager, "before-clean").await;
    wait_status(&manager, &id, SubagentStatus::Completed).await;
    let child_path = manager.lookup(&id).unwrap().session_path.clone().unwrap();
    manager.close_all().await.expect("unload");
    fixture.finish_turn().await;
    fixture.open_checkpoint().await;
    fixture.finish_turn().await;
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
    assert!(manager.lookup(&id).expect("still reloadable").reloadable);
    fixture.handle.set_rewind_recheck_hold(None);
    fixture.open_checkpoint().await;
    spawn_ok(&manager, "admission-restored").await;
    fixture.release_turn.notify_waiters();
}

async fn uncommitted_reservation_without_mark_is_cancelled() {
    let fixture = ParentFixture::boot_with_turns(2).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let pause = gate(SpawnPause::AfterAcceptBeforeCommit);
    manager.set_spawn_test_gate(Some(pause.clone()));
    let worker = manager.clone();
    let task = tokio::spawn(async move {
        worker
            .spawn("uncommitted".into(), &CancellationToken::new())
            .await
    });
    timeout(Duration::from_secs(3), pause.entered.notified())
        .await
        .expect("before commit");
    fixture.finish_turn().await;
    let points = load_points(&rewind_points_path(&fixture.handle.session_path()))
        .await
        .expect("points");
    let target = points[0].prompt_index;
    strip_subagent_taints(&fixture.handle.session_path()).await;
    let report = rewind(&fixture.handle, target).await;
    assert_eq!(report.message, "rewound");
    pause.release.notify_waiters();
    let result = timeout(Duration::from_secs(3), task)
        .await
        .expect("spawn finished")
        .expect("join");
    assert_eq!(
        result.expect_err("reservation cancelled"),
        SubagentError::Cancelled
    );
    assert!(manager
        .list()
        .await
        .expect("list")
        .agents
        .iter()
        .all(|row| !row.resident));
    manager.set_spawn_test_gate(None);
    fixture.open_checkpoint().await;
    spawn_ok(&manager, "slot-free").await;
    fixture.release_turn.notify_waiters();
}

async fn open_agents_taint_new_turns_until_unload() {
    let fixture = ParentFixture::boot_with_turns(3).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let id = spawn_ok(&manager, "resident").await;
    wait_status(&manager, &id, SubagentStatus::Completed).await;
    fixture.finish_turn().await;
    fixture.open_checkpoint().await;
    let open = fixture.handle.open_checkpoint_taints().unwrap_or_default();
    assert!(
        open.iter()
            .any(|taint| matches!(taint, CheckpointTaint::Subagent { .. })),
        "resident must taint the new turn: {open:?}"
    );
    fixture.finish_turn().await;
    manager.close_all().await.expect("unload");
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
    let tainted = points.iter().find(|point| {
        point
            .taints
            .iter()
            .any(|taint| matches!(taint, CheckpointTaint::Subagent { .. }))
    });
    let tainted_index = tainted.expect("old mark").prompt_index;
    let refused = rewind(&fixture.handle, tainted_index).await;
    assert_eq!(refused.message, REFUSAL);
    let clean_index = points.last().unwrap().prompt_index;
    let rewound = rewind(&fixture.handle, clean_index).await;
    assert_eq!(rewound.message, "rewound");
}

async fn failed_close_barrier_survives_rewind() {
    let fixture = ParentFixture::boot_with_turns(3).await;
    fixture.open_checkpoint().await;
    fixture.finish_turn().await;
    let points = load_points(&rewind_points_path(&fixture.handle.session_path()))
        .await
        .expect("points");
    let target = points[0].prompt_index;
    fixture.open_checkpoint().await;
    arm_failed_shutdown(&fixture);
    let manager = fixture.manager();
    let id = spawn_ok(&manager, "fails-stop").await;
    wait_status(&manager, &id, SubagentStatus::Completed).await;
    let error = manager.close_all().await.expect_err("barrier stays");
    assert!(
        matches!(error, SubagentError::Runtime(ref text) if text.contains(&id)),
        "{error:?}"
    );
    assert!(manager.lookup(&id).expect("resident").resident);
    fixture.finish_turn().await;
    // Refusal returns before ReopenAdmission runs. Strip the mark so this
    // rewind reaches Drop and would reopen a barrier it does not own.
    strip_subagent_taints(&fixture.handle.session_path()).await;
    let report = rewind(&fixture.handle, target).await;
    assert_eq!(
        report.message, "rewound",
        "rewind must reach admission restore"
    );
    assert!(manager.lookup(&id).expect("still resident").resident);
    fixture.open_checkpoint().await;
    let denied = manager
        .spawn("after-rewind".into(), &CancellationToken::new())
        .await
        .expect_err("barrier");
    assert_eq!(denied, SubagentError::ShuttingDown);
    fixture.release_turn.notify_waiters();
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
    let mut good = sample_record(
        &parent_id,
        "a1000000000000000000000000000001",
        spec_with(&spec, &source, "rev-saved", "saved-model", vec![]),
        SubagentStatus::Completed,
        true,
        Some(child_path_text.clone()),
        "2026-03-01T00:00:10.000Z",
    );
    good.creation_config.definition.permission_mode = "bypass_permissions".into();
    let good_again = sample_record(
        &parent_id,
        "a1000000000000000000000000000002",
        spec_with(&spec, &source, "rev-saved", "saved-model", vec![]),
        SubagentStatus::Failed,
        true,
        Some(child_path_text.clone()),
        "2026-03-01T00:00:11.000Z",
    );
    let ephemeral = sample_record(
        &parent_id,
        "a1000000000000000000000000000003",
        spec.clone(),
        SubagentStatus::Completed,
        true,
        Some(child_path_text.clone()),
        "2026-03-01T00:00:12.000Z",
    );
    let changed = sample_record(
        &parent_id,
        "a1000000000000000000000000000004",
        spec_with(&spec, &source, "rev-other", "saved-model", vec![]),
        SubagentStatus::Completed,
        true,
        Some(child_path_text.clone()),
        "2026-03-01T00:00:13.000Z",
    );
    let source_missing = sample_record(
        &parent_id,
        "a1000000000000000000000000000005",
        spec_with(&spec, &missing, "rev-saved", "saved-model", vec![]),
        SubagentStatus::Failed,
        true,
        Some(child_path_text.clone()),
        "2026-03-01T00:00:14.000Z",
    );
    let credential = sample_record(
        &parent_id,
        "a1000000000000000000000000000006",
        spec_with(
            &spec,
            &source,
            "rev-saved",
            "saved-model",
            vec![CredentialRef::Unavailable],
        ),
        SubagentStatus::Completed,
        true,
        Some(child_path_text.clone()),
        "2026-03-01T00:00:15.000Z",
    );
    // Both records are reloaded into live actors; their transcripts must be distinct.
    let (_env_child_id, env_child_path) =
        chat::create_session_file(&fixture.store_dir).expect("env credential jsonl");
    let env_rotated = sample_record(
        &parent_id,
        "a100000000000000000000000000000b",
        spec_with(
            &spec,
            &source,
            "rev-saved",
            "saved-model",
            vec![CredentialRef::Env {
                name: "API_TOKEN".into(),
            }],
        ),
        SubagentStatus::Completed,
        true,
        Some(child_path_display(&env_child_path)),
        "2026-03-01T00:00:19.000Z",
    );
    let pending = sample_record(
        &parent_id,
        "a1000000000000000000000000000007",
        spec.clone(),
        SubagentStatus::Pending,
        true,
        None,
        "2026-03-01T00:00:16.000Z",
    );
    let running = sample_record(
        &parent_id,
        "a1000000000000000000000000000008",
        spec.clone(),
        SubagentStatus::Running,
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
    let cancelled = sample_record(
        &parent_id,
        "a1000000000000000000000000000009",
        spec.clone(),
        SubagentStatus::Cancelled,
        false,
        Some(child_path_display(&child_path)),
        "2026-03-01T00:00:18.000Z",
    );
    let mut interrupted = cancelled.clone();
    interrupted.snapshot.agent_id = "a100000000000000000000000000000a".into();
    interrupted.snapshot.status = SubagentStatus::Interrupted;
    interrupted.reloadable = false;
    interrupted.snapshot.reloadable = false;
    let mut records = vec![
        good,
        good_again,
        ephemeral,
        changed,
        source_missing,
        credential,
        env_rotated,
        pending,
        running,
        cancelled,
        interrupted,
    ];
    for index in 1..=65 {
        let mut filler = records[0].clone();
        filler.snapshot.agent_id = format!("{index:032x}");
        filler.reloadable = false;
        filler.snapshot.reloadable = false;
        filler.snapshot.status = SubagentStatus::Completed;
        filler.resident = true;
        filler.snapshot.resident = true;
        filler.updated_at = format!("2026-01-01T00:00:{index:02}.000Z");
        filler.created_at = filler.updated_at.clone();
        records.push(filler);
    }
    for record in &records {
        write_meta(&fixture.store_dir, record);
    }
    write_meta(&fixture.store_dir, &{
        let mut corrupt_parent = records[0].clone();
        corrupt_parent.snapshot.agent_id = "b1000000000000000000000000000001".into();
        corrupt_parent.parent_session_id = "other-parent".into();
        corrupt_parent
    });
    let creates = fixture.factory.create_count();
    let seen_before = fixture.seen_models.lock().expect("models").len();
    let bypass_before = fixture.counting.bypass_sets();
    let accept_before = fixture.counting.accept_sets();
    std::fs::write(
        fixture
            .store_dir
            .join("c1000000000000000000000000000001.meta.json"),
        b"{",
    )
    .unwrap();
    let corrupt = SubagentBoot::load(fixture.handle.session_path(), resolver.as_ref()).await;
    assert!(corrupt.is_err(), "corrupt metadata must abort startup");
    std::fs::remove_file(
        fixture
            .store_dir
            .join("c1000000000000000000000000000001.meta.json"),
    )
    .unwrap();
    std::fs::write(
        fixture
            .store_dir
            .join("b1000000000000000000000000000001.meta.json"),
        br#"{"version":99}"#,
    )
    .unwrap();
    let unsupported = SubagentBoot::load(fixture.handle.session_path(), resolver.as_ref()).await;
    assert!(
        unsupported.is_err(),
        "unsupported metadata must abort startup"
    );
    std::fs::remove_file(
        fixture
            .store_dir
            .join("b1000000000000000000000000000001.meta.json"),
    )
    .unwrap();
    let mut no_path = records[0].clone();
    no_path.snapshot.agent_id = "d1000000000000000000000000000001".into();
    no_path.snapshot.session_path = None;
    no_path.snapshot.status = SubagentStatus::Completed;
    write_meta(&fixture.store_dir, &no_path);
    let missing_path = SubagentBoot::load(fixture.handle.session_path(), resolver.as_ref()).await;
    assert!(
        missing_path.is_err(),
        "completed without a session path is corrupt"
    );
    std::fs::remove_file(
        fixture
            .store_dir
            .join("d1000000000000000000000000000001.meta.json"),
    )
    .unwrap();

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
    let manager = SubagentManager::new(
        SubagentParent::from_session(
            &fixture.handle,
            resolver.clone() as Arc<dyn ChildConfigResolver>,
        )
        .unwrap(),
        fixture.factory.clone(),
        boot,
    );
    assert!(!manager.has_open_agents());
    let listed = manager.list().await.expect("list");
    assert!(listed.truncated);
    assert_eq!(listed.agents.len(), 64);
    assert!(listed.agents.iter().all(|row| !row.resident));
    let oldest = manager
        .lookup("00000000000000000000000000000001")
        .expect("disk id");
    assert!(!oldest.resident);
    assert_eq!(
        manager.lookup("../other").expect_err("escape"),
        SubagentError::NotFound
    );
    assert_eq!(
        manager
            .lookup("b1000000000000000000000000000001")
            .expect_err("other parent"),
        SubagentError::NotFound
    );
    assert_eq!(
        manager.lookup(pending_id()).expect("pending").status,
        SubagentStatus::Interrupted
    );
    assert!(!manager.lookup(pending_id()).unwrap().reloadable);
    assert_eq!(
        manager
            .lookup("a1000000000000000000000000000008")
            .unwrap()
            .status,
        SubagentStatus::Interrupted
    );
    assert!(
        !manager
            .lookup("a1000000000000000000000000000008")
            .unwrap()
            .reloadable
    );
    let good_snap = manager.lookup("a1000000000000000000000000000001").unwrap();
    assert!(good_snap.reloadable);
    assert!(!good_snap.resident);
    assert_eq!(
        good_snap.session_path.as_deref(),
        Some(child_path_display(&child_path).as_str())
    );
    assert_failure(
        &manager,
        "a1000000000000000000000000000003",
        "ephemeral_config",
    )
    .await;
    assert_failure(
        &manager,
        "a1000000000000000000000000000004",
        "config_changed",
    )
    .await;
    assert_failure(
        &manager,
        "a1000000000000000000000000000005",
        "source_missing",
    )
    .await;
    assert_failure(
        &manager,
        "a1000000000000000000000000000006",
        "credential_missing",
    )
    .await;
    let cancelled_send = manager
        .send_message(
            "a1000000000000000000000000000009",
            "no".into(),
            SubagentDelivery::Steer,
            &CancellationToken::new(),
        )
        .await
        .expect_err("cancelled");
    assert_eq!(cancelled_send, SubagentError::NotResumable);
    let wait = manager
        .wait(0, &CancellationToken::new())
        .await
        .expect("wait");
    assert!(wait.updated.is_empty());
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
    let calls_after_precheck = resolver.calls.load(Ordering::SeqCst);
    assert!(calls_after_precheck >= 2, "{calls_after_precheck}");
    fixture.counting.set_accept_edits(true);
    let jsonl_before = jsonl_count(&fixture.store_dir);
    let submission = manager
        .send_message(
            "a1000000000000000000000000000001",
            "use saved config".into(),
            SubagentDelivery::Steer,
            &CancellationToken::new(),
        )
        .await
        .expect("reload saved config");
    assert!(!submission.is_empty());
    assert_eq!(fixture.factory.create_count(), creates);
    assert_eq!(jsonl_count(&fixture.store_dir), jsonl_before);
    let boots = fixture.seen_models.lock().expect("models").clone();
    assert!(
        boots.iter().any(|line| line.contains("saved-model")),
        "{boots:?}"
    );
    assert_eq!(fixture.counting.bypass_sets(), bypass_before);
    assert_eq!(fixture.counting.accept_sets(), accept_before + 1);
    assert!(fixture.counting.accept_edits());
    assert!(!fixture.counting.bypass());
    manager
        .send_message(
            "a100000000000000000000000000000b",
            "rotated env credential".into(),
            SubagentDelivery::Steer,
            &CancellationToken::new(),
        )
        .await
        .expect("env name matches after value rotation");
    assert_eq!(fixture.counting.bypass_sets(), bypass_before);
    let calls_before_flip = resolver.calls.load(Ordering::SeqCst);
    resolver.fail.store(true, Ordering::SeqCst);
    let open_taints = fixture
        .handle
        .open_checkpoint_taints()
        .unwrap_or_default()
        .len();
    let flipped = manager
        .send_message(
            "a1000000000000000000000000000002",
            "resolve again".into(),
            SubagentDelivery::Steer,
            &CancellationToken::new(),
        )
        .await
        .expect_err("second resolve");
    assert_eq!(flipped, SubagentError::NotResumable);
    assert!(resolver.calls.load(Ordering::SeqCst) > calls_before_flip);
    assert_eq!(
        fixture
            .handle
            .open_checkpoint_taints()
            .unwrap_or_default()
            .len(),
        open_taints
    );
    assert!(
        manager
            .lookup("a1000000000000000000000000000001")
            .unwrap()
            .resident
    );
    assert_eq!(
        manager
            .lookup("a1000000000000000000000000000002")
            .unwrap()
            .reload_failure
            .as_deref(),
        Some("config_changed")
    );
    fixture.release_turn.notify_waiters();
}

fn pending_id() -> &'static str {
    "a1000000000000000000000000000007"
}

fn child_path_display(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

async fn assert_failure(manager: &SubagentManager, id: &str, reason: &str) {
    let snap = manager.lookup(id).expect("id");
    assert!(!snap.reloadable, "{id}");
    assert_eq!(snap.reload_failure.as_deref(), Some(reason), "{id}");
    let error = manager
        .send_message(
            id,
            "no".into(),
            SubagentDelivery::Steer,
            &CancellationToken::new(),
        )
        .await
        .expect_err("not resumable");
    assert_eq!(error, SubagentError::NotResumable);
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

fn sample_record(
    parent_id: &str,
    id: &str,
    spec: PersistedChildConfig,
    status: SubagentStatus,
    reloadable: bool,
    session_path: Option<String>,
    stamp: &str,
) -> SubagentRecord {
    SubagentRecord {
        history_only: false,
        version: 1,
        parent_session_id: parent_id.into(),
        depth: 1,
        created_at: stamp.into(),
        updated_at: stamp.into(),
        resident: true,
        reloadable,
        creation_config: spec,
        reload_failure: None,
        snapshot: SubagentSnapshot {
            agent_id: id.into(),
            submission_id: None,
            status,
            resident: true,
            reloadable,
            message: None,
            result_truncated: false,
            session_path,
            reload_failure: None,
            task_line: None,
            activity_name: None,
            activity_summary: None,
            segment_started_at: None,
            follow_up: None,
        },
    }
}

fn write_meta(dir: &Path, record: &SubagentRecord) {
    let bytes = serde_json::to_vec(record).unwrap();
    std::fs::write(
        dir.join(format!("{}.meta.json", record.snapshot.agent_id)),
        bytes,
    )
    .unwrap();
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

async fn spawn_ok(manager: &SubagentManager, text: &str) -> String {
    manager
        .spawn(text.into(), &CancellationToken::new())
        .await
        .unwrap_or_else(|err| panic!("spawn {text}: {err:?}"))
        .agent_id
}

async fn wait_status(manager: &SubagentManager, id: &str, want: SubagentStatus) {
    let manager = manager.clone();
    let watched = id.to_string();
    timeout(Duration::from_secs(5), async move {
        loop {
            if manager
                .lookup(&watched)
                .ok()
                .is_some_and(|snap| snap.status == want)
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("status {want:?} for {id}"));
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
    wait_status(&manager, &oldest, SubagentStatus::Completed).await;
    *fixture.next_shutdown_hold.lock().expect("hold") = None;
    let peer_started = Arc::new(Notify::new());
    let peer_release = Arc::new(Notify::new());
    let mut peers = Vec::new();
    for index in 0..3 {
        *fixture.next_shutdown_hold.lock().expect("peer hold") = Some(ShutdownTestHold {
            started: peer_started.clone(),
            release: peer_release.clone(),
            fail_with: None,
        });
        let id = spawn_ok(&manager, &format!("peer-{index}")).await;
        wait_status(&manager, &id, SubagentStatus::Completed).await;
        peers.push(id);
    }
    let reached = Arc::new(Notify::new());
    let accept_release = Arc::new(Notify::new());
    let sent = Arc::new(Notify::new());
    struct ReleaseHeldChildren(Vec<Arc<Notify>>);
    impl Drop for ReleaseHeldChildren {
        fn drop(&mut self) {
            for release in &self.0 {
                release.notify_one();
            }
        }
    }
    let _release_on_failure = ReleaseHeldChildren(vec![
        release.clone(),
        peer_release.clone(),
        accept_release.clone(),
        fixture.release_turn.clone(),
    ]);
    manager.set_resident_accept_send_hold(
        &oldest,
        Some(shell::SubagentAcceptSendHold {
            after_sent: None,
            reached: Arc::clone(&reached),
            release: Arc::clone(&accept_release),
            sent: Arc::clone(&sent),
        }),
    );
    let send_manager = manager.clone();
    let send_id = oldest.clone();
    let send_task = tokio::spawn(async move {
        send_manager
            .send_message(
                &send_id,
                "keep-this".into(),
                SubagentDelivery::Queue,
                &CancellationToken::new(),
            )
            .await
    });
    timeout(Duration::from_secs(3), reached.notified())
        .await
        .expect("accept held");
    let spawn_manager = manager.clone();
    let fifth = tokio::spawn(async move {
        spawn_manager
            .spawn("fifth".into(), &CancellationToken::new())
            .await
    });
    let mut shutdown_started = std::pin::pin!(started.notified());
    timeout(Duration::from_secs(3), async {
        tokio::select! {
            _ = &mut shutdown_started => panic!("busy agent was shut down while its accept was in flight"),
            _ = peer_started.notified() => {}
        }
    }).await.expect("an actual idle sibling shutdown starts while oldest accept is held");
    assert!(manager.lookup(&oldest).unwrap().resident);
    peer_release.notify_one();
    accept_release.notify_one();
    let submission = timeout(Duration::from_secs(3), send_task)
        .await
        .expect("send join")
        .expect("task")
        .expect("accepted");
    assert!(!submission.is_empty());
    let created = timeout(Duration::from_secs(3), fifth)
        .await
        .expect("fifth")
        .expect("join")
        .expect("evicted an idle sibling");
    assert_ne!(created.agent_id, oldest);
    let oldest_snap = manager.lookup(&oldest).expect("oldest");
    assert!(oldest_snap.resident);
    assert_eq!(
        peers
            .iter()
            .filter(|id| !manager.lookup(id).expect("peer").resident)
            .count(),
        1
    );
    let path = oldest_snap.session_path.expect("path");
    wait_until(|| {
        std::fs::read_to_string(&path)
            .unwrap_or_default()
            .contains("keep-this")
    })
    .await;
    assert!(!fixture.observed.lock().expect("obs")[0].probe.exited());
    fixture.release_turn.notify_waiters();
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
    wait_status(&manager, &oldest, SubagentStatus::Completed).await;
    *fixture.next_shutdown_hold.lock().expect("hold") = None;
    for index in 0..3 {
        let id = spawn_ok(&manager, &format!("peer-{index}")).await;
        wait_status(&manager, &id, SubagentStatus::Completed).await;
    }
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let worker = manager.clone();
    let task = tokio::spawn(async move { worker.spawn("fifth".into(), &task_cancel).await });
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
    assert!(manager.lookup(&oldest).expect("tracked").resident);
    release.notify_waiters();
    wait_until(|| {
        manager
            .lookup(&oldest)
            .ok()
            .is_some_and(|snap| !snap.resident)
    })
    .await;
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_disk_only_reloadable_record_accepts_send() {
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
    let target_id = "a2000000000000000000000000000001";
    let target = sample_record(
        &parent_id,
        target_id,
        spec_with(&spec, &source, "rev-saved", "saved-model", vec![]),
        SubagentStatus::Completed,
        true,
        Some(child_path.to_string_lossy().into_owned()),
        "2020-01-01T00:00:00.000Z",
    );
    write_meta(&fixture.store_dir, &target);
    for index in 1..=64 {
        let mut filler = target.clone();
        filler.snapshot.agent_id = format!("{index:032x}");
        filler.reloadable = false;
        filler.snapshot.reloadable = false;
        filler.resident = false;
        filler.snapshot.resident = false;
        filler.updated_at = format!("2024-06-01T00:00:{index:02}.000Z");
        filler.created_at = filler.updated_at.clone();
        write_meta(&fixture.store_dir, &filler);
    }
    let boot = SubagentBoot::load(fixture.handle.session_path(), resolver.as_ref())
        .await
        .expect("boot");
    let manager = SubagentManager::new(
        SubagentParent::from_session(
            &fixture.handle,
            resolver.clone() as Arc<dyn ChildConfigResolver>,
        )
        .unwrap(),
        fixture.factory.clone(),
        boot,
    );
    let listed = manager.list().await.expect("list");
    assert!(listed.truncated);
    let target_pos = listed
        .agents
        .iter()
        .position(|row| row.agent_id == target_id)
        .expect("reloadable row stays ahead of newer tombstones");
    assert!(listed.agents[target_pos].reloadable);
    assert!(listed.agents[..target_pos]
        .iter()
        .all(|row| row.reloadable || row.resident));
    assert!(listed.agents[target_pos + 1..]
        .iter()
        .all(|row| !row.reloadable));
    let disk = manager.lookup(target_id).expect("disk record");
    assert!(!disk.resident);
    assert!(disk.reloadable);
    let submission = manager
        .send_message(
            target_id,
            "from disk".into(),
            SubagentDelivery::Steer,
            &CancellationToken::new(),
        )
        .await
        .expect("reload from disk");
    assert!(!submission.is_empty());
    let loaded = manager.lookup(target_id).expect("resident");
    assert!(loaded.resident);
    let listed = manager.list().await.expect("resident first");
    assert_eq!(listed.agents[0].agent_id, target_id);
    assert!(listed.agents[0].resident);
    fixture.release_turn.notify_waiters();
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

use std::os::unix::fs::PermissionsExt;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_all_busy_accepts_return_capacity_and_recover_after_release() {
    let scripts = (0..5)
        .map(|_| vec![completed("seed"), completed("follow-up")])
        .collect();
    let fixture = ParentFixture::boot_with_scripts(1, scripts).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let mut ids = Vec::new();
    let mut holds = Vec::new();
    let mut sends = Vec::new();
    struct ReleaseAccepts(Vec<Arc<Notify>>);
    impl Drop for ReleaseAccepts {
        fn drop(&mut self) {
            for release in &self.0 {
                release.notify_one();
            }
        }
    }
    let mut release_on_failure = ReleaseAccepts(vec![fixture.release_turn.clone()]);
    for index in 0..4 {
        let id = spawn_ok(&manager, &format!("seed-{index}")).await;
        wait_status(&manager, &id, SubagentStatus::Completed).await;
        let hold = shell::SubagentAcceptSendHold {
            after_sent: None,
            reached: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
            sent: Arc::new(Notify::new()),
        };
        manager.set_resident_accept_send_hold(&id, Some(hold.clone()));
        release_on_failure.0.push(hold.release.clone());
        let send_manager = manager.clone();
        let send_id = id.clone();
        sends.push(tokio::spawn(async move {
            send_manager
                .send_message(
                    &send_id,
                    "actual held accept".into(),
                    SubagentDelivery::Queue,
                    &CancellationToken::new(),
                )
                .await
        }));
        timeout(Duration::from_secs(3), hold.reached.notified())
            .await
            .expect("actual child accept holds its operation mutex");
        ids.push(id);
        holds.push(hold);
    }
    let full = timeout(
        Duration::from_secs(3),
        manager.spawn("all busy".into(), &CancellationToken::new()),
    )
    .await
    .expect("busy candidate locks must not create an unbounded wait");
    assert_eq!(full.unwrap_err(), SubagentError::CapacityExceeded);
    assert_eq!(fixture.factory.create_count(), 4);
    assert!(ids.iter().all(|id| manager.lookup(id).unwrap().resident));
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert_eq!(
        manager
            .spawn("cancelled admission".into(), &cancelled)
            .await
            .unwrap_err(),
        SubagentError::Cancelled
    );
    for hold in &holds {
        hold.release.notify_one();
    }
    let mut landed = Vec::new();
    for task in sends {
        let submission = timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!submission.is_empty());
        landed.push(submission);
    }
    for (id, submission) in ids.iter().zip(&landed) {
        timeout(Duration::from_secs(3), async {
            loop {
                let row = manager.lookup(id).unwrap();
                if row.status == SubagentStatus::Completed
                    && row.submission_id.as_deref() == Some(submission.as_str())
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the actual newly accepted segment completed");
    }
    let replacement = timeout(
        Duration::from_secs(3),
        manager.spawn(
            "after real accept release".into(),
            &CancellationToken::new(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!ids.contains(&replacement.agent_id));
    assert_eq!(
        ids.iter()
            .filter(|id| !manager.lookup(id).unwrap().resident)
            .count(),
        1
    );
    manager.shutdown().await.unwrap();
    fixture.release_turn.notify_one();
}
