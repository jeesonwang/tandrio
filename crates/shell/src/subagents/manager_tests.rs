use std::sync::atomic::AtomicUsize;

use super::*;
use crate::subagents::PersistedChildConfig;
use crate::{AgentHost, SessionWiring};
use agent::AgentDefinition;
use chat::ChatStateHandle;
use protocol::{ApiBackend, ProviderScope};
use sampler::scripted_handle;
use tools::AtomicPermission;

struct UnusedResolver;

#[async_trait]
impl ChildConfigResolver for UnusedResolver {
    async fn resolve(
        &self,
        _saved: &PersistedChildConfig,
    ) -> Result<ChildSessionConfig, ReloadConfigError> {
        Err(ReloadConfigError::EphemeralConfig)
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    handle: SessionHandle,
    manager: SubagentManager,
    view: Arc<ChildView>,
}

impl Fixture {
    async fn new() -> Self {
        Self::with_script(Vec::new()).await
    }

    async fn with_script(responses: Vec<sampler::ScriptedResponse>) -> Self {
        Self::with_script_and_subagents(responses, false).await
    }

    async fn with_script_and_subagents(
        responses: Vec<sampler::ScriptedResponse>,
        subagents: bool,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("parent.jsonl"), "sys".into())
            .await
            .unwrap();
        let (sampler, _) = scripted_handle(responses);
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            chat,
            Arc::new(AtomicPermission::deny_by_default()),
            SessionWiring::new(ProviderScope::new(
                ApiBackend::ChatCompletions,
                "test",
                "test",
            ))
            .with_file_op_lock(FileOpLock::new())
            .with_subagents(subagents),
        );
        let parent = SubagentParent::from_session(&handle, Arc::new(UnusedResolver)).unwrap();
        let store = SubagentStore::open(handle.session_path()).unwrap();
        let factory = ChildSessionFactory::new(
            handle.permission(),
            handle.file_op_lock().unwrap(),
            store.directory().to_path_buf(),
        );
        let manager = SubagentManager::new(parent, factory, SubagentBoot::empty(store));
        let view = Arc::new(ChildView::new(Arc::clone(&handle.hub().admission)));
        Self {
            _dir: dir,
            handle,
            manager,
            view,
        }
    }

    async fn stop(self) {
        self.handle.shutdown().await.unwrap();
        self.handle.shutdown_history().await.unwrap();
    }
}

async fn recv_subagent_update(
    events: &mut crate::session::SessionEventReceiver,
    agent_id: &str,
    task_line: Option<&str>,
    follow_up: Option<SubagentDelivery>,
) -> SubagentSnapshot {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match events.recv().await {
                Some(SessionEvent::SubagentUpdated { snapshot })
                    if snapshot.agent_id == agent_id
                        && snapshot.task_line.as_deref() == task_line
                        && snapshot.follow_up == follow_up =>
                {
                    return snapshot;
                }
                Some(_) => {}
                None => panic!("event channel closed"),
            }
        }
    })
    .await
    .expect("subagent update")
}

#[tokio::test]
async fn replayed_start_does_not_resurrect_an_actor_finished_turn() {
    let fixture = Fixture::new().await;
    // B has finished in the actor, but its parent notice is still pending.
    fixture
        .view
        .set_live(SubagentStatus::Running, Some("b".into()));
    fixture
        .view
        .admission
        .set_queue(None, None, false, false, None);
    let mut partial = "old partial output".to_string();
    apply_child_event(
        &fixture.manager.shared,
        "aa",
        &fixture.view,
        &mut partial,
        &mut NoticedPrompts::default(),
        SessionEvent::PromptStarted {
            prompt_id: "a".into(),
            text: "old task".into(),
            skill_name: None,
        },
        None,
    )
    .await;

    let actor_id = fixture.view.admission.running_prompt_id();
    let published_id = fixture.view.live_submission.lock().unwrap().clone();
    fixture.stop().await;
    assert_eq!(
        actor_id, None,
        "event replay must not write actor admission"
    );
    assert_eq!(published_id.as_deref(), Some("b"));
    assert!(partial.is_empty());
}

#[tokio::test]
async fn terminal_notice_does_not_clear_actor_admission() {
    let fixture = Fixture::new().await;
    let key = crate::session::TurnKey {
        prompt_id: "a".into(),
        generation: 1,
    };
    fixture
        .view
        .admission
        .set_queue(Some("a".into()), Some(key.clone()), false, false, None);
    fixture
        .view
        .set_live(SubagentStatus::Running, Some("a".into()));
    settle_segment_status(
        &fixture.manager.shared,
        &fixture.view,
        "aa",
        "a",
        SubagentNoticeStatus::Completed,
        None,
        SettlementFunding {
            workspace: None,
            source: None,
        },
    );

    let actor_key = fixture.view.admission.running_key();
    let status = *fixture.view.live_status.lock().unwrap();
    fixture.stop().await;
    assert_eq!(
        actor_key,
        Some(key),
        "only the actor may clear its turn key"
    );
    assert_eq!(status, Some(SubagentStatus::Completed));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_publication_waits_for_snapshot_readers() {
    let fixture = Fixture::new().await;
    fixture
        .view
        .set_live(SubagentStatus::Running, Some("a".into()));
    let shared = Arc::clone(&fixture.manager.shared);
    let view = Arc::clone(&fixture.view);
    let changed_during_read = {
        let state = shared.state.lock().unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let thread_shared = Arc::clone(&shared);
        let terminal = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            settle_segment_status(
                &thread_shared,
                &view,
                "aa",
                "a",
                SubagentNoticeStatus::Completed,
                None,
                SettlementFunding {
                    workspace: None,
                    source: None,
                },
            );
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        // lookup/list hold this state lock while reading the live id and status.
        let deadline = Instant::now() + Duration::from_millis(200);
        let mut changed_during_read = false;
        while Instant::now() < deadline {
            if *fixture.view.live_status.lock().unwrap() != Some(SubagentStatus::Running) {
                changed_during_read = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(state);
        terminal.join().unwrap();
        changed_during_read
    };
    let status = *fixture.view.live_status.lock().unwrap();
    fixture.stop().await;

    assert!(
        !changed_during_read,
        "live state changed halfway through a snapshot read"
    );
    assert_eq!(status, Some(SubagentStatus::Completed));
}

async fn install_resident(fixture: &Fixture, id: &str, submission: &str) {
    let spec = fixture
        .manager
        .shared
        .parent
        .snapshot()
        .await
        .expect("parent snapshot")
        .reload_spec;
    let now = utc_now();
    let record = SubagentRecord {
        history_only: false,
        version: 1,
        parent_session_id: fixture.manager.shared.parent.session_id.clone(),
        depth: 1,
        created_at: now.clone(),
        updated_at: now,
        resident: true,
        reloadable: true,
        creation_config: spec,
        reload_failure: None,
        snapshot: SubagentSnapshot {
            agent_id: id.to_string(),
            submission_id: Some(submission.to_string()),
            status: SubagentStatus::Running,
            resident: true,
            reloadable: true,
            message: None,
            result_truncated: false,
            session_path: None,
            reload_failure: None,
            task_line: None,
            activity_name: None,
            activity_summary: None,
            segment_started_at: None,
            follow_up: None,
        },
    };
    fixture
        .manager
        .shared
        .store
        .write_record(&record)
        .expect("record");
    let (cmd, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = fixture.manager.shared.state.lock().unwrap();
    state.resident = 1;
    state.records.insert(id.to_string(), record.into());
    state.runtimes.insert(
        id.to_string(),
        Resident {
            handle: None,
            events: None,
            events_stop: CancellationToken::new(),
            cmd,
            view: Arc::clone(&fixture.view),
            stop_rx: None,
            stop_tx: None,
            stop_failed: None,
            discard_record: false,
        },
    );
    state.stopping.insert(id.to_string());
}

#[tokio::test]
async fn stop_keeps_the_submission_id_of_a_turn_already_queued() {
    let fixture = Fixture::new().await;
    install_resident(&fixture, "aa", "old").await;
    fixture
        .view
        .set_live(SubagentStatus::Running, Some("old".into()));
    write_child_status(
        &fixture.manager.shared,
        &fixture.view,
        "aa",
        SubagentStatus::Running,
        Some("new".into()),
        None,
    );
    let listed = fixture.manager.list().await.expect("list");
    let looked = fixture.manager.lookup("aa").expect("lookup");
    assert_eq!(listed.agents[0].status, SubagentStatus::Running);
    assert_eq!(listed.agents[0].submission_id.as_deref(), Some("new"));
    assert_eq!(looked.status, SubagentStatus::Running);
    assert_eq!(looked.submission_id.as_deref(), Some("new"));

    fixture
        .view
        .admission
        .set_queue(Some("new".into()), None, false, false, None);
    settle_segment_status(
        &fixture.manager.shared,
        &fixture.view,
        "aa",
        "new",
        SubagentNoticeStatus::Completed,
        None,
        SettlementFunding {
            workspace: None,
            source: None,
        },
    );
    fixture
        .manager
        .shared
        .state
        .lock()
        .unwrap()
        .runtimes
        .remove("aa");
    let listed = fixture.manager.list().await.expect("list");
    let looked = fixture.manager.lookup("aa").expect("lookup");
    fixture.stop().await;

    assert_eq!(listed.agents[0].status, SubagentStatus::Completed);
    assert_eq!(listed.agents[0].submission_id.as_deref(), Some("new"));
    assert_eq!(looked.status, SubagentStatus::Completed);
    assert_eq!(looked.submission_id.as_deref(), Some("new"));
}

#[tokio::test]
async fn shutdown_retries_a_rejected_terminal_notice() {
    let fixture = Fixture::new().await;
    fixture
        .handle
        .hub()
        .notice_failures
        .store(1, Ordering::SeqCst);
    fixture.manager.shared.lifetime.cancel();
    fixture
        .view
        .set_live(SubagentStatus::Running, Some("seg".into()));
    let mut partial = String::new();
    tokio::time::timeout(
        Duration::from_secs(2),
        apply_child_event(
            &fixture.manager.shared,
            "aa",
            &fixture.view,
            &mut partial,
            &mut NoticedPrompts::default(),
            SessionEvent::TurnEnded {
                prompt_id: "seg".into(),
                outcome: TurnOutcome::Completed {
                    final_text: "done".into(),
                },
            },
            None,
        ),
    )
    .await
    .expect("notice publish stopped retrying after shutdown");
    let items = fixture.handle.items().await.expect("items");
    let found = items.iter().any(|item| {
        matches!(
            item,
            protocol::ConversationItem::SubagentNotice(notice)
                if notice.agent_id == "aa" && notice.submission_id == "seg"
        )
    });
    fixture.stop().await;
    assert!(found, "terminal notice was dropped after shutdown");
}

#[tokio::test]
async fn cancelled_reload_retries_a_rejected_notice_before_the_tombstone() {
    let fixture = Fixture::new().await;
    let spec = fixture
        .manager
        .shared
        .parent
        .snapshot()
        .await
        .expect("snapshot")
        .reload_spec;
    let now = utc_now();
    let record = SubagentRecord {
        history_only: false,
        version: 1,
        parent_session_id: fixture.manager.shared.parent.session_id.clone(),
        depth: 1,
        created_at: now.clone(),
        updated_at: now,
        resident: false,
        reloadable: true,
        creation_config: spec,
        reload_failure: None,
        snapshot: SubagentSnapshot {
            agent_id: "aa".into(),
            submission_id: None,
            status: SubagentStatus::Completed,
            resident: false,
            reloadable: true,
            message: None,
            result_truncated: false,
            session_path: None,
            reload_failure: None,
            task_line: None,
            activity_name: None,
            activity_summary: None,
            segment_started_at: None,
            follow_up: None,
        },
    };
    fixture
        .manager
        .shared
        .store
        .write_record(&record)
        .expect("record");
    fixture
        .manager
        .shared
        .state
        .lock()
        .unwrap()
        .records
        .insert("aa".into(), record.into());
    fixture
        .handle
        .hub()
        .notice_failures
        .store(1, Ordering::SeqCst);
    let persisted = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    fixture
        .manager
        .shared
        .parent
        .set_notice_publish_hold(Some(NoticePublishHold {
            persisted: Arc::clone(&persisted),
            release: Arc::clone(&release),
        }));
    let shared = Arc::clone(&fixture.manager.shared);
    let task = tokio::spawn(async move {
        let attempt = Attempt {
            reply: None,
            shared,
            guard: None,
            agent_id: Some("aa".into()),
            handle: None,
            slot: None,
            drain: None,
            events_stop: None,
            commit_gate: None,
            child_view: None,
            child_cmd: None,
            pinned: false,
            checkpoint_id: None,
            accepted: true,
            accepted_submission: Some("seg".into()),
            reload_notice_workspace: None,
            config: None,
            preserve_record: true,
            committed: false,
            reload_path: None,
        };
        attempt.record_cancelled_reload().await;
    });
    tokio::time::timeout(Duration::from_secs(2), persisted.notified())
        .await
        .expect("durable notice");
    let during = fixture.manager.lookup("aa").expect("row during publish");
    assert_ne!(
        during.status,
        SubagentStatus::Cancelled,
        "tombstone was written before the notice was durable"
    );
    release.notify_waiters();
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("reload cancel finished")
        .expect("join");
    let snapshot = fixture.manager.lookup("aa").expect("tombstone");
    assert_eq!(snapshot.status, SubagentStatus::Cancelled);
    assert!(!snapshot.reloadable);
    let items = fixture.handle.items().await.expect("items");
    let found = items.iter().any(|item| {
        matches!(
            item,
            protocol::ConversationItem::SubagentNotice(notice)
                if notice.agent_id == "aa"
                    && notice.submission_id == "seg"
                    && notice.message == CANCELLED_BODY
        )
    });
    fixture.stop().await;
    assert!(found, "cancelled reload dropped its notice");
}

#[tokio::test]
async fn unload_publishes_the_unresident_snapshot() {
    let fixture = Fixture::new().await;
    install_resident(&fixture, "aa", "seg").await;
    let mut events = fixture.handle.subscribe().expect("events");
    untrack(&fixture.manager.shared, "aa");
    let snapshot = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match events.recv().await {
                Some(SessionEvent::SubagentUpdated { snapshot }) if snapshot.agent_id == "aa" => {
                    break snapshot;
                }
                Some(_) => {}
                None => panic!("event channel closed"),
            }
        }
    })
    .await
    .expect("unload event");
    assert!(!snapshot.resident);
    assert_eq!(snapshot.status, SubagentStatus::Interrupted);
    let looked = fixture.manager.lookup("aa").expect("lookup");
    fixture.stop().await;
    assert!(!looked.resident);
    assert_eq!(looked.status, SubagentStatus::Interrupted);
}

#[tokio::test]
async fn internal_shutdown_does_not_make_a_running_turn_reloadable() {
    let fixture = Fixture::new().await;
    install_resident(&fixture, "aa", "seg").await;
    fixture
        .view
        .set_live(SubagentStatus::Running, Some("seg".into()));
    let mut partial = String::new();
    apply_child_event(
        &fixture.manager.shared,
        "aa",
        &fixture.view,
        &mut partial,
        &mut NoticedPrompts::default(),
        SessionEvent::TurnEnded {
            prompt_id: "seg".into(),
            outcome: TurnOutcome::Error {
                message: "session shut down".into(),
            },
        },
        None,
    )
    .await;
    let during = fixture.manager.lookup("aa").expect("stopped turn");
    assert_eq!(during.status, SubagentStatus::Interrupted);
    assert!(during.resident);
    assert!(!during.reloadable);
    untrack(&fixture.manager.shared, "aa");
    let after = fixture.manager.lookup("aa").expect("tombstone");
    let items = fixture.handle.items().await.expect("items");
    let noticed = items.iter().any(|item| {
        matches!(item, protocol::ConversationItem::SubagentNotice(notice) if notice.agent_id == "aa")
    });
    fixture.stop().await;
    assert_eq!(after.status, SubagentStatus::Interrupted);
    assert!(!after.resident);
    assert!(!after.reloadable);
    assert!(!noticed, "an internal stop published a reloadable failure");
}

#[tokio::test]
async fn terminal_summary_follows_the_current_segment() {
    let fixture = Fixture::new().await;
    install_resident(&fixture, "aa", "seg").await;
    fixture
        .view
        .admission
        .set_queue(Some("seg".into()), None, false, false, None);
    fixture
        .view
        .set_live(SubagentStatus::Running, Some("seg".into()));
    settle_segment_status(
        &fixture.manager.shared,
        &fixture.view,
        "aa",
        "seg",
        SubagentNoticeStatus::Completed,
        Some(("finished segment".into(), false)),
        SettlementFunding {
            workspace: None,
            source: None,
        },
    );
    let current = fixture.manager.lookup("aa").expect("current");
    assert_eq!(current.message.as_deref(), Some("finished segment"));
    assert!(!current.result_truncated);

    fixture
        .view
        .admission
        .set_queue(Some("next".into()), None, false, false, None);
    fixture
        .view
        .set_live(SubagentStatus::Running, Some("next".into()));
    settle_segment_status(
        &fixture.manager.shared,
        &fixture.view,
        "aa",
        "seg",
        SubagentNoticeStatus::Failed,
        Some(("stale failure".into(), true)),
        SettlementFunding {
            workspace: None,
            source: None,
        },
    );
    let kept = fixture.manager.lookup("aa").expect("newer segment");
    fixture.stop().await;
    assert_eq!(kept.submission_id.as_deref(), Some("next"));
    assert_eq!(kept.status, SubagentStatus::Running);
    assert_eq!(kept.message.as_deref(), Some("finished segment"));
    assert!(!kept.result_truncated);
}

#[tokio::test]
async fn failed_session_load_does_not_spawn_a_sampler() {
    let fixture = Fixture::new().await;
    let config = fixture
        .manager
        .shared
        .parent
        .snapshot()
        .await
        .expect("snapshot");
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_factory = Arc::clone(&calls);
    let factory = fixture
        .manager
        .shared
        .factory
        .clone()
        .with_sampler_factory(move |_| {
            calls_for_factory.fetch_add(1, Ordering::SeqCst);
            scripted_handle(Vec::new()).0
        });
    let missing = fixture._dir.path().join("missing.jsonl");
    let error = factory.reload(config, missing).await.expect_err("load");
    fixture.stop().await;
    assert_eq!(calls.load(Ordering::SeqCst), 0, "sampler spawned: {error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_does_not_mix_an_unloaded_record_with_a_reloaded_view() {
    assert_reload_snapshot(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshots_do_not_mix_an_unloaded_record_with_a_reloaded_view() {
    assert_reload_snapshot(true).await;
}

async fn assert_reload_snapshot(read_snapshots: bool) {
    let fixture = Fixture::new().await;
    install_resident(&fixture, "aa", "old").await;
    {
        let mut state = fixture.manager.shared.state.lock().unwrap();
        state.runtimes.remove("aa");
        state.stopping.remove("aa");
        state.resident = 0;
        let record = &mut state.records.get_mut("aa").unwrap().record;
        record.resident = false;
        record.snapshot.resident = false;
        record.snapshot.status = SubagentStatus::Completed;
    }
    let gate = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    fixture.manager.set_spawn_test_gate(Some(gate.clone()));
    let read = {
        let manager = fixture.manager.clone();
        tokio::spawn(async move {
            if read_snapshots {
                let snapshot = manager.snapshots().await.unwrap().remove(0);
                SubagentListRow {
                    agent_id: snapshot.agent_id,
                    status: snapshot.status,
                    resident: snapshot.resident,
                    reloadable: snapshot.reloadable,
                    submission_id: snapshot.submission_id,
                }
            } else {
                manager.list().await.unwrap().agents.remove(0)
            }
        })
    };
    gate.entered.notified().await;
    // Reload commits a newer resident while list is outside the state lock.
    install_resident(&fixture, "aa", "new").await;
    fixture
        .view
        .set_live(SubagentStatus::Running, Some("new".into()));
    gate.release.notify_waiters();
    let row = read.await.unwrap();
    let current = fixture.manager.lookup("aa").unwrap();
    assert!(current.resident);
    fixture.manager.set_spawn_test_gate(None);
    fixture
        .manager
        .shared
        .state
        .lock()
        .unwrap()
        .runtimes
        .remove("aa");
    fixture.stop().await;
    assert_eq!(row.status, SubagentStatus::Running);
    assert_eq!(row.submission_id.as_deref(), Some("new"));
    assert!(
        row.resident,
        "list combined Running/new with the old resident=false record"
    );
}

#[tokio::test]
async fn pending_cache_protection_survives_pressure_and_cleanup_releases_the_slot() {
    let fixture = Fixture::new().await;
    let config = fixture.manager.shared.parent.snapshot().await.unwrap();
    let mut attempt = Attempt {
        reply: None,
        shared: Arc::clone(&fixture.manager.shared),
        guard: None,
        agent_id: None,
        handle: None,
        slot: None,
        drain: None,
        events_stop: None,
        commit_gate: None,
        child_view: None,
        child_cmd: None,
        pinned: false,
        checkpoint_id: None,
        accepted: false,
        accepted_submission: None,
        reload_notice_workspace: None,
        config: Some(config.clone()),
        preserve_record: false,
        committed: false,
        reload_path: None,
    };
    attempt.remember_pending(&config).expect("staged creation");
    let id = attempt.agent_id.clone().unwrap();
    {
        let mut state = fixture.manager.shared.state.lock().unwrap();
        let mut historical = state.records.get(&id).unwrap().record.clone();
        historical.snapshot.status = SubagentStatus::Completed;
        historical.reloadable = true;
        historical.snapshot.reloadable = true;
        historical.snapshot.session_path = Some("historical.jsonl".into());
        for index in 0..64 {
            let historical_id = format!("{index:032x}");
            historical.snapshot.agent_id = historical_id.clone();
            state
                .records
                .insert(historical_id, historical.clone().into());
        }
        trim_record_cache(&mut state);
        assert!(
            state.records.contains_key(&id),
            "cache pressure evicted the creation before its session path was recorded"
        );
        assert_eq!(state.records.len(), 64);
    }
    let (guard, _) = try_reserve(&fixture.manager.shared).expect("creation slot");
    attempt.guard = Some(guard);
    attempt.cleanup(false).await;
    {
        let state = fixture.manager.shared.state.lock().unwrap();
        assert!(state.loading.is_empty(), "failed creation stayed protected");
        assert_eq!(state.reserved, 0, "failed creation leaked its reservation");
        assert_eq!(state.resident, 0);
        assert!(!state.records.contains_key(&id));
        assert!(state.records.len() <= 64);
    }
    assert_eq!(
        fixture.manager.shared.store.read_record(&id).unwrap_err(),
        SubagentError::NotFound,
        "failed creation left metadata that boot would recover"
    );
    fixture.stop().await;
}

async fn install_live_resident(
    fixture: &Fixture,
    id: &str,
    submission: &str,
) -> tokio::sync::mpsc::UnboundedReceiver<SessionCommand> {
    let spec = fixture
        .manager
        .shared
        .parent
        .snapshot()
        .await
        .expect("parent snapshot")
        .reload_spec;
    let now = utc_now();
    let record = SubagentRecord {
        history_only: false,
        version: 1,
        parent_session_id: fixture.manager.shared.parent.session_id.clone(),
        depth: 1,
        created_at: now.clone(),
        updated_at: now,
        resident: true,
        reloadable: true,
        creation_config: spec,
        reload_failure: None,
        snapshot: SubagentSnapshot {
            agent_id: id.to_string(),
            submission_id: Some(submission.to_string()),
            status: SubagentStatus::Running,
            resident: true,
            reloadable: true,
            message: None,
            result_truncated: false,
            session_path: None,
            reload_failure: None,
            task_line: None,
            activity_name: None,
            activity_summary: None,
            segment_started_at: None,
            follow_up: None,
        },
    };
    fixture
        .manager
        .shared
        .store
        .write_record(&record)
        .expect("record");
    let (cmd, rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = fixture.manager.shared.state.lock().unwrap();
    state.resident = 1;
    state.records.insert(id.to_string(), record.into());
    state.runtimes.insert(
        id.to_string(),
        Resident {
            handle: None,
            events: None,
            events_stop: CancellationToken::new(),
            cmd,
            view: Arc::clone(&fixture.view),
            stop_rx: None,
            stop_tx: None,
            stop_failed: None,
            discard_record: false,
        },
    );
    rx
}

fn answer_child_prompts(
    shared: Arc<Shared>,
    view: Arc<ChildView>,
    mut commands: tokio::sync::mpsc::UnboundedReceiver<SessionCommand>,
    returns: Vec<&str>,
    early_start: Vec<&str>,
) -> tokio::task::JoinHandle<()> {
    let returns: Vec<String> = returns.into_iter().map(str::to_string).collect();
    let early_start: BTreeSet<String> = early_start.into_iter().map(str::to_string).collect();
    tokio::spawn(async move {
        let mut returns = returns.into_iter();
        while let Some(command) = commands.recv().await {
            if let SessionCommand::SubmitSubagentPrompt { accept, .. } = command {
                let returned = returns.next().expect("scripted accept id");
                if early_start.contains(&returned) {
                    apply_child_event(
                        &shared,
                        "aa",
                        &view,
                        &mut String::new(),
                        &mut NoticedPrompts::default(),
                        SessionEvent::PromptStarted {
                            prompt_id: returned.clone(),
                            text: String::new(),
                            skill_name: None,
                        },
                        None,
                    )
                    .await;
                }
                let _ = accept.send(Ok(returned));
            }
        }
    })
}

async fn push_child(fixture: &Fixture, id: &str, event: SessionEvent) {
    apply_child_event(
        &fixture.manager.shared,
        id,
        &fixture.view,
        &mut String::new(),
        &mut NoticedPrompts::default(),
        event,
        None,
    )
    .await;
}

fn assert_segment_stamp(stamp: &str) {
    chrono::DateTime::parse_from_rfc3339(stamp).unwrap_or_else(|_| panic!("segment stamp {stamp}"));
    assert!(stamp.ends_with('Z'), "{stamp}");
}

#[tokio::test]
async fn segment_display_tracks_the_accepted_task() {
    let old = r#"{
        "agent_id": "aa",
        "submission_id": "seg-1",
        "status": "running",
        "resident": true,
        "reloadable": true,
        "message": null,
        "result_truncated": false,
        "session_path": null,
        "reload_failure": null
    }"#;
    let old: SubagentSnapshot = serde_json::from_str(old).expect("old snapshot");
    assert_eq!(old.task_line, None);
    assert_eq!(old.activity_name, None);
    assert_eq!(old.activity_summary, None);
    assert_eq!(old.segment_started_at, None);
    assert_eq!(old.follow_up, None);

    let fixture = Fixture::new().await;
    fixture
        .manager
        .shared
        .parent
        .rewind
        .as_ref()
        .expect("parent rewind")
        .begin_prompt(1);
    let commands = install_live_resident(&fixture, "aa", "seg-1").await;
    let answers = answer_child_prompts(
        Arc::clone(&fixture.manager.shared),
        Arc::clone(&fixture.view),
        commands,
        vec![
            "seg-new",
            "seg-next",
            "seg-next",
            "seg-1",
            "seg-race",
            "seg-blank",
        ],
        vec!["seg-race"],
    );
    let cancel = CancellationToken::new();
    let mut events = fixture.handle.subscribe().expect("events");

    let accepted = tokio::time::timeout(
        Duration::from_secs(2),
        fixture.manager.send_message(
            "aa",
            "  Fix the login bug  \nthen the rest".into(),
            SubagentDelivery::Queue,
            &cancel,
        ),
    )
    .await
    .expect("first accept timed out")
    .expect("first accept");
    assert_eq!(accepted, "seg-new");
    let published = recv_subagent_update(
        &mut events,
        "aa",
        Some("Fix the login bug"),
        Some(SubagentDelivery::Queue),
    )
    .await;
    assert_eq!(published.task_line.as_deref(), Some("Fix the login bug"));
    assert_eq!(published.follow_up, Some(SubagentDelivery::Queue));
    let snap = fixture.manager.lookup("aa").expect("lookup");
    assert_eq!(snap.task_line.as_deref(), Some("Fix the login bug"));
    let started = snap.segment_started_at.clone().expect("segment start");
    assert_segment_stamp(&started);
    assert_eq!(snap.activity_name, None);
    assert_eq!(snap.activity_summary, None);
    assert_eq!(snap.follow_up, Some(SubagentDelivery::Queue));
    assert_eq!(snap.submission_id.as_deref(), Some("seg-1"));

    push_child(
        &fixture,
        "aa",
        SessionEvent::ToolStarted {
            call_id: "early".into(),
            name: "read_file".into(),
            summary: "src/auth.rs".into(),
            display: None,
        },
    )
    .await;
    let snap = fixture.manager.lookup("aa").expect("lookup");
    assert_eq!(
        snap.activity_name, None,
        "tools stay closed until the segment starts"
    );

    push_child(
        &fixture,
        "aa",
        SessionEvent::PromptStarted {
            prompt_id: "seg-new".into(),
            text: "  Fix the login bug  \nthen the rest".into(),
            skill_name: None,
        },
    )
    .await;
    push_child(
        &fixture,
        "aa",
        SessionEvent::TextDelta {
            text: "not in the parent snapshot".into(),
        },
    )
    .await;
    push_child(
        &fixture,
        "aa",
        SessionEvent::ReasoningDelta {
            text: "still not in the snapshot".into(),
        },
    )
    .await;
    push_child(&fixture, "aa", SessionEvent::Usage { used_tokens: 4 }).await;
    push_child(
        &fixture,
        "aa",
        SessionEvent::ToolStarted {
            call_id: "call-1".into(),
            name: "read_file".into(),
            summary: "src/auth.rs".into(),
            display: None,
        },
    )
    .await;
    let snap = fixture.manager.lookup("aa").expect("lookup");
    assert_eq!(snap.activity_name.as_deref(), Some("read_file"));
    assert_eq!(snap.activity_summary.as_deref(), Some("src/auth.rs"));
    assert_eq!(snap.task_line.as_deref(), Some("Fix the login bug"));
    assert_eq!(snap.segment_started_at.as_deref(), Some(started.as_str()));
    assert_eq!(snap.submission_id.as_deref(), Some("seg-1"));
    let disk = fixture
        .manager
        .shared
        .store
        .read_record("aa")
        .expect("disk record");
    assert_eq!(
        disk.snapshot.task_line.as_deref(),
        Some("Fix the login bug")
    );
    assert_eq!(
        disk.snapshot.segment_started_at.as_deref(),
        Some(started.as_str())
    );
    assert_eq!(disk.snapshot.activity_name, None);
    assert_eq!(disk.snapshot.activity_summary, None);
    assert_eq!(disk.snapshot.follow_up, None);

    tokio::time::sleep(Duration::from_millis(5)).await;
    let accepted = tokio::time::timeout(
        Duration::from_secs(2),
        fixture.manager.send_message(
            "aa",
            "Rewrite the session store\nand the row".into(),
            SubagentDelivery::Queue,
            &cancel,
        ),
    )
    .await
    .expect("next segment timed out")
    .expect("next segment");
    assert_eq!(accepted, "seg-next");
    let published = recv_subagent_update(
        &mut events,
        "aa",
        Some("Rewrite the session store"),
        Some(SubagentDelivery::Queue),
    )
    .await;
    assert_eq!(
        published.task_line.as_deref(),
        Some("Rewrite the session store")
    );
    assert_eq!(published.follow_up, Some(SubagentDelivery::Queue));
    let snap = fixture.manager.lookup("aa").expect("lookup");
    assert_eq!(snap.task_line.as_deref(), Some("Rewrite the session store"));
    let restarted = snap.segment_started_at.clone().expect("new segment start");
    assert_ne!(restarted, started);
    assert_segment_stamp(&restarted);
    assert_eq!(snap.activity_name, None);
    assert_eq!(snap.activity_summary, None);
    assert_eq!(snap.follow_up, Some(SubagentDelivery::Queue));
    assert_eq!(snap.submission_id.as_deref(), Some("seg-1"));
    push_child(
        &fixture,
        "aa",
        SessionEvent::ToolStarted {
            call_id: "closed".into(),
            name: "bash".into(),
            summary: "cargo test".into(),
            display: None,
        },
    )
    .await;
    let snap = fixture.manager.lookup("aa").expect("lookup");
    assert_eq!(snap.activity_name, None, "a new segment closes tools");

    let accepted = tokio::time::timeout(
        Duration::from_secs(2),
        fixture.manager.send_message(
            "aa",
            "nudge the same segment\nplease".into(),
            SubagentDelivery::Steer,
            &cancel,
        ),
    )
    .await
    .expect("merged steer timed out")
    .expect("merged steer");
    assert_eq!(accepted, "seg-next");
    let published = recv_subagent_update(
        &mut events,
        "aa",
        Some("Rewrite the session store"),
        Some(SubagentDelivery::Steer),
    )
    .await;
    assert_eq!(
        published.task_line.as_deref(),
        Some("Rewrite the session store")
    );
    assert_eq!(published.follow_up, Some(SubagentDelivery::Steer));
    let snap = fixture.manager.lookup("aa").expect("lookup");
    assert_eq!(snap.task_line.as_deref(), Some("Rewrite the session store"));
    assert_eq!(snap.segment_started_at.as_deref(), Some(restarted.as_str()));
    assert_eq!(snap.follow_up, Some(SubagentDelivery::Steer));
    assert_eq!(snap.activity_name, None);

    let accepted = tokio::time::timeout(
        Duration::from_secs(2),
        fixture.manager.send_message(
            "aa",
            "queue behind the running turn\ninstead".into(),
            SubagentDelivery::Queue,
            &cancel,
        ),
    )
    .await
    .expect("stale steer timed out")
    .expect("stale steer");
    assert_eq!(accepted, "seg-1");
    let snap = fixture.manager.lookup("aa").expect("lookup");
    assert_eq!(snap.task_line.as_deref(), Some("Rewrite the session store"));
    assert_eq!(snap.segment_started_at.as_deref(), Some(restarted.as_str()));
    assert_eq!(snap.follow_up, Some(SubagentDelivery::Steer));
    assert_eq!(snap.submission_id.as_deref(), Some("seg-1"));

    push_child(
        &fixture,
        "aa",
        SessionEvent::PromptStarted {
            prompt_id: "seg-1".into(),
            text: "must not replace the task line".into(),
            skill_name: None,
        },
    )
    .await;
    push_child(
        &fixture,
        "aa",
        SessionEvent::ToolStarted {
            call_id: "old-turn".into(),
            name: "bash".into(),
            summary: "cargo test".into(),
            display: None,
        },
    )
    .await;
    let snap = fixture.manager.lookup("aa").expect("lookup");
    assert_eq!(snap.task_line.as_deref(), Some("Rewrite the session store"));
    assert_eq!(snap.segment_started_at.as_deref(), Some(restarted.as_str()));
    assert_eq!(snap.follow_up, Some(SubagentDelivery::Steer));
    assert_eq!(
        snap.activity_name, None,
        "the running turn is not the shown segment"
    );

    push_child(
        &fixture,
        "aa",
        SessionEvent::PromptStarted {
            prompt_id: "seg-next".into(),
            text: "Rewrite the session store".into(),
            skill_name: None,
        },
    )
    .await;
    let snap = fixture.manager.lookup("aa").expect("lookup");
    assert_eq!(snap.activity_name, None);
    assert_eq!(snap.task_line.as_deref(), Some("Rewrite the session store"));
    push_child(
        &fixture,
        "aa",
        SessionEvent::ToolStarted {
            call_id: "call-2".into(),
            name: "read_file".into(),
            summary: "src/auth.rs".into(),
            display: None,
        },
    )
    .await;
    let snap = fixture.manager.lookup("aa").expect("lookup");
    assert_eq!(snap.activity_name.as_deref(), Some("read_file"));
    assert_eq!(snap.activity_summary.as_deref(), Some("src/auth.rs"));
    assert_eq!(snap.task_line.as_deref(), Some("Rewrite the session store"));
    assert_eq!(snap.segment_started_at.as_deref(), Some(restarted.as_str()));

    write_child_status(
        &fixture.manager.shared,
        &fixture.view,
        "aa",
        SubagentStatus::Completed,
        Some("seg-1".into()),
        None,
    );
    let snap = fixture.manager.lookup("aa").expect("lookup");
    assert_eq!(snap.status, SubagentStatus::Completed);
    assert_eq!(snap.follow_up, None);
    assert_eq!(snap.task_line.as_deref(), Some("Rewrite the session store"));
    assert_eq!(snap.segment_started_at.as_deref(), Some(restarted.as_str()));

    let accepted = tokio::time::timeout(
        Duration::from_secs(2),
        fixture.manager.send_message(
            "aa",
            "Ship the race\nbefore the row".into(),
            SubagentDelivery::Queue,
            &cancel,
        ),
    )
    .await
    .expect("early start timed out")
    .expect("early start");
    assert_eq!(accepted, "seg-race");
    let snap = fixture.manager.lookup("aa").expect("lookup");
    assert_eq!(snap.task_line.as_deref(), Some("Ship the race"));
    assert_eq!(snap.submission_id.as_deref(), Some("seg-1"));
    assert_eq!(snap.follow_up, Some(SubagentDelivery::Queue));
    assert_eq!(snap.activity_name, None);
    push_child(
        &fixture,
        "aa",
        SessionEvent::ToolStarted {
            call_id: "race".into(),
            name: "bash".into(),
            summary: "cargo test".into(),
            display: None,
        },
    )
    .await;
    let snap = fixture.manager.lookup("aa").expect("lookup");
    assert_eq!(snap.activity_name.as_deref(), Some("bash"));
    assert_eq!(snap.activity_summary.as_deref(), Some("cargo test"));
    assert_eq!(snap.task_line.as_deref(), Some("Ship the race"));

    let accepted = tokio::time::timeout(
        Duration::from_secs(2),
        fixture.manager.send_message(
            "aa",
            "\nlater line only".into(),
            SubagentDelivery::Queue,
            &cancel,
        ),
    )
    .await
    .expect("blank first line timed out")
    .expect("blank first line");
    assert_eq!(accepted, "seg-blank");
    let snap = fixture.manager.lookup("aa").expect("lookup");
    assert_eq!(snap.task_line, None);
    assert!(snap.segment_started_at.is_some());
    assert_ne!(snap.segment_started_at.as_deref(), Some(restarted.as_str()));
    assert_eq!(snap.activity_name, None);
    assert_eq!(snap.follow_up, Some(SubagentDelivery::Queue));

    fixture
        .manager
        .shared
        .state
        .lock()
        .unwrap()
        .runtimes
        .remove("aa");
    answers.abort();
    fixture.stop().await;
}

fn set_session_path(fixture: &Fixture, id: &str, path: &std::path::Path) {
    let mut state = fixture.manager.shared.state.lock().unwrap();
    let record = &mut state.records.get_mut(id).expect("record").record;
    record.snapshot.session_path = Some(path.display().to_string());
}

#[tokio::test]
async fn child_transcript_is_mirrored_without_parent_text() {
    let fixture = Fixture::new().await;
    install_resident(&fixture, "aa", "seg").await;
    let mut events = fixture.handle.subscribe().expect("events");
    let child_text = "child-only transcript line";
    push_child(
        &fixture,
        "aa",
        SessionEvent::TextDelta {
            text: child_text.into(),
        },
    )
    .await;
    push_child(
        &fixture,
        "aa",
        SessionEvent::ToolStarted {
            call_id: "gated".into(),
            name: "read_file".into(),
            summary: "src/auth.rs".into(),
            display: None,
        },
    )
    .await;
    push_child(&fixture, "aa", SessionEvent::Usage { used_tokens: 9 }).await;

    let snap = fixture.manager.lookup("aa").expect("lookup");
    assert_eq!(
        snap.activity_name, None,
        "a tool the snapshot gate drops is still mirrored"
    );
    let mut mirrored = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let SessionEvent::SubagentTranscript {
            agent_id, event, ..
        } = event
        {
            assert_eq!(agent_id, "aa");
            mirrored.push(*event);
        }
    }
    assert!(
        mirrored.iter().any(|event| matches!(
            event,
            SessionEvent::TextDelta { text } if text == child_text
        )),
        "missing mirrored text: {mirrored:?}"
    );
    assert!(
        mirrored.iter().any(|event| matches!(
            event,
            SessionEvent::ToolStarted { name, summary, .. }
                if name == "read_file" && summary == "src/auth.rs"
        )),
        "missing mirrored tool: {mirrored:?}"
    );
    assert!(
        !mirrored
            .iter()
            .any(|event| matches!(event, SessionEvent::Usage { .. })),
        "usage was forwarded: {mirrored:?}"
    );
    let items = fixture.handle.items().await.expect("items");
    let rendered = format!("{items:?}");
    assert!(
        !rendered.contains(child_text),
        "parent items contain child text: {rendered}"
    );

    assert!(
        fixture.manager.read_transcript("aa").is_err(),
        "a session path that has not been written must fail"
    );
    assert!(matches!(
        fixture.manager.read_transcript("zz"),
        Err(SubagentError::NotFound)
    ));

    let store = fixture.manager.shared.store.directory().to_path_buf();
    assert!(
        store.starts_with(fixture._dir.path()),
        "replay must use the temp store, not a symlink-free scratch dir"
    );
    let replayed = "replayed child line";
    let item = protocol::ConversationItem::user(replayed);
    let line = serde_json::to_string(&item).expect("item");
    let body = format!("{{\"schema_version\":2}}\n{line}\n");
    let real = store.join("child.jsonl");
    std::fs::write(&real, &body).expect("jsonl");
    set_session_path(&fixture, "aa", &real);
    let loaded = fixture.manager.read_transcript("aa").expect("replay");
    assert_eq!(loaded.len(), 1);
    match &loaded[0] {
        protocol::ConversationItem::User(user) => assert_eq!(user.content, replayed),
        other => panic!("expected user item, got {other:?}"),
    }

    let escaped = store.join("nested").join("..").join("child.jsonl");
    set_session_path(&fixture, "aa", &escaped);
    assert!(
        fixture.manager.read_transcript("aa").is_err(),
        "a .. component must not be followed"
    );
    let outside = fixture._dir.path().join("outside.jsonl");
    std::fs::write(&outside, &body).expect("outside");
    set_session_path(&fixture, "aa", &outside);
    let err = fixture
        .manager
        .read_transcript("aa")
        .expect_err("path outside the store");
    let shown = format!("{err} {err:?}");
    assert!(!shown.contains(replayed), "{shown}");
    assert_eq!(
        std::fs::read(&outside).expect("outside target"),
        body.as_bytes()
    );

    let linked_file = store.join("linked.jsonl");
    std::os::unix::fs::symlink(&real, &linked_file).expect("symlink");
    set_session_path(&fixture, "aa", &linked_file);
    let err = fixture
        .manager
        .read_transcript("aa")
        .expect_err("leaf symlink");
    let shown = format!("{err} {err:?}");
    assert!(!shown.contains(replayed), "{shown}");
    assert!(!shown.contains("linked.jsonl"), "{shown}");
    assert_eq!(std::fs::read(&real).expect("target"), body.as_bytes());

    let real_dir = store.join("real-dir");
    std::fs::create_dir(&real_dir).expect("dir");
    let nested = real_dir.join("nested.jsonl");
    std::fs::write(&nested, &body).expect("nested");
    let linked_dir = store.join("linked-dir");
    std::os::unix::fs::symlink(&real_dir, &linked_dir).expect("dir symlink");
    set_session_path(&fixture, "aa", &linked_dir.join("nested.jsonl"));
    let err = fixture
        .manager
        .read_transcript("aa")
        .expect_err("intermediate symlink");
    let shown = format!("{err} {err:?}");
    assert!(!shown.contains(replayed), "{shown}");
    assert_eq!(
        std::fs::read(&nested).expect("nested target"),
        body.as_bytes()
    );

    let damaged = store.join("damaged.jsonl");
    let payload = "SECRET_TRANSCRIPT_BYTES";
    std::fs::write(&damaged, format!("{{{payload}}}\n")).expect("damaged");
    set_session_path(&fixture, "aa", &damaged);
    let err = fixture
        .manager
        .read_transcript("aa")
        .expect_err("damaged jsonl");
    let shown = format!("{err} {err:?}");
    assert!(!shown.contains(payload), "{shown}");
    assert!(damaged.is_file());

    let layout = tempfile::tempdir().expect("subagents layout");
    let real_root = layout.path().join("real-subagents");
    let stem = real_root.join("stem");
    std::fs::create_dir_all(&stem).expect("stem");
    let beyond = stem.join("child.jsonl");
    std::fs::write(&beyond, &body).expect("beyond link");
    let subagents = layout.path().join("subagents");
    std::os::unix::fs::symlink(&real_root, &subagents).expect("subagents link");
    let linked_store = subagents.join("stem");
    let err = super::checked_transcript_path(&linked_store, &linked_store.join("child.jsonl"))
        .expect_err("symlinked subagents directory");
    let shown = format!("{err} {err:?}");
    assert!(!shown.contains(replayed), "{shown}");
    assert_eq!(
        std::fs::read(&beyond).expect("file beyond the subagents link"),
        body.as_bytes()
    );

    fixture.stop().await;
}

#[tokio::test]
async fn fork_freezes_all_disk_children_outside_the_display_limit() {
    let fixture = Fixture::new().await;
    let spec = fixture
        .manager
        .shared
        .parent
        .snapshot()
        .await
        .unwrap()
        .reload_spec;
    for n in 0..70 {
        let agent_id = format!("{n:032x}");
        let (_, path) =
            chat::create_session_file(fixture.manager.shared.store.directory()).unwrap();
        let writer = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        writer
            .push_user_message(format!("child {n}"))
            .await
            .unwrap();
        writer.shutdown_history().await.unwrap();
        let record = SubagentRecord {
            history_only: false,
            version: 1,
            parent_session_id: fixture.handle.session_id(),
            depth: 1,
            created_at: utc_now(),
            updated_at: utc_now(),
            resident: false,
            reloadable: false,
            creation_config: spec.clone(),
            reload_failure: None,
            snapshot: SubagentSnapshot {
                agent_id,
                submission_id: Some("same-submission".into()),
                status: SubagentStatus::Completed,
                resident: false,
                reloadable: false,
                message: None,
                result_truncated: false,
                session_path: Some(path.to_string_lossy().into_owned()),
                reload_failure: None,
                task_line: None,
                activity_name: None,
                activity_summary: None,
                segment_started_at: None,
                follow_up: None,
            },
        };
        fixture.manager.shared.store.write_record(&record).unwrap();
    }
    assert_eq!(fixture.manager.list().await.unwrap().agents.len(), 64);
    let small = protocol::ContentBudget::new(1000, 1_000_000);
    assert!(
        fixture
            .manager
            .freeze_for_fork(Some(small.clone()))
            .await
            .is_err(),
        "aggregate tree must share the connection limit"
    );
    assert_eq!(
        small.snapshot().bytes,
        0,
        "failed snapshot drops every acquired owner reservation"
    );
    let budget = protocol::ContentBudget::new(1000, 64 * 1024 * 1024);
    let frozen = fixture
        .manager
        .freeze_for_fork(Some(budget.clone()))
        .await
        .expect("complete transaction tree");
    assert!(budget.snapshot().bytes > 0);
    assert_eq!(frozen.children.len(), 70);
    assert!(matches!(
        chat::SessionWriteLease::acquire(&frozen.children[0].history.path),
        Err(chat::ChatError::WriterActive)
    ));
    drop(frozen);
    assert_eq!(budget.snapshot().bytes, 0);
    fixture.stop().await;
}

#[tokio::test]
async fn manager_stop_confirms_child_writer_even_with_external_history_clone() {
    let fixture = Fixture::new().await;
    let (_, path) = chat::create_session_file(fixture.manager.shared.store.directory()).unwrap();
    let writer = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let handle = AgentHost::new_session_with_handles(
        fixture._dir.path().into(),
        AgentDefinition::builtin(),
        scripted_handle(Vec::new()).0,
        writer.clone(),
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "test",
        ))
        .with_file_op_lock(FileOpLock::new())
        .with_subagents(false),
    );
    let id = "aa".to_string();
    let view = Arc::new(ChildView::new(Arc::clone(&handle.hub().admission)));
    let cmd = handle.command_sender();
    fixture
        .manager
        .shared
        .state
        .lock()
        .unwrap()
        .runtimes
        .insert(
            id.clone(),
            Resident {
                handle: Some(handle),
                events: None,
                events_stop: CancellationToken::new(),
                cmd,
                view,
                stop_rx: None,
                stop_tx: None,
                stop_failed: None,
                discard_record: false,
            },
        );
    let (_, ticket) = begin_stop(&fixture.manager.shared, id).await;
    wait_ticket(ticket).await.unwrap();
    assert!(
        chat::SessionWriteLease::acquire(&path).is_ok(),
        "confirmed child shutdown must close its writer despite old clones"
    );
    assert!(writer.push_user_message("late".into()).await.is_err());
    fixture.stop().await;
}

#[tokio::test]
async fn fork_deep_tree_rekeys_native_manager_and_submission_domains_per_path() {
    let fixture = Fixture::new().await;
    let spec = fixture
        .manager
        .shared
        .parent
        .snapshot()
        .await
        .unwrap()
        .reload_spec;
    let root = tempfile::tempdir().unwrap();
    let workspace =
        protocol::WorkspaceIdentity::new("tree".into(), root.path().into(), vec![]).unwrap();
    let layout = chat::SessionStorageLayout {
        root: root.path().into(),
    };
    let (id, path) = chat::create_session(&layout, &workspace).unwrap();
    let agent_id = "abababababababababababababababab";
    let turn = "same-turn";
    let mut paths = vec![path.clone()];
    for _ in 0..2 {
        let parent = paths.last().unwrap();
        let dir = parent.parent().unwrap().join("subagents").join(&id);
        chat::ensure_private_session_dir(&dir).unwrap();
        paths.push(dir.join(format!("{id}.jsonl")));
    }
    for (depth, native_path) in paths.iter().enumerate() {
        let writer = ChatStateHandle::spawn(native_path.clone(), "sys".into())
            .await
            .unwrap();
        writer
            .push_user_message(format!("literal {id} {agent_id} {turn}"))
            .await
            .unwrap();
        if depth < 2 {
            writer
                .push_item(protocol::ConversationItem::SubagentNotice(
                    protocol::SubagentNoticeItem {
                        notice_seq: 1,
                        agent_id: agent_id.into(),
                        submission_id: turn.into(),
                        status: protocol::SubagentNoticeStatus::Completed,
                        message: format!("literal {id}"),
                        result_truncated: false,
                    },
                ))
                .await
                .unwrap();
        }
        writer.shutdown_history().await.unwrap();
        chat::ProjectionJournal::open(native_path)
            .unwrap()
            .reserve_exact(
                "same-display",
                protocol::DisplayKind::Tool,
                protocol::DisplaySource {
                    owner: protocol::ExecutionOwner {
                        session_id: id.clone(),
                        executor_id: Some(id.clone()),
                        turn_id: Some(turn.into()),
                    },
                    history_epoch: 3,
                },
            )
            .unwrap();
        if depth > 0 {
            let record = SubagentRecord {
                history_only: false,
                version: 1,
                parent_session_id: id.clone(),
                depth: depth as u32,
                created_at: utc_now(),
                updated_at: utc_now(),
                resident: true,
                reloadable: true,
                creation_config: spec.clone(),
                reload_failure: None,
                snapshot: SubagentSnapshot {
                    agent_id: agent_id.into(),
                    submission_id: Some(turn.into()),
                    status: SubagentStatus::Running,
                    resident: true,
                    reloadable: true,
                    message: None,
                    result_truncated: false,
                    session_path: Some(native_path.to_string_lossy().into_owned()),
                    reload_failure: None,
                    task_line: None,
                    activity_name: None,
                    activity_summary: None,
                    segment_started_at: None,
                    follow_up: None,
                },
            };
            SubagentStore::open(&paths[depth - 1])
                .unwrap()
                .write_record(&record)
                .unwrap();
        }
    }
    let original = paths
        .iter()
        .map(|p| std::fs::read(p).unwrap())
        .collect::<Vec<_>>();
    let transactions = chat::SessionTransactions::new(layout);
    let mut branch_ids = BTreeSet::new();
    for _ in 0..2 {
        let root_history = chat::SessionTransactions::freeze_disk_history(&path, None).unwrap();
        assert!(matches!(
            chat::SessionWriteLease::acquire(&path),
            Err(chat::ChatError::WriterActive)
        ));
        let tree = freeze_disk_tree(&path, None).await.unwrap();
        assert_eq!(tree.children[0].descendants.children.len(), 1);
        for source in &paths {
            assert!(
                matches!(
                    chat::SessionWriteLease::acquire(source),
                    Err(chat::ChatError::WriterActive)
                ),
                "entire root-first snapshot remains immutable until publication"
            );
            assert!(ChatStateHandle::load(source.clone(), "foreign".into())
                .await
                .is_err());
        }
        let branch = transactions
            .fork_frozen(
                root_history,
                chat::SessionTransactions::target(workspace.clone()),
                tree,
            )
            .await
            .unwrap();
        assert_eq!(branch.native_sessions.len(), 3);
        let copies = freeze_disk_tree(&branch.path, None).await.unwrap();
        assert_eq!(copies.children[0].descendants.children.len(), 1);
        for node in &branch.native_sessions {
            assert_ne!(node.target_native, id);
            assert!(branch_ids.insert(node.target_native.clone()));
        }
        for (depth, parent_path) in [&branch.path, &copies.children[0].history.path]
            .iter()
            .enumerate()
        {
            let (records, _) = read_fork_records(parent_path, &None, None).unwrap();
            let record = records.values().next().unwrap();
            assert!(valid_agent_id(&record.snapshot.agent_id));
            assert_ne!(record.snapshot.agent_id, agent_id);
            assert!(branch_ids.insert(record.snapshot.agent_id.clone()));
            assert_eq!(
                record.parent_session_id,
                parent_path.file_stem().unwrap().to_str().unwrap()
            );
            assert!(
                !record.resident
                    && !record.reloadable
                    && !record.snapshot.resident
                    && !record.snapshot.reloadable
            );
            assert_eq!(record.snapshot.status, SubagentStatus::Interrupted);
            assert_ne!(record.snapshot.submission_id.as_deref(), Some(turn));
            let items = if depth == 0 {
                let h = chat::SessionTransactions::freeze_disk_history(parent_path, None).unwrap();
                h.items
            } else {
                copies.children[0].history.items.clone()
            };
            let notice = items
                .iter()
                .find_map(|item| {
                    if let protocol::ConversationItem::SubagentNotice(notice) = item {
                        Some(notice)
                    } else {
                        None
                    }
                })
                .unwrap();
            assert_eq!(notice.agent_id, record.snapshot.agent_id);
            assert_eq!(
                Some(&notice.submission_id),
                record.snapshot.submission_id.as_ref()
            );
            assert_eq!(notice.message, format!("literal {id}"));
        }
        drop(copies);
        for (p, bytes) in paths.iter().zip(&original) {
            assert_eq!(std::fs::read(p).unwrap(), *bytes);
        }
    }
    fixture.stop().await;
}

#[tokio::test]
async fn fork_keeps_interrupted_child_metadata_without_inventing_native_history() {
    let fixture = Fixture::new().await;
    let spec = fixture
        .manager
        .shared
        .parent
        .snapshot()
        .await
        .unwrap()
        .reload_spec;
    let root = tempfile::tempdir().unwrap();
    let workspace =
        protocol::WorkspaceIdentity::new("tree".into(), root.path().into(), vec![]).unwrap();
    let layout = chat::SessionStorageLayout {
        root: root.path().into(),
    };
    let (id, path) = chat::create_session(&layout, &workspace).unwrap();
    let writer = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    writer.shutdown_history().await.unwrap();
    let record = SubagentRecord {
        history_only: false,
        version: 1,
        parent_session_id: id.clone(),
        depth: 1,
        created_at: utc_now(),
        updated_at: utc_now(),
        resident: false,
        reloadable: false,
        creation_config: spec,
        reload_failure: None,
        snapshot: SubagentSnapshot {
            agent_id: "abab".into(),
            submission_id: Some("accepted-before-crash".into()),
            status: SubagentStatus::Pending,
            resident: false,
            reloadable: false,
            message: None,
            result_truncated: false,
            session_path: None,
            reload_failure: None,
            task_line: None,
            activity_name: None,
            activity_summary: None,
            segment_started_at: None,
            follow_up: None,
        },
    };
    let store = SubagentStore::open(&path).unwrap();
    store.write_record(&record).unwrap();
    let metadata = store.directory().join("abab.meta.json");
    let mut raw: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&metadata).unwrap()).unwrap();
    raw["futurePrivate"] = serde_json::json!({"sessionId":"literal-do-not-rewrite"});
    raw["snapshot"]["futureSnapshot"] = serde_json::json!(["accepted-before-crash"]);
    std::fs::write(&metadata, serde_json::to_vec(&raw).unwrap()).unwrap();
    let root_history = chat::SessionTransactions::freeze_disk_history(&path, None).unwrap();
    let tree = freeze_disk_tree(&path, None)
        .await
        .expect("offline incomplete child is historical");
    let branch = chat::SessionTransactions::new(layout)
        .fork_frozen(
            root_history,
            chat::SessionTransactions::target(workspace),
            tree,
        )
        .await
        .unwrap();
    let (records, _) = read_fork_records(&branch.path, &None, None).unwrap();
    assert_eq!(records.len(), 1);
    let copied = records.values().next().unwrap();
    assert_eq!(copied.snapshot.status, SubagentStatus::Interrupted);
    assert!(copied.snapshot.session_path.is_none());
    assert!(!copied.reloadable && !copied.resident);
    assert_ne!(copied.snapshot.agent_id, "abab");
    assert_ne!(
        copied.snapshot.submission_id.as_deref(),
        Some("accepted-before-crash")
    );
    assert_eq!(
        branch.native_sessions.len(),
        1,
        "no fabricated native child"
    );
    let copied_meta = SubagentStore::open(&branch.path)
        .unwrap()
        .directory()
        .join(format!("{}.meta.json", copied.snapshot.agent_id));
    let before_boot = std::fs::read(&copied_meta).unwrap();
    let raw: serde_json::Value = serde_json::from_slice(&before_boot).unwrap();
    assert_eq!(raw["futurePrivate"]["sessionId"], "literal-do-not-rewrite");
    assert_eq!(
        raw["snapshot"]["futureSnapshot"],
        serde_json::json!(["accepted-before-crash"])
    );
    let boot = SubagentBoot::load(branch.path.clone(), &UnusedResolver)
        .await
        .unwrap();
    assert_eq!(std::fs::read(&copied_meta).unwrap(), before_boot);
    assert_eq!(boot.records.len(), 1);
    assert!(boot.records[0].history_only);
    assert!(!boot.records[0].reloadable);
    let history = ChatStateHandle::load(branch.path.clone(), "sys".into())
        .await
        .unwrap();
    let parent = AgentHost::new_session_with_handles(
        root.path().into(),
        AgentDefinition::builtin(),
        scripted_handle(Vec::new()).0,
        history.clone(),
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "test",
        ))
        .with_file_op_lock(FileOpLock::new())
        .with_subagents(false),
    );
    let factory = ChildSessionFactory::new(
        parent.permission(),
        parent.file_op_lock().unwrap(),
        boot.sessions_dir(),
    );
    let manager = SubagentManager::new(
        SubagentParent::from_session(&parent, Arc::new(UnusedResolver)).unwrap(),
        factory,
        boot,
    );
    let listed = manager.list().await.unwrap();
    assert_eq!(listed.agents.len(), 1);
    let child_id = &listed.agents[0].agent_id;
    assert!(manager.read_transcript(child_id).unwrap().is_empty());
    let waited = tokio::time::timeout(
        Duration::from_secs(1),
        manager.wait(60_000, &CancellationToken::new()),
    )
    .await
    .expect("historical child has no future completion to wait for")
    .unwrap();
    assert_eq!(waited.updated.len(), 1);
    assert_eq!(waited.updated[0].status, SubagentStatus::Interrupted);
    assert!(!waited.timed_out);
    assert!(matches!(
        manager
            .send_message(
                child_id,
                "must not execute".into(),
                SubagentDelivery::Queue,
                &CancellationToken::new()
            )
            .await,
        Err(SubagentError::NotResumable)
    ));
    assert!(matches!(
        manager.interrupt(child_id).await,
        Err(SubagentError::NotResumable)
    ));
    assert_eq!(manager.live_supervisors(), 0);
    assert!(!manager.has_open_agents());
    manager.shutdown().await.unwrap();
    parent.shutdown().await.unwrap();
    history.shutdown_history().await.unwrap();

    fixture.stop().await;
}

#[tokio::test]
async fn fork_resident_child_uses_its_writer_and_unique_consumer_until_guard_drop() {
    let fixture = Fixture::new().await;
    let id = "aa".to_string();
    let spec = fixture
        .manager
        .shared
        .parent
        .snapshot()
        .await
        .unwrap()
        .reload_spec;
    let (_, path) = chat::create_session_file(fixture.manager.shared.store.directory()).unwrap();
    let writer = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    writer
        .push_user_message("before freeze".into())
        .await
        .unwrap();
    let child = AgentHost::new_session_with_handles(
        fixture._dir.path().into(),
        AgentDefinition::builtin(),
        scripted_handle(Vec::new()).0,
        writer.clone(),
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "test",
        ))
        .with_file_op_lock(FileOpLock::new())
        .with_subagents(false),
    );
    let view = Arc::new(ChildView::new(Arc::clone(&child.hub().admission)));
    let cmd = child.command_sender();
    let events = child.subscribe().unwrap();
    let gate = Arc::new(CommitGate::new());
    gate.open();
    let stop = CancellationToken::new();
    let events_task = tokio::spawn(supervise_child(
        fixture.manager.shared.clone(),
        id.clone(),
        events,
        gate,
        view.clone(),
        stop.clone(),
    ));
    let record = SubagentRecord {
        history_only: false,
        version: 1,
        parent_session_id: fixture.handle.session_id(),
        depth: 1,
        created_at: utc_now(),
        updated_at: utc_now(),
        resident: true,
        reloadable: true,
        creation_config: spec,
        reload_failure: None,
        snapshot: SubagentSnapshot {
            agent_id: id.clone(),
            submission_id: Some("finished".into()),
            status: SubagentStatus::Completed,
            resident: true,
            reloadable: true,
            message: None,
            result_truncated: false,
            session_path: Some(path.to_string_lossy().into_owned()),
            reload_failure: None,
            task_line: None,
            activity_name: None,
            activity_summary: None,
            segment_started_at: None,
            follow_up: None,
        },
    };
    fixture.manager.shared.store.write_record(&record).unwrap();
    {
        let mut state = fixture.manager.shared.state.lock().unwrap();
        state.records.insert(id.clone(), record.into());
        state.resident = 1;
        state.runtimes.insert(
            id.clone(),
            Resident {
                handle: Some(child),
                events: Some(events_task),
                events_stop: stop,
                cmd,
                view,
                stop_rx: None,
                stop_tx: None,
                stop_failed: None,
                discard_record: false,
            },
        );
    }
    let budget = protocol::ContentBudget::new(100, 8 * 1024 * 1024);
    let tree = tokio::time::timeout(
        Duration::from_secs(2),
        fixture.manager.freeze_for_fork(Some(budget.clone())),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(tree.children.len(), 1);
    assert!(budget.snapshot().bytes > 0);
    let later = writer.clone();
    let pending = tokio::spawn(async move { later.push_user_message("after freeze".into()).await });
    tokio::task::yield_now().await;
    assert!(!pending.is_finished());
    assert!(tree.children[0]
        .history
        .items
        .iter()
        .all(|i| !matches!(i,protocol::ConversationItem::User(u) if u.content=="after freeze")));
    drop(tree);
    pending.await.unwrap().unwrap();
    assert_eq!(budget.snapshot().bytes, 0);
    let (_, ticket) = begin_stop(&fixture.manager.shared, id).await;
    wait_ticket(ticket).await.unwrap();
    assert!(chat::SessionWriteLease::acquire(&path).is_ok());
    fixture.stop().await;
}

#[tokio::test]
async fn cancelled_fork_barrier_releases_actor_without_waiting_for_consumer_timeout() {
    let fixture = Fixture::new().await;
    let mut events = fixture.handle.subscribe().unwrap();
    let owner = fixture.handle.fork_handle().unwrap();
    let task = tokio::spawn(async move { owner.freeze_actor().await });
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if matches!(events.recv().await, Some(SessionEvent::ForkBarrier { .. })) {
                break;
            }
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::time::timeout(
        Duration::from_secs(2),
        fixture.handle.snapshot_for_subagent(),
    )
    .await
    .expect("cancel must release the actor")
    .unwrap();
    fixture.stop().await;
}

#[tokio::test]
async fn fork_busy_tree_restores_only_its_admission_without_snapshot_side_effects() {
    let fixture = Fixture::new().await;
    for kind in ["reserved", "loading", "stopping", "pin"] {
        {
            let mut state = fixture.manager.shared.state.lock().unwrap();
            match kind {
                "reserved" => state.reserved = 1,
                "loading" => {
                    state.loading.insert("aa".into());
                }
                "stopping" => {
                    state.stopping.insert("aa".into());
                }
                _ => state.taint.pending = 1,
            }
        }
        assert!(
            fixture.manager.freeze_for_fork(None).await.is_err(),
            "{kind}"
        );
        assert!(matches!(
            fixture.manager.shared.admission.lock().unwrap().mode,
            AdmissionMode::Open
        ));
        {
            let mut state = fixture.manager.shared.state.lock().unwrap();
            state.reserved = 0;
            state.loading.clear();
            state.stopping.clear();
            state.taint.pending = 0;
        }
    }
    fixture.stop().await;
}

#[tokio::test]
async fn associations_include_complete_tree_with_duplicate_native_and_manager_ids() {
    let fixture = Fixture::new().await;
    let spec = fixture
        .manager
        .shared
        .parent
        .snapshot()
        .await
        .unwrap()
        .reload_spec;
    let native = uuid::Uuid::now_v7().to_string();
    let agent_id = "abababababababababababababababab";
    let mut parent = fixture.handle.session_path();
    for depth in 1..=2 {
        let store = SubagentStore::open(&parent).unwrap();
        let path = store.directory().join(format!("{native}.jsonl"));
        let writer = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        writer
            .push_user_message(format!("history depth {depth}"))
            .await
            .unwrap();
        writer.shutdown_history().await.unwrap();
        let record = SubagentRecord {
            history_only: true,
            version: 1,
            parent_session_id: parent.file_stem().unwrap().to_str().unwrap().into(),
            depth,
            created_at: utc_now(),
            updated_at: utc_now(),
            resident: false,
            reloadable: false,
            creation_config: spec.clone(),
            reload_failure: None,
            snapshot: SubagentSnapshot {
                agent_id: agent_id.into(),
                submission_id: None,
                status: SubagentStatus::Completed,
                resident: false,
                reloadable: false,
                message: None,
                result_truncated: false,
                session_path: Some(path.to_string_lossy().into_owned()),
                reload_failure: None,
                task_line: Some(format!("depth {depth}")),
                activity_name: None,
                activity_summary: None,
                segment_started_at: None,
                follow_up: None,
            },
        };
        store.write_record(&record).unwrap();
        if depth == 1 {
            let mut sibling = record.clone();
            sibling.snapshot.agent_id = "cccc".into();
            sibling.snapshot.session_path = None;
            sibling.snapshot.task_line = Some("s".repeat(128 * 1024));
            store.write_record(&sibling).unwrap();
        }
        parent = path;
    }
    let tree = fixture
        .manager
        .associations(Some(protocol::ContentBudget::new(1000, 64 * 1024 * 1024)))
        .await
        .unwrap();
    assert_eq!(
        tree.entries.len(),
        3,
        "child, sibling and grandchild must all be exported"
    );
    assert!(tree
        .entries
        .iter()
        .all(|e| !e.cancellable && e.history_only));
    // Discovery pays for the whole tree. Each legacy transcript then has
    // room for its own checked sidecar and history, including their guards.
    let replay_budget = protocol::ContentBudget::new(1000, 1024 * 1024);
    for child in tree.entries.iter().filter(|a| a.agent_id == agent_id) {
        let (items, hold) = fixture
            .manager
            .replay_association_transcript(child, &replay_budget)
            .expect("one legacy transcript fits without rereading sibling metadata");
        let expected = child.snapshot.task_line.as_deref().unwrap();
        assert!(items.iter().any(|item| matches!(
            item, ConversationItem::User(user) if user.content == format!("history {expected}")
        )));
        assert!(hold.belongs_to(&replay_budget));
        drop(hold);
        assert_eq!(replay_budget.snapshot().bytes, 0);
    }
    let parent = fixture.handle.session_path();
    let child = tree
        .entries
        .iter()
        .find(|a| a.agent_id == agent_id && a.parent_history_path == parent)
        .unwrap();
    assert!(
        matches!(
            fixture
                .manager
                .association_transcript(child, &replay_budget),
            Err(SubagentError::Persistence(_))
        ),
        "standalone validation still covers all siblings"
    );
    let mut alias = child.clone();
    alias.agent_id.make_ascii_uppercase();
    assert!(matches!(
        fixture
            .manager
            .replay_association_transcript(&alias, &replay_budget),
        Err(SubagentError::NotFound)
    ));
    let store = &fixture.manager.shared.store;
    let mut record = store.read_record(agent_id).unwrap();
    record.parent_session_id = "changed-parent".into();
    store.write_record(&record).unwrap();
    assert!(
        matches!(
            fixture
                .manager
                .replay_association_transcript(child, &replay_budget),
            Err(SubagentError::Persistence(_))
        ),
        "replay rechecks current selected sidecar ownership"
    );
    assert_eq!(replay_budget.snapshot().bytes, 0);
    fixture.stop().await;
}

#[tokio::test]
async fn completion_before_start_settles_queued_identity_without_touching_running_turn() {
    for outcome in [
        TurnOutcome::Cancelled,
        TurnOutcome::Error {
            message: "provider is disabled".into(),
        },
    ] {
        let fixture = Fixture::new().await;
        install_resident(&fixture, "aa", "a").await;
        let key = crate::session::TurnKey {
            prompt_id: "a".into(),
            generation: 9,
        };
        fixture
            .view
            .admission
            .set_queue(Some("a".into()), Some(key.clone()), false, false, None);
        fixture
            .view
            .set_live(SubagentStatus::Running, Some("a".into()));
        *fixture.view.shown_segment.lock().unwrap() = Some("b".into());
        let mut partial = "still running a".to_owned();
        let mut noticed = NoticedPrompts::default();
        assert!(
            apply_child_event(
                &fixture.manager.shared,
                "aa",
                &fixture.view,
                &mut partial,
                &mut noticed,
                SessionEvent::PromptCompletedBeforeStart {
                    report_idle: false,
                    prompt_id: "b".into(),
                    outcome: outcome.clone()
                },
                None
            )
            .await
        );
        assert_eq!(fixture.view.admission.running_key(), Some(key));
        assert_eq!(
            *fixture.view.live_status.lock().unwrap(),
            Some(SubagentStatus::Running)
        );
        assert_eq!(
            fixture.view.live_submission.lock().unwrap().as_deref(),
            Some("a")
        );
        assert_eq!(partial, "still running a");
        let items = fixture.handle.items().await.unwrap();
        assert!(items.iter().any(|item| matches!(item, protocol::ConversationItem::SubagentNotice(notice) if notice.submission_id == "b" && notice.message != "still running a")));
        // A later accepted queued operation fails before start after A has
        // actually ended. Its terminal status must replace the old live A.
        fixture
            .view
            .admission
            .set_queue(None, None, false, false, None);
        *fixture.view.shown_segment.lock().unwrap() = Some("c".into());
        assert!(
            apply_child_event(
                &fixture.manager.shared,
                "aa",
                &fixture.view,
                &mut partial,
                &mut noticed,
                SessionEvent::PromptCompletedBeforeStart {
                    report_idle: false,
                    prompt_id: "c".into(),
                    outcome
                },
                None
            )
            .await
        );
        assert_eq!(
            fixture.view.live_submission.lock().unwrap().as_deref(),
            Some("c")
        );
        assert!(matches!(
            *fixture.view.live_status.lock().unwrap(),
            Some(SubagentStatus::Cancelled | SubagentStatus::Failed)
        ));
        fixture.stop().await;
    }
}

#[tokio::test]
async fn inherited_child_prepares_completion_before_acceptance() {
    let fixture = Fixture::new().await;
    let budget = protocol::ContentBudget::new(64, 512 * 1024);
    let admission = crate::EventProcessingAdmission::new(budget.clone(), |_, _| {
        crate::EventProcessingEstimate {
            workspace_items: 0,
            workspace_bytes: 1024,
            retained_growth: 0,
        }
    })
    .unwrap();
    let workspace = protocol::WorkspaceIdentity::new(
        "child-completion".into(),
        fixture._dir.path().to_owned(),
        vec![],
    )
    .unwrap();
    let files = Arc::new(tools::NativeFileBackend::new(
        workspace.clone(),
        tools::SessionPolicy::default(),
        fixture.handle.file_op_lock().unwrap(),
    ));
    let inherited = crate::SessionInheritance {
        authorized_workspace: Some(workspace.clone()),
        workspace,
        backends: crate::ToolBackends {
            files: files.clone(),
            discovery_files: files,
            commands: Arc::new(tools::NativeCommandBackend::new()),
        },
        budget: Some(budget.clone()),
        discovery: None,
        interaction: None,
    };
    let factory = ChildSessionFactory::new(
        fixture.handle.permission(),
        fixture.handle.file_op_lock().unwrap(),
        fixture.manager.shared.store.directory().to_owned(),
    )
    .with_delivery(crate::EventDeliveryPolicy::ReliablePrepared(
        budget.clone(),
        admission.clone(),
    ))
    .with_inherited(inherited)
    .with_sampler_factory(|_| scripted_handle(Vec::new()).0);
    let config = fixture.manager.shared.parent.snapshot().await.unwrap();
    let slot = Arc::new(Mutex::new(None));
    factory
        .create_tracked_with_id(config, slot.clone(), Some("aa".to_owned()))
        .await
        .unwrap();
    let child = slot.lock().unwrap().take().unwrap();
    let sender = child.event_sender().unwrap().frozen_test_sender().unwrap();
    let before = budget.snapshot().bytes;
    let completion = sender.prepare_completion("child-operation").unwrap();
    assert!(
        budget.snapshot().bytes > before,
        "factory must retain completion prepayment across inherited budget wiring"
    );
    drop(completion);
    assert_eq!(budget.snapshot().bytes, before);
    child.shutdown().await.unwrap();
    drop(sender);
    drop(child);
    drop(factory);
    drop(admission);
    fixture.stop().await;
    assert_eq!(budget.snapshot().bytes, 0);
}

#[tokio::test]
async fn child_terminal_reuses_exact_workspace_through_supervisor_receipt() {
    for entry in ["normal", "buffered", "stop-drain"] {
        let fixture = Fixture::new().await;
        let budget = protocol::ContentBudget::new(16, 128 * 1024);
        let admission = crate::EventProcessingAdmission::new(budget.clone(), |_, _| {
            crate::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 1024,
                retained_growth: 0,
            }
        })
        .unwrap();
        let parent_sender = fixture
            .handle
            .event_sender()
            .unwrap()
            .frozen_test_sender()
            .unwrap()
            .with_policy(crate::EventDeliveryPolicy::ReliablePrepared(
                budget.clone(),
                admission.clone(),
            ));
        parent_sender.bind_identity(
            &fixture.handle.session_id(),
            &fixture.handle.session_id(),
            &fixture._dir.path().join("parent.jsonl"),
            0,
        );
        let mut parent_events = fixture.handle.subscribe().unwrap();
        let context =
            crate::ChildCompletionAdmission::new(admission.clone(), "aa", "child-native").unwrap();
        let (child_sender, child_events) = crate::session_event_channel();
        child_sender.bind_identity(
            "child-native",
            "child-native",
            &fixture._dir.path().join("child-native.jsonl"),
            7,
        );
        let child_sender = child_sender.with_policy(
            crate::EventDeliveryPolicy::ReliableCompletion(budget.clone(), context.clone()),
        );
        child_sender
            .prepare_completion("child-terminal")
            .unwrap()
            .commit();
        child_sender.set_turn_generation("child-terminal", 3);
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(state.max_items - state.items, state.max_bytes - state.bytes)
            .unwrap();
        child_sender
            .send_turn_ended("child-terminal", &TurnOutcome::Cancelled)
            .unwrap();
        let gate = Arc::new(CommitGate::new());
        if entry != "buffered" {
            gate.open();
        }
        let stop = CancellationToken::new();
        if entry == "stop-drain" {
            stop.cancel();
        }
        let task = tokio::spawn(supervise_child(
            fixture.manager.shared.clone(),
            "aa".into(),
            child_events,
            gate.clone(),
            fixture.view.clone(),
            stop.clone(),
        ));
        if entry == "buffered" {
            tokio::time::timeout(Duration::from_secs(2), async {
                while child_sender.downgrade().pending_content_bytes() != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(
                parent_events.try_recv().is_err(),
                "commit gate retains the envelope"
            );
            gate.open();
        }
        let outer = tokio::time::timeout(Duration::from_millis(300), parent_events.recv()).await;
        let received = outer.is_ok();
        if let Ok(Some(SessionEvent::SubagentTranscript {
            written: Some(written),
            source: Some(source),
            generation,
            event,
            ..
        })) = outer
        {
            assert_eq!(source.history_epoch, 7);
            assert_eq!(source.owner.turn_id.as_deref(), Some("child-terminal"));
            assert_eq!(generation, 3);
            assert!(matches!(
                *event,
                SessionEvent::TurnEnded {
                    outcome: TurnOutcome::Cancelled,
                    ..
                }
            ));
            let source_owner = parent_events.last_source().expect("root source owner");
            let presentation = parent_events
                .processing_presentation(parent_events.last_write_token())
                .unwrap();
            assert!(
                Arc::ptr_eq(&source_owner, presentation.root_source.as_ref().unwrap()),
                "normal, buffered and stop-drain keep the preaccepted root Arc"
            );
            assert_eq!(
                source_owner.display_source().owner.session_id,
                fixture.handle.session_id()
            );
            let token = parent_events.last_write_token().unwrap();
            let workspace = parent_events
                .processing_workspace(Some(token))
                .expect("parent token carries child's original prepaid workspace");
            assert!(
                !task.is_finished(),
                "unconfirmed receipt must retain child source"
            );
            parent_events.finish_write_token(token);
            written.confirm(if entry == "stop-drain" {
                crate::SubagentWriteStatus::Discarded
            } else {
                crate::SubagentWriteStatus::Written
            });
            drop(workspace);
        }
        drop(pressure);
        stop.cancel();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        drop(child_sender);
        drop(context);
        drop(parent_sender);
        fixture.stop().await;
        drop(parent_events);
        drop(admission);
        assert!(
            received,
            "full-budget child terminal vanished at parent envelope admission"
        );
        assert_eq!(budget.snapshot().bytes, 0);
        assert_eq!(budget.snapshot().items, 0);
    }
}

#[test]
fn completion_notice_utf8_summary_matches_original_notice() {
    for scalar in ["x", "é", "界", "🦀"] {
        let full = scalar.repeat(10_000);
        let mut end = MAX_NOTICE_BYTES;
        while !full.is_char_boundary(end) {
            end -= 1;
        }
        let prefix = &full[..end + scalar.len()];
        let original = TurnOutcome::Completed {
            final_text: full.clone(),
        };
        let summary = TurnOutcome::Completed {
            final_text: prefix.to_owned(),
        };
        let (original_status, original_notice) = notice_from_outcome(&original, "").unwrap();
        let (summary_status, summary_notice) = notice_from_outcome(&summary, "").unwrap();
        assert_eq!(original_status, summary_status);
        assert_eq!(cap_notice(&original_notice), cap_notice(&summary_notice));
        assert_eq!(cap_notice(&summary_notice), (full[..end].to_owned(), true));
        assert_eq!(original, TurnOutcome::Completed { final_text: full });
    }
}

#[tokio::test]
async fn stale_terminal_does_not_publish_the_new_running_snapshot() {
    for before_start in [false, true] {
        let fixture = Fixture::new().await;
        install_resident(&fixture, "aa", "new").await;
        let mut events = fixture.handle.subscribe().unwrap();
        while events.try_recv().is_ok() {}
        fixture
            .view
            .admission
            .set_queue(Some("new".into()), None, false, false, None);
        fixture
            .view
            .set_live(SubagentStatus::Running, Some("new".into()));
        *fixture.view.shown_segment.lock().unwrap() = Some("old".into());
        let settle = if before_start {
            settle_before_start_status
        } else {
            settle_segment_status
        };
        settle(
            &fixture.manager.shared,
            &fixture.view,
            "aa",
            "old",
            SubagentNoticeStatus::Completed,
            Some(("old result".into(), false)),
            SettlementFunding {
                workspace: None,
                source: None,
            },
        );
        let mut updates = Vec::new();
        while let Ok(event) = events.try_recv() {
            if matches!(event, SessionEvent::SubagentUpdated { .. }) {
                updates.push(event);
            }
        }
        fixture
            .manager
            .shared
            .state
            .lock()
            .unwrap()
            .runtimes
            .remove("aa");
        fixture.stop().await;
        assert!(
            updates.is_empty(),
            "stale terminal must not publish the current full snapshot: {updates:?}"
        );
    }
}

#[tokio::test]
async fn terminal_notice_fanout_uses_original_workspace_without_copying_large_metadata() {
    let fixture = Fixture::new().await;
    install_resident(&fixture, "aa", "seg").await;
    fixture
        .view
        .set_live(SubagentStatus::Running, Some("seg".into()));
    {
        let mut state = fixture.manager.shared.state.lock().unwrap();
        let record = &mut state.records.get_mut("aa").unwrap().record;
        record.snapshot.task_line = Some("title".repeat(32 * 1024));
        record.snapshot.activity_summary = Some("activity".repeat(32 * 1024));
    }
    let budget = protocol::ContentBudget::new(32, 128 * 1024);
    let admission = crate::EventProcessingAdmission::new(budget.clone(), |_, _| {
        crate::EventProcessingEstimate {
            workspace_items: 0,
            workspace_bytes: 0,
            retained_growth: 0,
        }
    })
    .unwrap();
    fixture.handle.items().await.unwrap();
    let mut events = fixture.handle.subscribe().unwrap();
    while events.try_recv().is_ok() {
        events.finish_write();
    }
    let sender = fixture
        .handle
        .event_sender()
        .unwrap()
        .frozen_test_sender()
        .unwrap()
        .with_policy(crate::EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
    let workspace = protocol::ContentWorkspace::reserve_with_items(&budget, 4, 32 * 1024).unwrap();
    let snapshot = budget.snapshot();
    let pressure = budget
        .try_reserve(
            snapshot.max_items - snapshot.items,
            snapshot.max_bytes - snapshot.bytes,
        )
        .unwrap();
    let result = protocol::with_content_workspace(
        Some(workspace.clone()),
        publish_parent_notice_kind(
            fixture.manager.shared.clone(),
            fixture.view.clone(),
            SubagentNoticeDraft {
                agent_id: "aa".into(),
                submission_id: "seg".into(),
                status: SubagentNoticeStatus::Completed,
                message: "finished".into(),
                result_truncated: false,
            }
            .into(),
            false,
            Some(workspace.clone()),
        ),
    )
    .await;
    assert!(result.is_ok());
    let mut delivered = false;
    while let Ok(update) = events.try_recv() {
        if let SessionEvent::SubagentStatusChanged { patch } = &update {
            delivered |= patch.agent_id == "aa"
                && patch.submission_id.as_deref() == Some("seg")
                && patch.status == SubagentStatus::Completed;
            assert_eq!(patch.message.as_deref(), Some("finished"));
            assert!(Arc::ptr_eq(
                &events
                    .processing_workspace(events.last_write_token())
                    .unwrap(),
                &workspace
            ));
        }
        events.finish_write();
    }
    drop(pressure);
    fixture
        .manager
        .shared
        .state
        .lock()
        .unwrap()
        .runtimes
        .remove("aa");
    fixture.stop().await;
    drop(events);
    drop(sender);
    drop(admission);
    drop(workspace);
    assert!(
        delivered,
        "necessary terminal fanout was lost despite prepaid original workspace"
    );
    assert_eq!(budget.snapshot().bytes, 0);
}

#[tokio::test]
async fn targeted_live_association_pays_hidden_activity_without_cloning_other_records() {
    let fixture = Fixture::new().await;
    install_resident(&fixture, "aa", "seg").await;
    install_resident(&fixture, "bb", "other").await;
    {
        let mut state = fixture.manager.shared.state.lock().unwrap();
        state
            .records
            .get_mut("bb")
            .unwrap()
            .record
            .snapshot
            .task_line = Some("unrelated".repeat(200_000));
        let snapshot = &mut state.records.get_mut("aa").unwrap().record.snapshot;
        snapshot.task_line = Some("actual title".into());
        snapshot.activity_summary = Some("activity".repeat(2000));
    }
    let budget = protocol::ContentBudget::new(32, 64 * 1024);
    let tree = fixture
        .manager
        .association(&fixture.handle.session_path(), "aa", false, budget.clone())
        .await
        .unwrap();
    assert_eq!(tree.entries.len(), 1);
    assert_eq!(
        tree.entries[0].snapshot.task_line.as_deref(),
        Some("actual title")
    );
    assert_eq!(
        tree.entries[0]
            .snapshot
            .activity_summary
            .as_ref()
            .unwrap()
            .len(),
        16000
    );
    assert!(budget.snapshot().bytes >= 16000);
    drop(tree);
    assert_eq!(budget.snapshot().bytes, 0);
    fixture
        .manager
        .shared
        .state
        .lock()
        .unwrap()
        .records
        .get_mut("aa")
        .unwrap()
        .record
        .snapshot
        .activity_summary = Some("huge".repeat(100_000));
    assert!(fixture
        .manager
        .association(&fixture.handle.session_path(), "aa", false, budget.clone())
        .await
        .is_err());
    assert_eq!(budget.snapshot().bytes, 0);
    let tree = fixture
        .manager
        .association(&fixture.handle.session_path(), "aa", true, budget.clone())
        .await
        .unwrap();
    assert!(tree.entries[0].snapshot.activity_summary.is_none());
    drop(tree);
    assert_eq!(budget.snapshot().bytes, 0);
    fixture
        .manager
        .shared
        .state
        .lock()
        .unwrap()
        .runtimes
        .clear();
    fixture.stop().await;
}

#[tokio::test]
async fn accepted_source_keeps_paid_presentation_after_live_metadata_grows() {
    let fixture = Fixture::new().await;
    install_resident(&fixture, "aa", "seg").await;
    let path = fixture
        .manager
        .shared
        .store
        .directory()
        .join(format!("{}.jsonl", uuid::Uuid::now_v7()));
    std::fs::write(&path, "").unwrap();
    {
        let mut state = fixture.manager.shared.state.lock().unwrap();
        let snapshot = &mut state.records.get_mut("aa").unwrap().record.snapshot;
        snapshot.session_path = Some(path.to_string_lossy().into_owned());
        snapshot.task_line = Some("accepted title".into());
        snapshot.activity_summary = Some("accepted activity".into());
    }
    fixture.handle.items().await.unwrap();
    let mut events = fixture.handle.subscribe().unwrap();
    while events.try_recv().is_ok() {
        events.finish_write();
    }
    let budget = protocol::ContentBudget::new(32, 128 * 1024);
    let admission = crate::EventProcessingAdmission::new(budget.clone(), |_, _| {
        crate::EventProcessingEstimate {
            workspace_items: 0,
            workspace_bytes: 32 * 1024,
            retained_growth: 0,
        }
    })
    .unwrap();
    let weak = Arc::downgrade(&fixture.manager.shared);
    let provider_budget = budget.clone();
    admission.set_presentation_provider(move |event, inherited| {
        let shared = weak.upgrade().ok_or(())?;
        prepare_presentation(&shared, event, &provider_budget, inherited)
    });
    let sender = fixture
        .handle
        .event_sender()
        .unwrap()
        .frozen_test_sender()
        .unwrap()
        .with_policy(crate::EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
    sender
        .send(SessionEvent::SubagentUpdated {
            snapshot: fixture.manager.lookup("aa").unwrap(),
        })
        .unwrap();
    let first = events.recv().await.unwrap();
    let token = events.last_write_token().unwrap();
    let presentation = events.processing_presentation(Some(token)).unwrap();
    let accepted_source = events.last_source();
    let accepted = presentation.associations[0].clone();
    let workspace = events.processing_workspace(Some(token)).unwrap();
    {
        let mut state = fixture.manager.shared.state.lock().unwrap();
        let snapshot = &mut state.records.get_mut("aa").unwrap().record.snapshot;
        snapshot.task_line = Some("later giant title".repeat(100_000));
        snapshot.activity_summary = Some("later giant activity".repeat(100_000));
    }
    let usage = budget.snapshot();
    let pressure = budget
        .try_reserve(0, usage.max_bytes - usage.bytes)
        .unwrap();
    assert_eq!(
        accepted.association.snapshot.task_line.as_deref(),
        Some("accepted title")
    );
    assert_eq!(
        accepted.association.snapshot.activity_summary.as_deref(),
        Some("accepted activity")
    );
    let terminal = SessionEvent::SubagentStatusChanged {
        patch: tools::SubagentStatusPatch {
            agent_id: "aa".into(),
            submission_id: Some("seg".into()),
            status: SubagentStatus::Completed,
            resident: true,
            reloadable: true,
            message: Some("done".into()),
            result_truncated: false,
            cancellable: false,
        },
    };
    let source = workspace
        .take(1, crate::session::event_payload_bytes(&terminal))
        .unwrap();
    let mut failure = None;
    fixture
        .manager
        .shared
        .parent
        .events
        .send_prepaid(
            terminal,
            workspace.clone(),
            source,
            accepted_source,
            &mut failure,
        )
        .unwrap();
    assert!(matches!(
        events.recv().await,
        Some(SessionEvent::SubagentStatusChanged { .. })
    ));
    let terminal_presentation = events
        .processing_presentation(events.last_write_token())
        .unwrap();
    assert!(Arc::ptr_eq(
        &accepted,
        &terminal_presentation.associations[0]
    ));
    events.finish_write_token(events.last_write_token().unwrap());
    events.finish_write_token(token);
    drop((
        first,
        pressure,
        presentation,
        terminal_presentation,
        accepted,
        workspace,
    ));
    fixture
        .manager
        .shared
        .state
        .lock()
        .unwrap()
        .runtimes
        .clear();
    fixture.view.presentation.lock().unwrap().take();
    fixture.stop().await;
    drop((events, sender, admission));
    assert_eq!(budget.snapshot().bytes, 0);
}

#[tokio::test]
async fn manager_snapshot_is_paid_before_presentation_preparation() {
    let fixture = Fixture::new().await;
    install_resident(&fixture, "aa", "seg").await;
    fixture
        .view
        .set_live(SubagentStatus::Running, Some("live-submission".repeat(256)));
    let expected = {
        let mut state = fixture.manager.shared.state.lock().unwrap();
        let snapshot = &mut state.records.get_mut("aa").unwrap().record.snapshot;
        snapshot.task_line = Some("task".repeat(2048));
        snapshot.activity_summary = Some("hidden-activity".repeat(2048));
        snapshot.projection_bytes(false) + "live-submission".len() * 256
    };
    fixture.handle.items().await.unwrap();
    let mut events = fixture.handle.subscribe().unwrap();
    while events.try_recv().is_ok() {
        events.finish_write();
    }
    let budget = protocol::ContentBudget::new(32, 256 * 1024);
    let admission = crate::EventProcessingAdmission::new(budget.clone(), |_, _| {
        crate::EventProcessingEstimate {
            workspace_items: 0,
            workspace_bytes: 0,
            retained_growth: 0,
        }
    })
    .unwrap();
    let before = Arc::new(AtomicUsize::new(0));
    let observed = Arc::new(AtomicUsize::new(0));
    let provider_budget = budget.clone();
    let provider_before = before.clone();
    let provider_observed = observed.clone();
    admission.set_presentation_provider(move |event, _| {
        if matches!(event, SessionEvent::SubagentUpdated { .. }) {
            provider_observed.store(
                provider_budget
                    .snapshot()
                    .bytes
                    .saturating_sub(provider_before.load(Ordering::SeqCst)),
                Ordering::SeqCst,
            );
        }
        Ok(None)
    });
    let sender = fixture
        .handle
        .event_sender()
        .unwrap()
        .frozen_test_sender()
        .unwrap()
        .with_policy(crate::EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
    before.store(budget.snapshot().bytes, Ordering::SeqCst);
    emit_subagent_updated(&fixture.manager.shared, "aa");
    let snapshot = match events.recv().await.unwrap() {
        SessionEvent::SubagentUpdated { snapshot } => snapshot,
        event => panic!("expected actual snapshot source: {event:?}"),
    };
    assert_eq!(
        snapshot.submission_id.as_deref(),
        Some("live-submission".repeat(256).as_str())
    );
    assert!(observed.load(Ordering::SeqCst) >= expected,
        "independent full snapshot must be paid before provider reads: observed={} required={expected}", observed.load(Ordering::SeqCst));
    drop(snapshot);
    events.finish_write();
    assert_eq!(budget.snapshot().bytes, before.load(Ordering::SeqCst));
    fixture
        .manager
        .shared
        .state
        .lock()
        .unwrap()
        .runtimes
        .clear();
    fixture.stop().await;
    drop((events, sender, admission));
    assert_eq!(budget.snapshot().bytes, 0);
}

#[tokio::test]
async fn reloaded_child_path_mode_follows_the_inherited_workspace() {
    let fixture = Fixture::new().await;
    for (namespace, expect_remote) in [("remote-workspace", true), ("native", false)] {
        let workspace = protocol::WorkspaceIdentity::new(
            namespace.into(),
            fixture._dir.path().to_owned(),
            vec![],
        )
        .unwrap();
        let files = Arc::new(tools::NativeFileBackend::new(
            workspace.clone(),
            tools::SessionPolicy::default(),
            fixture.handle.file_op_lock().unwrap(),
        ));
        let inherited = crate::SessionInheritance {
            authorized_workspace: Some(workspace.clone()),
            workspace,
            backends: crate::ToolBackends {
                files: files.clone(),
                discovery_files: files,
                commands: Arc::new(tools::NativeCommandBackend::new()),
            },
            budget: None,
            discovery: None,
            interaction: None,
        };
        let factory = ChildSessionFactory::new(
            fixture.handle.permission(),
            fixture.handle.file_op_lock().unwrap(),
            fixture.manager.shared.store.directory().to_owned(),
        )
        .with_inherited(inherited)
        .with_sampler_factory(|_| scripted_handle(Vec::new()).0);
        let mut saved = fixture.manager.shared.parent.snapshot().await.unwrap();
        // The inherited workspace, not a persisted policy flag, is authority.
        saved.policy.policy = saved
            .policy
            .policy
            .clone()
            .with_workspace_path_mode(!expect_remote);
        let child = factory.create(saved.clone()).await.unwrap();
        assert_eq!(child.policy().policy.uses_remote_paths(), expect_remote);
        let path = child.session_path();
        child.shutdown().await.unwrap();
        child.shutdown_history().await.unwrap();
        drop(child);
        let child = factory.reload(saved, path).await.unwrap();
        assert_eq!(child.policy().policy.uses_remote_paths(), expect_remote);
        child.shutdown().await.unwrap();
        child.shutdown_history().await.unwrap();
    }
    fixture.stop().await;
}

#[tokio::test]
async fn native_snapshots_actual_inherited_child_reader_survives_mutation_and_close() {
    let fixture = Fixture::new().await;
    let budget = protocol::ContentBudget::new(256, 8 * 1024 * 1024);
    let admission = crate::EventProcessingAdmission::new(budget.clone(), |_, _| {
        crate::EventProcessingEstimate {
            workspace_items: 0,
            workspace_bytes: 1024,
            retained_growth: 0,
        }
    })
    .unwrap();
    let workspace = protocol::WorkspaceIdentity::new(
        "child-snapshot".into(),
        fixture._dir.path().to_owned(),
        vec![],
    )
    .unwrap();
    let files = Arc::new(tools::NativeFileBackend::new(
        workspace.clone(),
        tools::SessionPolicy::default(),
        fixture.handle.file_op_lock().unwrap(),
    ));
    let inherited = crate::SessionInheritance {
        authorized_workspace: Some(workspace.clone()),
        workspace,
        backends: crate::ToolBackends {
            files: files.clone(),
            discovery_files: files,
            commands: Arc::new(tools::NativeCommandBackend::new()),
        },
        budget: Some(budget.clone()),
        discovery: None,
        interaction: None,
    };
    let factory = ChildSessionFactory::new(
        fixture.handle.permission(),
        fixture.handle.file_op_lock().unwrap(),
        fixture.manager.shared.store.directory().to_owned(),
    )
    .with_delivery(crate::EventDeliveryPolicy::ReliablePrepared(
        budget.clone(),
        admission.clone(),
    ))
    .with_inherited(inherited)
    .with_sampler_factory(|_| scripted_handle(Vec::new()).0);
    let config = fixture.manager.shared.parent.snapshot().await.unwrap();
    let child = factory.create(config).await.unwrap();
    assert!(
        child.policy().policy.uses_remote_paths(),
        "child policy must derive remote path semantics from the inherited workspace"
    );
    let body = "actual child reader".repeat(512);
    child
        .push_item(protocol::ConversationItem::system_reminder(&body))
        .await
        .unwrap();
    let snapshot = child.items().await.unwrap();
    let last = snapshot.clone();
    assert!(std::ptr::eq(snapshot.last().unwrap(), last.last().unwrap()));
    child
        .push_item(protocol::ConversationItem::system_reminder(
            "later mutation",
        ))
        .await
        .unwrap();
    child.shutdown().await.unwrap();
    drop((child, factory, admission, snapshot));
    fixture.stop().await;
    assert!(
        matches!(last.last(), Some(protocol::ConversationItem::SystemReminder(r)) if r.content == body)
    );
    assert_eq!(
        budget.snapshot().items,
        last.len(),
        "only the actual external child reader remains"
    );
    drop(last);
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}

#[tokio::test]
async fn native_request_actual_inherited_child_sampler_uses_same_ledger() {
    let fixture = Fixture::new().await;
    let budget = protocol::ContentBudget::new(512, 8 * 1024 * 1024);
    let workspace = protocol::WorkspaceIdentity::new(
        "child-request".into(),
        fixture._dir.path().to_owned(),
        vec![],
    )
    .unwrap();
    let files = Arc::new(tools::NativeFileBackend::new(
        workspace.clone(),
        tools::SessionPolicy::default(),
        fixture.handle.file_op_lock().unwrap(),
    ));
    let inherited = crate::SessionInheritance {
        authorized_workspace: Some(workspace.clone()),
        workspace,
        backends: crate::ToolBackends {
            files: files.clone(),
            discovery_files: files,
            commands: Arc::new(tools::NativeCommandBackend::new()),
        },
        budget: Some(budget.clone()),
        discovery: None,
        interaction: None,
    };
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let script_started = started.clone();
    let script_release = release.clone();
    let probe_slot = Arc::new(Mutex::new(None));
    let capture = probe_slot.clone();
    let factory = ChildSessionFactory::new(
        fixture.handle.permission(),
        fixture.handle.file_op_lock().unwrap(),
        fixture.manager.shared.store.directory().to_owned(),
    )
    .with_delivery(crate::EventDeliveryPolicy::Reliable(budget.clone()))
    .with_inherited(inherited)
    .with_sampler_factory(move |_| {
        let (sampler, probe) = scripted_handle(vec![sampler::ScriptedResponse::Gated {
            started: script_started.clone(),
            release: script_release.clone(),
            events: vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("child done", vec![]),
            }],
        }]);
        *capture.lock().unwrap() = Some(probe);
        sampler
    });
    let config = fixture.manager.shared.parent.snapshot().await.unwrap();
    let child = factory.create(config).await.unwrap();
    let mut events = child.subscribe().unwrap();
    let drain = tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            drop(event);
            events.finish_write();
        }
    });
    let body = "inherited actual request".repeat(64);
    let prompt = child.submit_prompt(body.clone()).unwrap();
    prompt.accepted.await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .unwrap();
    let probe = probe_slot.lock().unwrap().as_ref().unwrap().clone();
    let requests = probe.captured_requests();
    let request = requests[0].clone();
    assert!(request.belongs_to(&budget));
    assert!(request
        .items
        .iter()
        .any(|item| matches!(item,protocol::ConversationItem::User(u) if u.content==body)));
    release.notify_one();
    let outcome = tokio::time::timeout(Duration::from_secs(3), prompt.completion)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(outcome, crate::TurnOutcome::Completed { .. }));
    child.shutdown().await.unwrap();
    drop((child, factory, requests));
    drain.await.unwrap();
    fixture.stop().await;
    probe.requests.lock().unwrap().clear();
    drop((probe, probe_slot));
    let before = budget.snapshot();
    assert!(before.bytes >= body.len());
    drop(request);
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}

async fn supervisor_storage_barrier(sender: &crate::SessionEventSender) {
    let (done, received) = oneshot::channel();
    sender
        .send(SessionEvent::ForkBarrier {
            done: Arc::new(Mutex::new(Some(done))),
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), received)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn supervisor_storage_survives_source_retirement_and_clear() {
    for (entry, queued_error) in [
        ("normal", false),
        ("normal", true),
        ("buffered", false),
        ("buffered", true),
        ("stop-drain", false),
        ("stop-drain", true),
    ] {
        let fixture = Fixture::new().await;
        let budget = protocol::ContentBudget::new(32, 256 * 1024);
        let observed = Arc::new(AtomicUsize::new(0));
        let observed_estimate = observed.clone();
        let admission = crate::EventProcessingAdmission::new(budget.clone(), move |_, retained| {
            observed_estimate.store(retained, Ordering::SeqCst);
            crate::EventProcessingEstimate {
                workspace_items: 2,
                workspace_bytes: 1024,
                retained_growth: 0,
            }
        })
        .unwrap();
        let parent = fixture
            .handle
            .event_sender()
            .unwrap()
            .frozen_test_sender()
            .unwrap()
            .with_policy(crate::EventDeliveryPolicy::ReliablePrepared(
                budget.clone(),
                admission.clone(),
            ));
        parent.bind_identity(
            &fixture.handle.session_id(),
            &fixture.handle.session_id(),
            &fixture._dir.path().join("parent.jsonl"),
            0,
        );
        let mut parent_events = fixture.handle.subscribe().unwrap();
        let full_text = "界".repeat(4000);
        let expected_full = full_text.clone();
        let pump = tokio::spawn(async move {
            let mut mirrored = String::new();
            while let Some(event) = parent_events.recv().await {
                if let SessionEvent::SubagentTranscript { event, written, .. } = event {
                    if let SessionEvent::TextDelta { text } = *event {
                        mirrored.push_str(&text);
                    }
                    parent_events.finish_write();
                    if let Some(written) = written {
                        written.confirm(crate::SubagentWriteStatus::Written);
                    }
                } else {
                    parent_events.finish_write();
                }
            }
            mirrored
        });
        let context =
            crate::ChildCompletionAdmission::new(admission.clone(), "aa", "child").unwrap();
        let (sender, events) = crate::session_event_channel();
        sender.bind_identity(
            "child",
            "child",
            &fixture._dir.path().join("child.jsonl"),
            0,
        );
        let sender = sender.with_policy(crate::EventDeliveryPolicy::ReliableCompletion(
            budget.clone(),
            context.clone(),
        ));
        sender
            .send(SessionEvent::TextDelta { text: full_text })
            .unwrap();
        sender.prepare_completion("queued").unwrap().commit();
        sender
            .send(SessionEvent::PromptCompletedBeforeStart {
                report_idle: false,
                prompt_id: "queued".into(),
                outcome: if queued_error {
                    TurnOutcome::Error {
                        message: "queued failed".into(),
                    }
                } else {
                    TurnOutcome::Cancelled
                },
            })
            .unwrap();
        sender.prepare_completion("seg").unwrap().commit();
        sender.set_turn_generation("seg", 1);
        sender
            .send_turn_ended("seg", &TurnOutcome::Cancelled)
            .unwrap();
        let hold = NoticePublishHold {
            persisted: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        };
        let persisted = hold.persisted.notified();
        fixture
            .manager
            .shared
            .parent
            .set_notice_publish_hold(Some(hold.clone()));
        let gate = Arc::new(CommitGate::new());
        let stop = CancellationToken::new();
        if entry != "buffered" {
            gate.open();
        }
        if entry == "stop-drain" {
            stop.cancel();
        }
        let accepted = budget.snapshot();
        let pressure = budget
            .try_reserve(
                accepted.max_items - accepted.items,
                accepted.max_bytes - accepted.bytes,
            )
            .unwrap();
        let task = tokio::spawn(supervise_child(
            fixture.manager.shared.clone(),
            "aa".into(),
            events,
            gate.clone(),
            fixture.view.clone(),
            stop.clone(),
        ));
        if entry == "buffered" {
            tokio::time::timeout(Duration::from_secs(2), async {
                while sender.downgrade().pending_content_bytes() != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            gate.open();
        }
        tokio::time::timeout(Duration::from_secs(2), persisted)
            .await
            .unwrap();
        // A queued operation's before-start notice cannot clear the running
        // turn's partial, even when that queued operation failed or cancelled.
        admission.queue_allocation_bytes(&SessionEvent::PromptStarted {
            prompt_id: "probe".into(),
            text: String::new(),
            skill_name: None,
        });
        assert_eq!(
            observed.load(Ordering::SeqCst),
            8193 + std::mem::size_of::<NoticedPrompt>()
                + "queued".len()
                + "aa".len()
                + 2 * "queued".len()
                + if queued_error {
                    "queued failed".len()
                } else {
                    CANCELLED_BODY.len()
                }
        );
        let final_hold = NoticePublishHold {
            persisted: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        };
        let final_persisted = final_hold.persisted.notified();
        fixture
            .manager
            .shared
            .parent
            .set_notice_publish_hold(Some(final_hold.clone()));
        hold.release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), final_persisted)
            .await
            .unwrap();
        // Text and before-start sources are retired. The running cancellation
        // has been durably appended, but its independent partial/key storage lives.
        admission.queue_allocation_bytes(&SessionEvent::PromptStarted {
            prompt_id: "probe".into(),
            text: String::new(),
            skill_name: None,
        });
        let retained_before_clear = observed.load(Ordering::SeqCst);
        drop(pressure);
        let supervisor_storage =
            8193 + 2 * std::mem::size_of::<NoticedPrompt>() + "queued".len() + "seg".len();
        assert_eq!(
            retained_before_clear,
            supervisor_storage + "aa".len() + 2 * "seg".len() + 8190,
            "real String capacity and two actual noticed Boxes/Strings must each remain paid"
        );
        eprintln!("storage phase={entry}/queued-error={queued_error}/source-retired-before-callback retained={retained_before_clear} budget_bytes={}", budget.snapshot().bytes);
        assert!(retained_before_clear >= 8193,
            "{entry}: producer omitted actual partial/noticed storage after source retirement: {retained_before_clear}");
        assert!(budget.snapshot().bytes >= retained_before_clear);
        final_hold.release.notify_one();
        if entry != "stop-drain" {
            supervisor_storage_barrier(&sender).await;
            admission.queue_allocation_bytes(&SessionEvent::PromptStarted {
                prompt_id: "probe".into(),
                text: String::new(),
                skill_name: None,
            });
            assert_eq!(observed.load(Ordering::SeqCst), supervisor_storage + "seg".len(),
                "clear keeps partial/key allocations; callback copies retire, actual view ID stays paid");
            stop.cancel();
        }
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        admission.queue_allocation_bytes(&SessionEvent::PromptStarted {
            prompt_id: "probe".into(),
            text: String::new(),
            skill_name: None,
        });
        assert_eq!(
            observed.load(Ordering::SeqCst),
            "seg".len(),
            "actual supervisor release retires storage while the real view ID remains live"
        );
        let items = fixture.handle.items().await.unwrap();
        assert!(items.iter().any(|item| matches!(item, ConversationItem::SubagentNotice(notice)
            if notice.submission_id == "seg" && notice.message == "界".repeat(2730) && notice.result_truncated)));
        assert!(items.iter().any(|item| matches!(item, ConversationItem::SubagentNotice(notice)
            if notice.submission_id == "queued" && notice.message == if queued_error { "queued failed" } else { CANCELLED_BODY })));
        drop(items);
        drop((sender, context, parent));
        fixture.stop().await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), pump)
                .await
                .unwrap()
                .unwrap(),
            expected_full,
            "partial notice storage must not truncate the actual child transcript"
        );
        drop(admission);
        assert_eq!(budget.snapshot().bytes, 0);
        assert_eq!(budget.snapshot().items, 0);
    }
}

#[tokio::test]
async fn supervisor_storage_duplicate_settled_terminal_does_not_repeat_native_or_wire() {
    let fixture = Fixture::new().await;
    let mut parent_events = fixture.handle.subscribe().unwrap();
    let (sender, events) = crate::session_event_channel();
    let gate = Arc::new(CommitGate::new());
    gate.open();
    let stop = CancellationToken::new();
    let task = tokio::spawn(supervise_child(
        fixture.manager.shared.clone(),
        "aa".into(),
        events,
        gate,
        fixture.view.clone(),
        stop.clone(),
    ));
    for _ in 0..2 {
        sender
            .send(SessionEvent::TurnEnded {
                prompt_id: "same".into(),
                outcome: TurnOutcome::Cancelled,
            })
            .unwrap();
        supervisor_storage_barrier(&sender).await;
    }
    let mut terminal_packets = 0;
    while let Ok(event) = parent_events.try_recv() {
        if matches!(event, SessionEvent::SubagentTranscript { event, .. }
            if matches!(*event, SessionEvent::TurnEnded { .. }))
        {
            terminal_packets += 1;
        }
    }
    let items = fixture.handle.items().await.unwrap();
    let native_notices = items
        .iter()
        .filter(|item| matches!(item, ConversationItem::SubagentNotice(_)))
        .count();
    stop.cancel();
    task.await.unwrap();
    fixture.stop().await;
    eprintln!("settled duplicate native={native_notices} wire={terminal_packets}");
    assert_eq!(native_notices, 1);
    assert_eq!(
        terminal_packets, 1,
        "an already settled identical terminal must not repeat its real wire projection"
    );
}

#[tokio::test]
async fn supervisor_storage_duplicate_key_needs_no_new_storage_credit() {
    let fixture = Fixture::new().await;
    let budget = protocol::ContentBudget::new(32, 128 * 1024);
    let observed = Arc::new(AtomicUsize::new(0));
    let observer = observed.clone();
    let admission = crate::EventProcessingAdmission::new(budget.clone(), move |_, retained| {
        observer.store(retained, Ordering::SeqCst);
        crate::EventProcessingEstimate {
            workspace_items: 2,
            workspace_bytes: 1024,
            retained_growth: 0,
        }
    })
    .unwrap();
    let parent = fixture
        .handle
        .event_sender()
        .unwrap()
        .frozen_test_sender()
        .unwrap()
        .with_policy(crate::EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
    parent.bind_identity(
        &fixture.handle.session_id(),
        &fixture.handle.session_id(),
        &fixture._dir.path().join("parent.jsonl"),
        0,
    );
    let mut parent_events = fixture.handle.subscribe().unwrap();
    let pump = tokio::spawn(async move {
        let mut terminals = 0;
        while let Some(event) = parent_events.recv().await {
            if let SessionEvent::SubagentTranscript { event, written, .. } = event {
                if matches!(*event, SessionEvent::TurnEnded { .. }) {
                    terminals += 1;
                }
                parent_events.finish_write();
                if let Some(written) = written {
                    written.confirm(crate::SubagentWriteStatus::Written);
                }
            } else {
                parent_events.finish_write();
            }
        }
        terminals
    });
    let context = crate::ChildCompletionAdmission::new(admission.clone(), "aa", "child").unwrap();
    let (sender, events) = crate::session_event_channel();
    sender.bind_identity(
        "child",
        "child",
        &fixture._dir.path().join("child.jsonl"),
        0,
    );
    let sender = sender.with_policy(crate::EventDeliveryPolicy::ReliableCompletion(
        budget.clone(),
        context.clone(),
    ));
    let gate = Arc::new(CommitGate::new());
    gate.open();
    let stop = CancellationToken::new();
    let task = tokio::spawn(supervise_child(
        fixture.manager.shared.clone(),
        "aa".into(),
        events,
        gate,
        fixture.view.clone(),
        stop.clone(),
    ));
    let mut resident_bytes = None;
    for generation in [1, 1, 2, 2] {
        sender.prepare_completion("same").unwrap().commit();
        sender.set_turn_generation("same", generation);
        sender
            .send_turn_ended("same", &TurnOutcome::Cancelled)
            .unwrap();
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(state.max_items - state.items, state.max_bytes - state.bytes)
            .unwrap();
        supervisor_storage_barrier(&sender).await;
        drop(pressure);
        admission.queue_allocation_bytes(&SessionEvent::PromptStarted {
            prompt_id: "probe".into(),
            text: String::new(),
            skill_name: None,
        });
        assert_eq!(
            observed.load(Ordering::SeqCst),
            std::mem::size_of::<NoticedPrompt>() + 2 * "same".len()
        );
        let bytes = budget.snapshot().bytes;
        if let Some(previous) = resident_bytes {
            assert_eq!(
                bytes, previous,
                "duplicate source retires without another key allocation"
            );
        }
        resident_bytes = Some(bytes);
    }
    // Admission rejects a distinct key before allocating/inserting its storage,
    // without consuming the settled key or another operation's terminal credit.
    for (items_full, bytes_full) in [(true, false), (false, true), (true, true)] {
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(
                if items_full {
                    state.max_items - state.items
                } else {
                    0
                },
                if bytes_full {
                    state.max_bytes - state.bytes
                } else {
                    0
                },
            )
            .unwrap();
        let occupied = budget.snapshot();
        // Completion metadata uses bytes; an items-only pressure is checked on
        // its prepaid source slot, while bytes-only fails before source copies.
        assert!(sender.prepare_completion("must-not-exist").is_err());
        assert_eq!(budget.snapshot(), occupied);
        drop(pressure);
        admission.queue_allocation_bytes(&SessionEvent::PromptStarted {
            prompt_id: "probe".into(),
            text: String::new(),
            skill_name: None,
        });
        assert_eq!(
            observed.load(Ordering::SeqCst),
            std::mem::size_of::<NoticedPrompt>() + 2 * "same".len()
        );
    }
    let items = fixture.handle.items().await.unwrap();
    assert_eq!(
        items
            .iter()
            .filter(|item| matches!(item, ConversationItem::SubagentNotice(_)))
            .count(),
        1
    );
    drop(items);
    stop.cancel();
    task.await.unwrap();
    drop((sender, context, parent));
    fixture.stop().await;
    assert_eq!(
        pump.await.unwrap(),
        2,
        "each distinct generation gets one confirmed parent mirror; retries do not repeat it"
    );
    drop(admission);
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}

#[test]
fn supervisor_storage_unicode_partial_matches_original_notice_across_chunks() {
    for scalar in ["x", "é", "界", "🦀"] {
        for count in [
            0,
            MAX_NOTICE_BYTES / scalar.len(),
            MAX_NOTICE_BYTES / scalar.len() + 1,
            MAX_NOTICE_BYTES * 2,
        ] {
            let full = scalar.repeat(count);
            for chunk_scalars in [1, 17, 4096] {
                let mut partial = String::new();
                let mut owner = crate::EventRetainedOwner::default();
                for chunk in full.as_bytes().chunks(scalar.len() * chunk_scalars) {
                    append_partial_notice(
                        &mut partial,
                        std::str::from_utf8(chunk).unwrap(),
                        &mut owner,
                        None,
                    )
                    .unwrap();
                }
                assert_eq!(
                    cap_notice(&partial),
                    cap_notice(&full),
                    "scalar={scalar} count={count} chunks={chunk_scalars}"
                );
                assert!(partial.len() <= MAX_NOTICE_BYTES + 4);
            }
        }
    }
}

struct NoticeTestReleases(Vec<Arc<Notify>>);
impl Drop for NoticeTestReleases {
    fn drop(&mut self) {
        for release in &self.0 {
            release.notify_one();
        }
    }
}

#[tokio::test]
async fn supervisor_notice_callback_keeps_summary_after_publisher_drop() {
    // Mutations caught: unowned callback copies, Future-local Cmd funding,
    // failed-attempt credit leaks, callback-return refund, stale record-field
    // funding after a real actor start, and a history reader released too soon.
    for (rejections, drop_publisher) in [(0, false), (2, false), (0, true), (2, true)] {
        let sampler_started = Arc::new(Notify::new());
        let sampler_release = Arc::new(Notify::new());
        let fixture = Fixture::with_script(vec![sampler::ScriptedResponse::Gated {
            started: sampler_started.clone(),
            release: sampler_release.clone(),
            events: vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("next done", vec![]),
            }],
        }])
        .await;
        let body = if rejections == 0 { "x" } else { "\0" }.repeat(8192);
        install_resident(&fixture, "aa", "seg").await;
        fixture
            .view
            .set_live(SubagentStatus::Running, Some("seg".into()));
        let budget = protocol::ContentBudget::new(64, 512 * 1024);
        let observed = Arc::new(AtomicUsize::new(0));
        let observe = observed.clone();
        let admission = crate::EventProcessingAdmission::new(budget.clone(), move |_, retained| {
            observe.store(retained, Ordering::SeqCst);
            crate::EventProcessingEstimate {
                workspace_items: 4,
                workspace_bytes: 1024,
                retained_growth: 0,
            }
        })
        .unwrap();
        let parent = fixture
            .handle
            .event_sender()
            .unwrap()
            .frozen_test_sender()
            .unwrap()
            .with_policy(crate::EventDeliveryPolicy::ReliablePrepared(
                budget.clone(),
                admission.clone(),
            ));
        parent.bind_identity(
            &fixture.handle.session_id(),
            &fixture.handle.session_id(),
            &fixture._dir.path().join("parent.jsonl"),
            0,
        );
        let mut parent_events = fixture.handle.subscribe().unwrap();
        let pump = tokio::spawn(async move {
            let mut mirrors = 0;
            while let Some(event) = parent_events.recv().await {
                match event {
                    SessionEvent::SubagentTranscript { event, written, .. } => {
                        assert!(matches!(*event, SessionEvent::TurnEnded { .. }));
                        mirrors += 1;
                        parent_events.finish_write();
                        if let Some(written) = written {
                            written.confirm(crate::SubagentWriteStatus::Written);
                        }
                    }
                    SessionEvent::ForkBarrier { done } => {
                        parent_events.finish_write();
                        if let Some(done) = done.lock().unwrap().take() {
                            let _ = done.send(());
                        }
                    }
                    _ => parent_events.finish_write(),
                }
            }
            mirrors
        });
        let context =
            crate::ChildCompletionAdmission::new(admission.clone(), "aa", "child").unwrap();
        let (sender, events) = crate::session_event_channel();
        sender.bind_identity(
            "child",
            "child",
            &fixture._dir.path().join("child.jsonl"),
            0,
        );
        let sender = sender.with_policy(crate::EventDeliveryPolicy::ReliableCompletion(
            budget.clone(),
            context.clone(),
        ));
        sender.prepare_completion("seg").unwrap().commit();
        sender.set_turn_generation("seg", 1);
        let accepted = budget.snapshot();
        let pressure = budget
            .try_reserve(
                accepted.max_items - accepted.items,
                accepted.max_bytes - accepted.bytes,
            )
            .unwrap();
        assert!(budget.try_reserve(0, 1).is_err() && budget.try_reserve(1, 0).is_err());
        sender
            .send_turn_ended(
                "seg",
                &TurnOutcome::Completed {
                    final_text: body.clone(),
                },
            )
            .unwrap();
        fixture
            .handle
            .hub()
            .notice_failures
            .store(rejections, Ordering::SeqCst);
        let hold = NoticePublishHold {
            persisted: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        };
        let persisted = hold.persisted.notified();
        fixture
            .manager
            .shared
            .parent
            .set_notice_publish_hold(Some(hold.clone()));
        let announced = crate::NoticeAnnounceHold {
            announced: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        };
        *fixture.handle.hub().announce_hold.lock().unwrap() = Some(announced.clone());
        let after_callback = announced.announced.notified();
        let _release_on_failure = NoticeTestReleases(vec![
            hold.release.clone(),
            announced.release.clone(),
            sampler_release.clone(),
        ]);
        let gate = Arc::new(CommitGate::new());
        gate.open();
        let stop = CancellationToken::new();
        let mut task = Some(tokio::spawn(supervise_child(
            fixture.manager.shared.clone(),
            "aa".into(),
            events,
            gate,
            fixture.view.clone(),
            stop.clone(),
        )));
        tokio::time::timeout(Duration::from_secs(2), persisted)
            .await
            .unwrap();
        assert_eq!(
            fixture.handle.hub().notice_failures.load(Ordering::SeqCst),
            0
        );
        if drop_publisher {
            let task = task.take().unwrap();
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
        }
        let probe = SessionEvent::PromptStarted {
            prompt_id: "probe".into(),
            text: String::new(),
            skill_name: None,
        };
        admission.queue_allocation_bytes(&probe);
        let callback_live = observed.load(Ordering::SeqCst);
        assert!(
            callback_live >= 8200,
            "four independent callback strings remain paid: {callback_live}"
        );
        assert!(budget.snapshot().bytes >= callback_live);
        // Successful retries at byte+item saturation prove actual attempts
        // return their claims; accumulating one claim per reject cannot proceed.
        hold.release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), after_callback)
            .await
            .unwrap();
        {
            let state = fixture.manager.shared.state.lock().unwrap();
            let record = &state.records.get("aa").unwrap().snapshot;
            assert_eq!(record.submission_id.as_deref(), Some("seg"));
            assert_eq!(record.message.as_deref(), Some(body.as_str()));
        }
        admission.queue_allocation_bytes(&probe);
        assert!(
            observed.load(Ordering::SeqCst) >= 8198,
            "record message and both record/view IDs remain live before reply"
        );
        announced.release.notify_one();
        if let Some(task) = task {
            supervisor_storage_barrier(&sender).await;
            stop.cancel();
            tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap();
        }
        drop((sender, context));
        supervisor_storage_barrier(&parent).await;
        admission.queue_allocation_bytes(&probe);
        assert_eq!(
            observed.load(Ordering::SeqCst),
            8198,
            "only actual record/view text remains after all supervisor sources retire"
        );
        drop(pressure);
        // Native history owns the moved attempt; snapshots pay their separate
        // deep copy and retain it across the actual writer/actor shutdown.
        let history = fixture.handle.items().await.unwrap();
        assert_eq!(
            history
                .iter()
                .filter(
                    |item| matches!(item, ConversationItem::SubagentNotice(n) if n.message == body)
                )
                .count(),
            1
        );
        install_child_started_hook(
            &fixture.handle,
            fixture.manager.shared.clone(),
            fixture.view.clone(),
            "aa".into(),
        );
        let next = fixture
            .handle
            .submit_prompt("actual next submission".into())
            .unwrap();
        let next_id = tokio::time::timeout(Duration::from_secs(2), next.accepted)
            .await
            .expect("real next accept")
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), sampler_started.notified())
            .await
            .expect("real next sampler");
        sampler_release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), next.completion)
            .await
            .expect("real next completion")
            .unwrap();
        supervisor_storage_barrier(&parent).await;
        *fixture.handle.hub().prompt_started.lock().unwrap() = None;
        admission.queue_allocation_bytes(&probe);
        assert_eq!(
            observed.load(Ordering::SeqCst),
            8192,
            "real prompt_started replaces the two old ID allocations, not the retained summary"
        );
        let before_clear = budget.snapshot();
        let mut attempt = Attempt {
            reply: None,
            shared: fixture.manager.shared.clone(),
            guard: None,
            agent_id: Some("aa".into()),
            handle: None,
            slot: None,
            drain: None,
            events_stop: None,
            commit_gate: None,
            child_view: Some(fixture.view.clone()),
            child_cmd: None,
            pinned: false,
            checkpoint_id: None,
            accepted: false,
            accepted_submission: None,
            reload_notice_workspace: None,
            config: None,
            preserve_record: true,
            committed: true,
            reload_path: None,
        };
        attempt
            .record_accept(next_id, Some("actual next submission".into()), None)
            .unwrap();
        drop(attempt);
        supervisor_storage_barrier(&parent).await;
        let after_clear = budget.snapshot();
        assert_eq!(
            before_clear.bytes - after_clear.bytes,
            8192,
            "actual next acceptance drops the old String before returning exactly its own funds"
        );
        admission.queue_allocation_bytes(&probe);
        assert_eq!(observed.load(Ordering::SeqCst), 0);
        assert!(fixture
            .manager
            .shared
            .state
            .lock()
            .unwrap()
            .records
            .get("aa")
            .unwrap()
            .snapshot
            .message
            .is_none());
        fixture
            .manager
            .shared
            .state
            .lock()
            .unwrap()
            .runtimes
            .remove("aa");
        drop(parent);
        fixture.stop().await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), pump)
                .await
                .unwrap()
                .unwrap(),
            1
        );
        drop(admission);
        assert!(
            budget.snapshot().bytes >= 8192 && budget.snapshot().items >= 1,
            "last real HistorySnapshot reader keeps its independent native text paid"
        );
        eprintln!("notice retries={rejections} drop_publisher={drop_publisher} callback_live={callback_live} last_history_bytes={}", budget.snapshot().bytes);
        drop(history);
        assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
    }
}

#[tokio::test]
async fn supervisor_notice_reload_callback_owns_its_whole_paid_id() {
    let fixture = Fixture::new().await;
    install_resident(&fixture, "aa", "seg").await;
    let budget = protocol::ContentBudget::new(32, 256 * 1024);
    let observed = Arc::new(AtomicUsize::new(0));
    let observe = observed.clone();
    let admission = crate::EventProcessingAdmission::new(budget.clone(), move |_, retained| {
        observe.store(retained, Ordering::SeqCst);
        crate::EventProcessingEstimate {
            workspace_items: 2,
            workspace_bytes: 1024,
            retained_growth: 0,
        }
    })
    .unwrap();
    let parent = fixture
        .handle
        .event_sender()
        .unwrap()
        .frozen_test_sender()
        .unwrap()
        .with_policy(crate::EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
    parent.bind_identity(
        &fixture.handle.session_id(),
        &fixture.handle.session_id(),
        &fixture._dir.path().join("parent.jsonl"),
        0,
    );
    let hold = NoticePublishHold {
        persisted: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    };
    let persisted = hold.persisted.notified();
    let announced = crate::NoticeAnnounceHold {
        announced: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    };
    let after_callback = announced.announced.notified();
    *fixture.handle.hub().announce_hold.lock().unwrap() = Some(announced.clone());
    let _cleanup = NoticeTestReleases(vec![hold.release.clone(), announced.release.clone()]);
    fixture
        .manager
        .shared
        .parent
        .set_notice_publish_hold(Some(hold.clone()));
    let workspace = admission.notice_workspace("aa", "seg").unwrap();
    let shared = fixture.manager.shared.clone();
    let task = tokio::spawn(async move {
        let attempt = Attempt {
            reply: None,
            shared,
            guard: None,
            agent_id: Some("aa".into()),
            handle: None,
            slot: None,
            drain: None,
            events_stop: None,
            commit_gate: None,
            child_view: None,
            child_cmd: None,
            pinned: false,
            checkpoint_id: None,
            accepted: true,
            accepted_submission: Some("seg".into()),
            reload_notice_workspace: Some(workspace),
            config: None,
            preserve_record: true,
            committed: false,
            reload_path: None,
        };
        attempt.record_cancelled_reload().await;
    });
    tokio::time::timeout(Duration::from_secs(2), persisted)
        .await
        .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    admission.queue_allocation_bytes(&SessionEvent::PromptStarted {
        prompt_id: "probe".into(),
        text: String::new(),
        skill_name: None,
    });
    assert_eq!(
        observed.load(Ordering::SeqCst),
        2,
        "capturing only the String field must not drop the PaidNoticeText owner before callback"
    );
    hold.release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), after_callback)
        .await
        .unwrap();
    announced.release.notify_one();
    let history = fixture.handle.items().await.unwrap();
    assert_eq!(history.iter().filter(|item| matches!(item, ConversationItem::SubagentNotice(n) if n.agent_id == "aa" && n.submission_id == "seg" && n.message == CANCELLED_BODY)).count(), 1);
    assert_eq!(
        fixture
            .manager
            .shared
            .state
            .lock()
            .unwrap()
            .records
            .get("aa")
            .unwrap()
            .snapshot
            .status,
        SubagentStatus::Cancelled
    );
    admission.queue_allocation_bytes(&SessionEvent::PromptStarted {
        prompt_id: "probe".into(),
        text: String::new(),
        skill_name: None,
    });
    assert_eq!(observed.load(Ordering::SeqCst), 0);
    fixture
        .manager
        .shared
        .state
        .lock()
        .unwrap()
        .runtimes
        .remove("aa");
    drop(parent);
    fixture.stop().await;
    drop(admission);
    assert!(
        budget.snapshot().bytes > 0,
        "actual native history reader outlives callback"
    );
    drop(history);
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReloadPressureExit {
    Cancel,
    CallerDrop,
    AcceptRace,
    MetadataFailure,
    Commit,
    Unaccepted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReloadPressurePolicy {
    Prepared,
    Reliable,
    ReceiverDrop,
}

async fn accepted_reload_pressure_case(
    items_full: bool,
    bytes_full: bool,
    exit: ReloadPressureExit,
    policy: ReloadPressurePolicy,
) {
    let parent_started = Arc::new(Notify::new());
    let parent_release = Arc::new(Notify::new());
    let fixture = Fixture::with_script_and_subagents(
        vec![sampler::ScriptedResponse::Gated {
            started: parent_started.clone(),
            release: parent_release.clone(),
            events: vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("parent done", vec![]),
            }],
        }],
        true,
    )
    .await;
    let _parent_release_on_failure = NoticeTestReleases(vec![parent_release.clone()]);
    let budget = protocol::ContentBudget::new(usize::MAX / 4, 512 * 1024 * 1024);
    let admission = crate::EventProcessingAdmission::new(budget.clone(), |_, _| {
        crate::EventProcessingEstimate {
            workspace_items: 0,
            workspace_bytes: 1024,
            retained_growth: 0,
        }
    })
    .unwrap();
    let mut events = fixture.handle.subscribe().unwrap();
    let drop_events = CancellationToken::new();
    let receiver_stop = drop_events.clone();
    let mut pump = tokio::spawn(async move {
        let mut terminals = 0;
        while let Some(event) =
            tokio::select! { _ = receiver_stop.cancelled() => None, event = events.recv() => event }
        {
            if let SessionEvent::SubagentTranscript { event, written, .. } = event {
                if matches!(*event, SessionEvent::TurnEnded { .. }) {
                    terminals += 1;
                }
                events.finish_write();
                if let Some(written) = written {
                    written.confirm(crate::SubagentWriteStatus::Written);
                }
            } else if let SessionEvent::ForkBarrier { done } = event {
                events.finish_write();
                if let Some(done) = done.lock().unwrap().take() {
                    let _ = done.send(());
                }
            } else {
                events.finish_write();
            }
        }
        terminals
    });
    let open = fixture
        .handle
        .submit_prompt("hold the real parent checkpoint".into())
        .unwrap();
    open.accepted.await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(3), parent_started.notified())
        .await
        .unwrap();
    let delivery = if policy == ReloadPressurePolicy::Reliable {
        crate::EventDeliveryPolicy::Reliable(budget.clone())
    } else {
        crate::EventDeliveryPolicy::ReliablePrepared(budget.clone(), admission.clone())
    };
    let parent = fixture
        .handle
        .event_sender()
        .unwrap()
        .frozen_test_sender()
        .unwrap()
        .with_policy(delivery.clone());
    parent.bind_identity(
        &fixture.handle.session_id(),
        &fixture.handle.session_id(),
        &fixture._dir.path().join("parent.jsonl"),
        0,
    );
    let workspace = protocol::WorkspaceIdentity::new(
        "reload-preaccept".into(),
        fixture._dir.path().to_owned(),
        vec![],
    )
    .unwrap();
    let files = Arc::new(tools::NativeFileBackend::new(
        workspace.clone(),
        tools::SessionPolicy::default(),
        fixture.handle.file_op_lock().unwrap(),
    ));
    let inherited = crate::SessionInheritance {
        authorized_workspace: Some(workspace.clone()),
        workspace,
        backends: crate::ToolBackends {
            files: files.clone(),
            discovery_files: files,
            commands: Arc::new(tools::NativeCommandBackend::new()),
        },
        budget: Some(budget.clone()),
        discovery: None,
        interaction: None,
    };
    let resident_budget = protocol::ContentBudget::new(16, 0);
    let child_histories = Arc::new(Mutex::new(Vec::new()));
    let capture_history = child_histories.clone();
    let children = Arc::new(Mutex::new(Vec::new()));
    let capture = children.clone();
    let child_accept = Arc::new(Mutex::new(None));
    let install_accept = child_accept.clone();
    let factory = ChildSessionFactory::new(
        fixture.handle.permission(),
        fixture.handle.file_op_lock().unwrap(),
        fixture.manager.shared.store.directory().to_owned(),
    )
    .with_delivery(delivery)
    .with_resident_budget(Some(resident_budget.clone()))
    .with_inherited(inherited)
    .with_sampler_factory(|_| {
        scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
            sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("first done", vec![]),
            },
        ])])
        .0
    })
    .on_created(move |handle| {
        handle.set_subagent_accept_send_hold(install_accept.lock().unwrap().clone());
        capture.lock().unwrap().push(handle.event_sender().unwrap());
        capture_history.lock().unwrap().push((
            handle.fork_handle().unwrap().chat,
            handle.actor_exit_probe(),
        ));
    });
    let manager = SubagentManager::new(
        SubagentParent::from_session(&fixture.handle, Arc::new(UnusedResolver)).unwrap(),
        factory.clone(),
        SubagentBoot::empty(fixture.manager.shared.store.clone()),
    );
    let first = manager
        .spawn("first".into(), &CancellationToken::new())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while manager.lookup(&first.agent_id).unwrap().status != SubagentStatus::Completed {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|e| {
        panic!(
            "initial child status: {:?}, ledger: {:?}, error: {e}",
            manager.lookup(&first.agent_id),
            budget.snapshot()
        )
    });
    manager.close_all().await.unwrap();
    supervisor_storage_barrier(&parent).await;
    assert_eq!(
        fixture.handle.hub().notices.claim().0.len(),
        1,
        "real first receipt"
    );
    children.lock().unwrap().clear();
    assert_eq!(resident_budget.snapshot().items, 0);
    child_histories.lock().unwrap().clear();
    let child_accepted = Arc::new(Notify::new());
    let child_start_release = Arc::new(Notify::new());
    let accept_hold = crate::SubagentAcceptSendHold {
        reached: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
        sent: Arc::new(Notify::new()),
        after_sent: Some(crate::session::SubagentTaintTestHold {
            started: child_accepted.clone(),
            release: child_start_release.clone(),
        }),
    };
    *child_accept.lock().unwrap() = Some(accept_hold.clone());
    let _child_release = NoticeTestReleases(vec![
        accept_hold.release.clone(),
        child_start_release.clone(),
    ]);
    let gate = SpawnTestGate::new(if exit == ReloadPressureExit::Unaccepted {
        SpawnPause::BeforeInitialSubmit
    } else if matches!(
        exit,
        ReloadPressureExit::AcceptRace | ReloadPressureExit::MetadataFailure
    ) {
        SpawnPause::BeforeAcceptObserve
    } else {
        SpawnPause::AfterAcceptBeforeCommit
    });
    manager.set_spawn_test_gate(Some(gate.clone()));
    let cancel = CancellationToken::new();
    let task_manager = manager.clone();
    let task_id = first.agent_id.clone();
    let task_cancel = cancel.clone();
    let mut task = tokio::spawn(async move {
        task_manager
            .send_message(
                &task_id,
                "accepted-reload".into(),
                SubagentDelivery::Queue,
                &task_cancel,
            )
            .await
    });
    if exit == ReloadPressureExit::Unaccepted {
        tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
            .await
            .expect("real reload before submit");
        let usage = budget.snapshot();
        let pressure = budget
            .try_reserve(
                if items_full {
                    usage.max_items - usage.items
                } else {
                    0
                },
                if bytes_full {
                    usage.max_bytes - usage.bytes
                } else {
                    0
                },
            )
            .unwrap();
        gate.release.notify_one();
        let result = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            result,
            Err(SubagentError::Runtime("content budget exceeded".into())),
            "prepay rejects before actual Cmd send"
        );
        let row = manager.lookup(&first.agent_id).unwrap();
        assert_eq!(
            row.submission_id.as_deref(),
            Some(first.submission_id.as_str())
        );
        assert_eq!(row.status, SubagentStatus::Completed);
        assert!(!row.resident && row.reloadable);
        assert!(!std::fs::read_to_string(row.session_path.unwrap())
            .unwrap()
            .contains("accepted-reload"));
        assert!(fixture.handle.hub().notices.claim().0.is_empty());
        assert_eq!(manager.shared.live.load(Ordering::SeqCst), 0);
        drop(pressure);
        manager.set_spawn_test_gate(None);
        manager.shutdown().await.unwrap();
        assert_eq!(resident_budget.snapshot().items, 0);
        child_histories.lock().unwrap().clear();
        children.lock().unwrap().clear();
        parent_release.notify_one();
        tokio::time::timeout(Duration::from_secs(3), open.completion)
            .await
            .unwrap()
            .unwrap();
        drop((manager, factory, parent));
        fixture.stop().await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), pump)
                .await
                .unwrap()
                .unwrap(),
            1
        );
        drop(admission);
        assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
        return;
    }
    tokio::time::timeout(Duration::from_secs(3), accept_hold.reached.notified())
        .await
        .expect("real child before acceptance");
    accept_hold.release.notify_one();
    tokio::time::timeout(Duration::from_secs(3), child_accepted.notified())
        .await
        .expect("real child accepted before start");
    tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
        .await
        .expect("reload observation gate");
    let accepted = manager.lookup(&first.agent_id).unwrap();
    assert!(std::fs::read_to_string(accepted.session_path.unwrap())
        .unwrap()
        .contains("accepted-reload"));
    let pump_result = if policy == ReloadPressurePolicy::ReceiverDrop {
        drop_events.cancel();
        let result = tokio::time::timeout(Duration::from_secs(3), &mut pump)
            .await
            .unwrap()
            .unwrap();
        assert!(manager
            .shared
            .parent
            .events
            .processing_admission()
            .is_none());
        assert!(Arc::ptr_eq(
            &manager.shared.parent.events.budget().unwrap(),
            &budget
        ));
        Some(result)
    } else {
        None
    };
    let usage = budget.snapshot();
    let pressure = budget
        .try_reserve(
            if items_full {
                usage.max_items - usage.items
            } else {
                0
            },
            if bytes_full {
                usage.max_bytes - usage.bytes
            } else {
                0
            },
        )
        .unwrap();
    if items_full {
        assert!(budget.try_reserve(1, 0).is_err());
    }
    if bytes_full {
        assert!(budget.try_reserve(0, 1).is_err());
    }
    if exit == ReloadPressureExit::Commit {
        manager.set_spawn_test_gate(None);
        gate.release.notify_one();
        let submission = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap()
            .expect("actual resident commit");
        let row = manager.lookup(&first.agent_id).unwrap();
        assert!(row.resident && row.reloadable);
        assert_eq!(row.submission_id.as_deref(), Some(submission.as_str()));
        let after = budget.snapshot();
        assert!(
            after.max_bytes - after.bytes
                >= notice_workspace_bound(first.agent_id.len(), submission.len(), 0),
            "successful resident commit releases the separate reload cancellation workspace"
        );
        assert!(after.items < after.max_items);
        assert!(
            fixture.handle.hub().notices.claim().0.is_empty(),
            "no uncommitted cancellation notice on commit"
        );
        drop(pressure);
        child_start_release.notify_one();
        manager.close_all().await.unwrap();
        manager.shutdown().await.unwrap();
        assert_eq!(resident_budget.snapshot().items, 0);
        child_histories.lock().unwrap().clear();
        children.lock().unwrap().clear();
        parent_release.notify_one();
        tokio::time::timeout(Duration::from_secs(3), open.completion)
            .await
            .unwrap()
            .unwrap();
        drop((manager, factory, parent));
        fixture.stop().await;
        let _ = tokio::time::timeout(Duration::from_secs(3), pump)
            .await
            .unwrap()
            .unwrap();
        drop(admission);
        assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
        return;
    }
    let hold = NoticePublishHold {
        persisted: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    };
    let persisted = hold.persisted.notified();
    let _release = NoticeTestReleases(vec![hold.release.clone(), gate.release.clone()]);
    manager.set_notice_publish_hold(Some(hold.clone()));
    fixture
        .handle
        .hub()
        .notice_failures
        .store(1, Ordering::SeqCst);
    let stopped = SpawnTestGate::new(SpawnPause::ReloadStoppedBeforeCancelledNotice);
    manager.set_spawn_test_gate(Some(stopped.clone()));
    let _stopped_release = NoticeTestReleases(vec![stopped.release.clone()]);
    let metadata_path = manager
        .shared
        .store
        .directory()
        .join(format!("{}.meta.json", first.agent_id));
    let metadata_backup = metadata_path.with_extension("reload-test-backup");
    if exit == ReloadPressureExit::MetadataFailure {
        std::fs::rename(&metadata_path, &metadata_backup).unwrap();
        std::fs::create_dir(&metadata_path).unwrap();
        gate.release.notify_one();
    } else if exit == ReloadPressureExit::CallerDrop {
        task.abort();
        assert!(tokio::time::timeout(Duration::from_secs(3), &mut task)
            .await
            .unwrap()
            .unwrap_err()
            .is_cancelled());
    } else {
        cancel.cancel();
    }
    child_start_release.notify_one();
    tokio::time::timeout(Duration::from_secs(3), stopped.entered.notified())
        .await
        .expect("actual reload child stopped before original cleanup notice");
    assert_eq!(
        resident_budget.snapshot().items,
        0,
        "original cleanup confirms actual child and writer before native terminal publication"
    );
    {
        let readers = child_histories.lock().unwrap();
        let (reader, actor) = readers.last().unwrap();
        assert!(actor.exited());
        assert!(
            chat::SessionWriteLease::acquire(&reader.path()).is_ok(),
            "independent chat observer cannot retain an unjoined writer"
        );
    }
    let reader = child_histories.lock().unwrap().last().unwrap().0.clone();
    assert!(reader.items().await.is_err());
    drop(reader);
    let submission = manager
        .lookup(&first.agent_id)
        .unwrap()
        .submission_id
        .unwrap();
    assert_ne!(submission, first.submission_id);
    if exit == ReloadPressureExit::MetadataFailure {
        std::fs::remove_dir(&metadata_path).unwrap();
        std::fs::rename(&metadata_backup, &metadata_path).unwrap();
    }
    assert_eq!(
        manager.shared.live.load(Ordering::SeqCst),
        1,
        "the original detached owner is still cleaning up"
    );
    let stopped_usage = budget.snapshot();
    let competing_pressure = budget
        .try_reserve(
            if items_full {
                stopped_usage.max_items - stopped_usage.items
            } else {
                0
            },
            if bytes_full {
                stopped_usage.max_bytes - stopped_usage.bytes
            } else {
                0
            },
        )
        .unwrap();
    if items_full {
        assert!(budget.try_reserve(1, 0).is_err());
    }
    if bytes_full {
        assert!(budget.try_reserve(0, 1).is_err());
    }
    stopped.release.notify_one();
    eprintln!("accepted reload exit={exit:?} pressure items={items_full} bytes={bytes_full} accepted={usage:?} stopped={stopped_usage:?}");
    if exit == ReloadPressureExit::CallerDrop {
        tokio::time::timeout(Duration::from_secs(3), persisted)
            .await
            .expect("detached reload must persist original Cancelled notice at full pressure");
    } else {
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::select! {
                _ = persisted => {},
                result = &mut task => panic!("accepted reload finished before its actual Cancelled notice persisted: {result:?}, row={:?}", manager.lookup(&first.agent_id)),
            }
        }).await.expect("accepted reload must reach actual notice persistence within the original deadline");
    }
    assert_eq!(
        fixture.handle.hub().notice_failures.load(Ordering::SeqCst),
        0,
        "real rejected first notice was retried"
    );
    if policy != ReloadPressurePolicy::Prepared {
        // At the native publish hold, the retry draft and callback remain
        // independent real allocations. Inspect original workspace credit
        // through actual admission's retained observation is unavailable after
        // receiver EOF; exact field-owner accounting is checked separately.
        assert!(manager
            .shared
            .parent
            .events
            .processing_admission()
            .is_none());
    }
    assert_ne!(
        manager.lookup(&first.agent_id).unwrap().status,
        SubagentStatus::Cancelled,
        "receipt has not announced yet"
    );
    assert!(fixture.handle.hub().notices.claim().0.is_empty());
    assert_eq!(
        manager.shared.live.load(Ordering::SeqCst),
        1,
        "native persistence/hold is not detached operation completion"
    );
    hold.release.notify_one();
    if exit != ReloadPressureExit::CallerDrop {
        let result = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
        if exit == ReloadPressureExit::MetadataFailure {
            assert!(
                matches!(result, Err(SubagentError::Persistence(_))),
                "original metadata failure: {result:?}"
            );
        } else {
            assert_eq!(result, Err(SubagentError::Cancelled));
        }
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        while manager.shared.live.load(Ordering::SeqCst) != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("original detached operation retired after native receipt");
    let row = manager.lookup(&first.agent_id).unwrap();
    assert_eq!(row.status, SubagentStatus::Cancelled);
    assert!(!row.resident && !row.reloadable);
    let receipts = fixture.handle.hub().notices.claim().0;
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].agent_id, first.agent_id);
    assert!(fixture.handle.hub().notices.claim().0.is_empty());
    drop((pressure, competing_pressure));
    let history = fixture.handle.items().await.unwrap();
    assert_eq!(history.iter().filter(|item| matches!(item, ConversationItem::SubagentNotice(n) if n.agent_id == first.agent_id && n.submission_id == submission && n.status == SubagentNoticeStatus::Cancelled && n.message == CANCELLED_BODY)).count(), 1);
    assert_eq!(
        receipts[0].seq,
        history
            .iter()
            .filter_map(|item| if let ConversationItem::SubagentNotice(n) = item {
                (n.submission_id == submission).then_some(n.notice_seq)
            } else {
                None
            })
            .next()
            .unwrap()
    );
    manager.set_spawn_test_gate(None);
    manager.shutdown().await.unwrap();
    assert_eq!(resident_budget.snapshot().items, 0);
    child_histories.lock().unwrap().clear();
    children.lock().unwrap().clear();
    parent_release.notify_one();
    tokio::time::timeout(Duration::from_secs(3), open.completion)
        .await
        .unwrap()
        .unwrap();
    drop((manager, factory, parent));
    fixture.stop().await;
    let terminals = match pump_result {
        Some(result) => result,
        None => tokio::time::timeout(Duration::from_secs(3), pump)
            .await
            .unwrap()
            .unwrap(),
    };
    assert_eq!(terminals, 1, "first committed child mirrored once; uncommitted reload uses its native cancellation receipt");
    drop(admission);
    assert!(
        budget.snapshot().bytes > 0,
        "actual history snapshot retains its copies"
    );
    drop(history);
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}

#[tokio::test]
async fn accepted_reload_preaccept_items_pressure() {
    for exit in [
        ReloadPressureExit::Cancel,
        ReloadPressureExit::CallerDrop,
        ReloadPressureExit::AcceptRace,
        ReloadPressureExit::MetadataFailure,
    ] {
        accepted_reload_pressure_case(true, false, exit, ReloadPressurePolicy::Prepared).await;
    }
}
#[tokio::test]
async fn accepted_reload_preaccept_bytes_pressure() {
    for exit in [
        ReloadPressureExit::Cancel,
        ReloadPressureExit::CallerDrop,
        ReloadPressureExit::AcceptRace,
        ReloadPressureExit::MetadataFailure,
    ] {
        accepted_reload_pressure_case(false, true, exit, ReloadPressurePolicy::Prepared).await;
    }
}
#[tokio::test]
async fn accepted_reload_preaccept_combined_pressure() {
    for exit in [
        ReloadPressureExit::Cancel,
        ReloadPressureExit::CallerDrop,
        ReloadPressureExit::AcceptRace,
        ReloadPressureExit::MetadataFailure,
    ] {
        accepted_reload_pressure_case(true, true, exit, ReloadPressurePolicy::Prepared).await;
    }
}

#[tokio::test]
async fn accepted_reload_preaccept_bare_reliable() {
    accepted_reload_pressure_case(
        true,
        true,
        ReloadPressureExit::Cancel,
        ReloadPressurePolicy::Reliable,
    )
    .await;
}
#[tokio::test]
async fn accepted_reload_preaccept_receiver_drop() {
    accepted_reload_pressure_case(
        true,
        true,
        ReloadPressureExit::CallerDrop,
        ReloadPressurePolicy::ReceiverDrop,
    )
    .await;
}

#[tokio::test]
async fn reload_notice_text_pays_after_actual_receiver_drop() {
    let fixture = Fixture::new().await;
    let budget = protocol::ContentBudget::new(32, 512 * 1024);
    let admission = crate::EventProcessingAdmission::new(budget.clone(), |_, _| {
        crate::EventProcessingEstimate {
            workspace_items: 0,
            workspace_bytes: 1024,
            retained_growth: 0,
        }
    })
    .unwrap();
    let parent = fixture
        .handle
        .event_sender()
        .unwrap()
        .frozen_test_sender()
        .unwrap()
        .with_policy(crate::EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
    let events = fixture.handle.subscribe().unwrap();
    let bound = notice_workspace_bound(2, 3, 0);
    let workspace = admission.notice_workspace("aa", "seg").unwrap();
    drop(events); // Real receiver Drop downgrades Prepared to Reliable.
    assert!(parent.downgrade().processing_admission().is_none());
    assert!(Arc::ptr_eq(&parent.budget().unwrap(), &budget));
    let mut paid = PaidNoticeText::copy(
        "aa",
        parent.downgrade().processing_admission(),
        Some(&workspace),
    )
    .unwrap();
    assert_eq!(paid.as_str(), "aa");
    let foreign_budget = protocol::ContentBudget::new(32, 4096);
    let foreign = protocol::ContentWorkspace::reserve(&foreign_budget, 32).unwrap();
    let original_bytes = budget.snapshot().bytes;
    let foreign_bytes = foreign_budget.snapshot().bytes;
    assert!(
        paid.owner.prepare_storage_from(1, Some(&foreign)).is_err(),
        "a sufficient old allocation cannot bypass ledger identity"
    );
    assert_eq!(budget.snapshot().bytes, original_bytes);
    assert_eq!(foreign_budget.snapshot().bytes, foreign_bytes);
    drop(foreign);
    assert_eq!(foreign_budget.snapshot().bytes, 0);
    let available = workspace.take(0, bound - paid.text.capacity()).unwrap();
    assert!(
        workspace.take(0, 1).is_err(),
        "actual callback String must retain its own workspace claim after receiver EOF"
    );
    drop(available);
    drop(paid);
    let restored = workspace
        .take(0, bound)
        .expect("actual String Drop returns exactly its claim");
    drop(restored);
    let last = PaidNoticeText::copy(
        "seg",
        parent.downgrade().processing_admission(),
        Some(&workspace),
    )
    .unwrap();
    drop((parent, workspace, admission));
    fixture.stop().await;
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, last.text.capacity()), "only the actual final String allocation remains after receiver, estimator, workspace and actor release");
    drop(last);
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}

#[tokio::test]
async fn accepted_reload_preaccept_resident_commit_releases_workspace() {
    accepted_reload_pressure_case(
        true,
        true,
        ReloadPressureExit::Commit,
        ReloadPressurePolicy::Prepared,
    )
    .await;
}
#[tokio::test]
async fn accepted_reload_preaccept_unaccepted_releases_workspace() {
    for (items, bytes) in [(true, false), (false, true), (true, true)] {
        accepted_reload_pressure_case(
            items,
            bytes,
            ReloadPressureExit::Unaccepted,
            ReloadPressurePolicy::Prepared,
        )
        .await;
    }
}

async fn uncommitted_writer_case(
    close_failure: bool,
    drop_close_waiter: bool,
    accepted_running: bool,
    drop_caller: bool,
    late_return: bool,
) {
    let parent_started = Arc::new(Notify::new());
    let parent_release = Arc::new(Notify::new());
    let fixture = Fixture::with_script_and_subagents(
        vec![sampler::ScriptedResponse::Gated {
            started: parent_started.clone(),
            release: parent_release.clone(),
            events: vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("parent done", vec![]),
            }],
        }],
        true,
    )
    .await;
    let _release_parent = NoticeTestReleases(vec![parent_release.clone()]);
    let resident = protocol::ContentBudget::new(16, 0);
    let observed = Arc::new(Mutex::new(None));
    let capture = observed.clone();
    let sampling_started = Arc::new(Notify::new());
    let sampling_release = Arc::new(Notify::new());
    let child_started = sampling_started.clone();
    let child_release = sampling_release.clone();
    let _release_sampling = NoticeTestReleases(vec![sampling_release]);
    let factory = ChildSessionFactory::new(
        fixture.handle.permission(),
        fixture.handle.file_op_lock().unwrap(),
        fixture.manager.shared.store.directory().to_owned(),
    )
    .with_resident_budget(Some(resident.clone()))
    .with_sampler_factory(move |_| {
        scripted_handle(vec![sampler::ScriptedResponse::Gated {
            started: child_started.clone(),
            release: child_release.clone(),
            events: Vec::new(),
        }])
        .0
    })
    .on_created(move |handle| {
        *capture.lock().unwrap() = Some((
            handle.fork_handle().unwrap().chat,
            handle.actor_exit_probe(),
            handle.session_path().to_owned(),
        ))
    });
    let boot = if close_failure && accepted_running {
        // A real, closed, readonly historical input is loaded through the
        // actual boot path; it does not represent a synthetic running actor.
        let history_path = fixture
            .manager
            .shared
            .store
            .directory()
            .join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.jsonl");
        let history = ChatStateHandle::spawn(history_path.clone(), "historical system".into())
            .await
            .unwrap();
        history.shutdown_history().await.unwrap();
        let now = utc_now();
        let record = SubagentRecord {
            history_only: true,
            version: 1,
            parent_session_id: fixture.handle.session_id(),
            depth: 1,
            created_at: now.clone(),
            updated_at: now,
            resident: false,
            reloadable: false,
            creation_config: fixture
                .manager
                .shared
                .parent
                .snapshot()
                .await
                .unwrap()
                .reload_spec,
            reload_failure: None,
            snapshot: SubagentSnapshot {
                agent_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                submission_id: None,
                status: SubagentStatus::Completed,
                resident: false,
                reloadable: false,
                message: None,
                result_truncated: false,
                session_path: Some(history_path.to_string_lossy().into_owned()),
                reload_failure: None,
                task_line: Some("historical only".into()),
                activity_name: None,
                activity_summary: None,
                segment_started_at: None,
                follow_up: None,
            },
        };
        fixture.manager.shared.store.write_record(&record).unwrap();
        SubagentBoot::load(fixture.handle.session_path(), &UnusedResolver)
            .await
            .unwrap()
    } else {
        SubagentBoot::empty(fixture.manager.shared.store.clone())
    };
    let manager = SubagentManager::new(
        SubagentParent::from_session(&fixture.handle, Arc::new(UnusedResolver)).unwrap(),
        factory,
        boot,
    );
    let open = fixture
        .handle
        .submit_prompt("hold parent checkpoint".into())
        .unwrap();
    open.accepted.await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(3), parent_started.notified())
        .await
        .unwrap();
    let gate = SpawnTestGate::new(if accepted_running {
        SpawnPause::AfterAcceptBeforeCommit
    } else if late_return {
        SpawnPause::BeforeFactoryReturn
    } else {
        SpawnPause::AfterActorCreated
    });
    manager.set_spawn_test_gate(Some(gate.clone()));
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let task_manager = manager.clone();
    let mut task = tokio::spawn(async move {
        task_manager
            .spawn("actual child attempt".into(), &task_cancel)
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
        .await
        .unwrap();
    if accepted_running {
        tokio::time::timeout(Duration::from_secs(3), sampling_started.notified())
            .await
            .expect("actual child sampler is running and gated");
    }
    let (observer, actor, path) = observed.lock().unwrap().take().unwrap();
    let writer = chat::arm_writer_pause_for_test(&path, chat::WriterPause::HistoryClose);
    struct ReleaseWriter(chat::WriterPauseGate);
    impl Drop for ReleaseWriter {
        fn drop(&mut self) {
            self.0.release();
        }
    }
    let writer = ReleaseWriter(writer);
    assert_eq!(resident.snapshot().items, 1);
    assert!(chat::SessionWriteLease::acquire(&path).is_err());
    if close_failure {
        chat::persist_fault::fail_history_close_for(path.clone());
    }
    if drop_caller {
        task.abort();
        assert!(tokio::time::timeout(Duration::from_secs(3), &mut task)
            .await
            .unwrap()
            .unwrap_err()
            .is_cancelled());
    } else {
        cancel.cancel();
    }
    // BeforeFactoryReturn follows the real handle handoff. Cancellation here
    // keeps the original reply pending until actual cleanup, unlike a factory
    // still blocked in HistoryBootstrap with no handle to hand off.
    let mut close = None;
    let mut old_receipt = None;
    let hold_report = if close_failure && !drop_close_waiter {
        Some(SpawnTestGate::new(SpawnPause::BeforeStopReplyConsume))
    } else {
        None
    };
    let _release_report = NoticeTestReleases(
        hold_report
            .iter()
            .map(|gate| gate.release.clone())
            .collect(),
    );
    if close_failure {
        let error = tokio::time::timeout(Duration::from_secs(3), &mut task)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(error, SubagentError::Runtime(ref error) if error.contains("injected history close sync failure")),
            "original cleanup error must reach its caller: {error:?}"
        );
        assert_eq!(resident.snapshot().items, 1);
        assert_eq!(manager.live_supervisors(), 1);
        {
            let state = manager.shared.state.lock().unwrap();
            assert_eq!(state.reserved, 1);
            assert_eq!(state.runtimes.len(), 1);
            let pending = state.runtimes.values().next().unwrap();
            assert!(pending.handle.is_some() && pending.stop_failed.is_some());
            old_receipt = pending.stop_rx.clone();
        }
        assert!(observer.items().await.is_ok());
        assert!(chat::SessionWriteLease::acquire(&path).is_err());
        if let Some(gate) = &hold_report {
            manager.set_spawn_test_gate(Some(gate.clone()));
        }
        let manager = manager.clone();
        close = Some(tokio::spawn(async move { manager.close_all().await }));
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::select! {
            _ = writer.0.wait_entered() => {},
            result = &mut task, if !close_failure && !drop_caller => panic!("uncommitted cleanup returned before actual writer close: {result:?}, actor_stopped={}, resident={:?}, writer_still_live={}", actor.exited(), resident.snapshot(), observer.items().await.is_ok()),
        }
    }).await.expect("original cleanup reaches real writer close");
    assert!(actor.exited());
    assert_eq!(resident.snapshot().items, 1);
    assert!(chat::SessionWriteLease::acquire(&path).is_err());
    assert_eq!(manager.live_supervisors(), 1);
    assert_eq!(manager.shared.state.lock().unwrap().reserved, 1);
    if drop_close_waiter {
        let task = close.as_mut().unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }
    writer.0.release();
    if !close_failure && !drop_caller {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err(),
            SubagentError::Cancelled
        );
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        while manager.live_supervisors() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    if close_failure && accepted_running {
        let associations = manager.associations(None).await.unwrap();
        let stopped = associations
            .entries
            .iter()
            .find(|entry| entry.history_path.as_deref() == Some(path.as_path()))
            .unwrap();
        assert_eq!(
            stopped.snapshot.status,
            SubagentStatus::Cancelled,
            "closed diagnostic owner cannot overlay a stale Running view"
        );
        assert!(!stopped.snapshot.resident && !stopped.cancellable);
        assert!(stopped.active_turn_id.is_none());
        let history = tokio::time::timeout(
            Duration::from_secs(3),
            manager.wait(10_000, &CancellationToken::new()),
        )
        .await
        .expect("only closed diagnostic runtimes cannot block the real historical-only fast path")
        .unwrap();
        assert!(!history.timed_out && !history.interrupted);
        assert!(history
            .updated
            .iter()
            .any(|update| update.agent_id == "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
    }
    if let Some(gate) = &hold_report {
        gate.release.notify_one();
    }
    if !drop_close_waiter {
        if let Some(close) = close {
            let error = tokio::time::timeout(Duration::from_secs(3), close)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
            assert!(
                matches!(error, SubagentError::Runtime(ref error) if error.contains("injected history close sync failure")),
                "explicit retry reports original cleanup diagnostic: {error:?}"
            );
        }
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        while manager.live_supervisors() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    if let Some(receipt) = old_receipt {
        assert!(
            matches!(receipt.borrow().result, Some(Ok(()))),
            "original watcher observes confirmed later retry"
        );
        assert!(
            original_stop_failure(&receipt).is_some(),
            "original failure survives actual retry"
        );
    }
    assert_eq!(resident.snapshot().items, 0);
    assert_eq!(manager.live_supervisors(), 0);
    assert_eq!(manager.shared.state.lock().unwrap().reserved, 0);
    let lease = chat::SessionWriteLease::acquire(&path)
        .expect("actual join releases same history lease despite independent observer clone");
    assert!(observer.items().await.is_err());
    drop(lease);
    manager.set_spawn_test_gate(None);
    if drop_close_waiter {
        let error = manager.shutdown().await.unwrap_err();
        assert!(
            matches!(error, SubagentError::Runtime(ref error) if error.contains("injected history close sync failure")),
            "unconsumed close diagnostics replay to the next actual parent consumer: {error:?}"
        );
    }
    manager.shutdown().await.unwrap();
    parent_release.notify_one();
    let _ = tokio::time::timeout(Duration::from_secs(3), open.completion)
        .await
        .unwrap()
        .unwrap();
    fixture.stop().await;
}

#[tokio::test]
async fn uncommitted_child_cleanup_waits_for_actual_writer_and_residency() {
    uncommitted_writer_case(false, false, false, false, false).await;
}
#[tokio::test]
async fn uncommitted_child_cleanup_retains_failed_writer_for_real_retry() {
    uncommitted_writer_case(true, false, false, false, false).await;
}
#[tokio::test]
async fn uncommitted_child_cleanup_retry_survives_close_waiter_drop() {
    uncommitted_writer_case(true, true, false, false, false).await;
}

#[tokio::test]
async fn accepted_running_child_cleanup_confirms_actual_writer_and_resident() {
    uncommitted_writer_case(false, false, true, false, false).await;
}
#[tokio::test]
async fn dropped_running_child_cleanup_confirms_actual_writer_and_resident() {
    uncommitted_writer_case(false, false, true, true, false).await;
}
#[tokio::test]
async fn cancelled_late_factory_return_confirms_actual_writer_and_resident() {
    uncommitted_writer_case(false, false, false, false, true).await;
}
#[tokio::test]
async fn dropped_late_factory_return_confirms_actual_writer_and_resident() {
    uncommitted_writer_case(false, false, false, true, true).await;
}

#[tokio::test]
async fn accepted_running_failure_preserves_closed_association_and_history_wait() {
    uncommitted_writer_case(true, false, true, false, false).await;
}

async fn bootstrap_cancel_case(
    reload: bool,
    drop_caller: bool,
    drop_manager: bool,
    late_failure: bool,
    fail_last_close: bool,
    keep_running_peer: bool,
) {
    let parent_started = Arc::new(Notify::new());
    let parent_release = Arc::new(Notify::new());
    let fixture = Fixture::with_script_and_subagents(
        vec![sampler::ScriptedResponse::Gated {
            started: parent_started.clone(),
            release: parent_release.clone(),
            events: vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("parent done", vec![]),
            }],
        }],
        true,
    )
    .await;
    let _release_parent = NoticeTestReleases(vec![parent_release.clone()]);
    let resident = protocol::ContentBudget::new(16, 0);
    let base_resident = usize::from(keep_running_peer);
    let peer_started = Arc::new(Notify::new());
    let peer_release = Arc::new(Notify::new());
    let _release_peer = NoticeTestReleases(vec![peer_release.clone()]);
    let start_peer = peer_started.clone();
    let release_peer = peer_release.clone();
    let sampler_count = AtomicUsize::new(0);
    let exclude_path = Arc::new(Mutex::new(None::<PathBuf>));
    let excluded = exclude_path.clone();
    let directory = fixture.manager.shared.store.directory().to_owned();
    let find_directory = directory.clone();
    let bootstrap = Arc::new(Mutex::new(None));
    let capture = bootstrap.clone();
    let arm = Arc::new(AtomicBool::new(!reload && !keep_running_peer));
    let should_arm = arm.clone();
    let child_observer = Arc::new(Mutex::new(None));
    let capture_observer = child_observer.clone();
    let armed = Arc::new(Notify::new());
    let notify_armed = armed.clone();
    let factory = ChildSessionFactory::new(
        fixture.handle.permission(),
        fixture.handle.file_op_lock().unwrap(),
        directory,
    )
    .with_resident_budget(Some(resident.clone()))
    .with_sampler_factory(move |_| {
        if keep_running_peer && sampler_count.fetch_add(1, Ordering::SeqCst) == 0 {
            return scripted_handle(vec![sampler::ScriptedResponse::Gated {
                started: start_peer.clone(),
                release: release_peer.clone(),
                events: vec![],
            }])
            .0;
        }
        scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
            sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("seed done", vec![]),
            },
        ])])
        .0
    })
    .on_created(move |handle| {
        *capture_observer.lock().unwrap() = Some(handle.fork_handle().unwrap().chat)
    })
    .with_turn_admission(move |_| {
        if !should_arm.load(Ordering::SeqCst) {
            return Ok(());
        }
        let path = std::fs::read_dir(&find_directory)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| {
                path.extension().is_some_and(|ext| ext == "jsonl")
                    && excluded.lock().unwrap().as_ref() != Some(path)
            })
            .unwrap();
        let gate = chat::arm_writer_pause_for_test(&path, chat::WriterPause::HistoryBootstrap);
        *capture.lock().unwrap() = Some((path, gate));
        notify_armed.notify_one();
        Ok(())
    });
    let manager = SubagentManager::new(
        SubagentParent::from_session(&fixture.handle, Arc::new(UnusedResolver)).unwrap(),
        factory,
        SubagentBoot::empty(fixture.manager.shared.store.clone()),
    );
    let mut events = fixture.handle.subscribe().unwrap();
    let pump = tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            if let SessionEvent::SubagentTranscript { written, .. } = event {
                events.finish_write();
                if let Some(written) = written {
                    written.confirm(crate::SubagentWriteStatus::Written);
                }
            } else {
                events.finish_write();
            }
        }
    });
    let open = fixture
        .handle
        .submit_prompt("hold parent checkpoint".into())
        .unwrap();
    open.accepted.await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(3), parent_started.notified())
        .await
        .unwrap();
    let peer = if keep_running_peer {
        let peer = manager
            .spawn("real running peer".into(), &CancellationToken::new())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), peer_started.notified())
            .await
            .unwrap();
        let path = PathBuf::from(
            manager
                .lookup(&peer.agent_id)
                .unwrap()
                .session_path
                .unwrap(),
        );
        *exclude_path.lock().unwrap() = Some(path.clone());
        let observer = child_observer.lock().unwrap().take().unwrap();
        arm.store(true, Ordering::SeqCst);
        Some((peer.agent_id, path, observer))
    } else {
        None
    };
    let target = if reload {
        let first = manager
            .spawn("real reload seed".into(), &CancellationToken::new())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while manager.lookup(&first.agent_id).unwrap().status != SubagentStatus::Completed {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        manager.close_all().await.unwrap();
        assert_eq!(resident.snapshot().items, base_resident);
        child_observer.lock().unwrap().take();
        arm.store(true, Ordering::SeqCst);
        Some(first.agent_id)
    } else {
        None
    };
    let original_taints = fixture.handle.open_checkpoint_taints().unwrap();
    let state = manager.shared.state.clone();
    let live = manager.shared.live.clone();
    let weak = Arc::downgrade(&manager.shared);
    let cancelled = SpawnTestGate::new(SpawnPause::CancelledFactoryBeforeHandoff);
    manager.set_spawn_test_gate(Some(cancelled.clone()));
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let task_manager = manager.clone();
    let mut task = tokio::spawn(async move {
        match target {
            Some(id) => task_manager
                .send_message(
                    &id,
                    "bootstrap cancel".into(),
                    SubagentDelivery::Queue,
                    &task_cancel,
                )
                .await
                .map(|_| ()),
            None => task_manager
                .spawn("bootstrap cancel".into(), &task_cancel)
                .await
                .map(|_| ()),
        }
    });
    tokio::time::timeout(Duration::from_secs(3), armed.notified())
        .await
        .unwrap();
    let (path, bootstrap) = bootstrap.lock().unwrap().take().unwrap();
    struct ReleaseBootstrap(chat::WriterPauseGate);
    impl Drop for ReleaseBootstrap {
        fn drop(&mut self) {
            self.0.release();
        }
    }
    let bootstrap = ReleaseBootstrap(bootstrap);
    let _release_cancel = NoticeTestReleases(vec![cancelled.release.clone()]);
    tokio::time::timeout(Duration::from_secs(3), bootstrap.0.wait_entered())
        .await
        .unwrap();
    assert_eq!(resident.snapshot().items, 1 + base_resident);
    assert!(chat::SessionWriteLease::acquire(&path).is_err());
    if drop_caller {
        task.abort();
        assert!(tokio::time::timeout(Duration::from_secs(3), &mut task)
            .await
            .unwrap()
            .unwrap_err()
            .is_cancelled());
    } else {
        cancel.cancel();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), &mut task)
                .await
                .expect("known pre-submit cancel responds while real bootstrap stays blocked")
                .unwrap(),
            Err(SubagentError::Cancelled)
        );
    }
    tokio::time::timeout(Duration::from_secs(3), cancelled.entered.notified())
        .await
        .unwrap();
    assert_eq!(
        resident.snapshot().items,
        1 + base_resident,
        "actual blocking bootstrap fd/lease still exists after cancellation is observed"
    );
    assert_eq!(manager.shared.state.lock().unwrap().reserved, 1);
    assert_eq!(manager.live_supervisors(), 1);
    assert!(chat::SessionWriteLease::acquire(&path).is_err());
    assert!(
        weak.upgrade().is_some(),
        "the actual detached worker still owns cleanup"
    );
    assert_eq!(
        fixture.handle.open_checkpoint_taints().unwrap(),
        original_taints,
        "pre-submit cancellation rolls back only its taint before the reply, while the actual bootstrap/slot remain owned"
    );
    if late_failure {
        let snapshot = SpawnTestGate::new(SpawnPause::AfterStopRuntimeSnapshot);
        manager.set_spawn_test_gate(Some(snapshot.clone()));
        let _release_snapshot = NoticeTestReleases(vec![snapshot.release.clone()]);
        let stop_manager = manager.clone();
        let stop = tokio::spawn(async move { stop_manager.shutdown().await });
        tokio::time::timeout(Duration::from_secs(3), snapshot.entered.notified())
            .await
            .unwrap();
        assert!(
            state.lock().unwrap().runtimes.is_empty(),
            "parent snapshot precedes real factory handoff"
        );
        chat::persist_fault::fail_history_close_for(path.clone());
        let closing = chat::arm_writer_pause_for_test(&path, chat::WriterPause::HistoryClose);
        struct ReleaseClose(chat::WriterPauseGate);
        impl Drop for ReleaseClose {
            fn drop(&mut self) {
                self.0.release();
            }
        }
        let closing = ReleaseClose(closing);
        cancelled.release.notify_one();
        bootstrap.0.release();
        tokio::time::timeout(Duration::from_secs(3), closing.0.wait_entered())
            .await
            .expect("late child retries actual first close failure");
        assert_eq!(resident.snapshot().items, 1 + base_resident);
        assert_eq!(live.load(Ordering::SeqCst), 1);
        assert!(chat::SessionWriteLease::acquire(&path).is_err());
        closing.0.release();
        tokio::time::timeout(Duration::from_secs(3), async {
            while live.load(Ordering::SeqCst) != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(resident.snapshot().items, base_resident);
        assert_eq!(state.lock().unwrap().reserved, 0);
        snapshot.release.notify_one();
        let error = tokio::time::timeout(Duration::from_secs(3), stop).await.unwrap().unwrap().expect_err("parent must report late first close failure even after actual successful retry/join");
        assert!(
            matches!(error, SubagentError::Runtime(ref error) if error.contains("injected history close sync failure")),
            "actual original diagnostic: {error:?}"
        );
        let observer = child_observer.lock().unwrap().take().unwrap();
        assert!(observer.items().await.is_err());
        assert!(chat::SessionWriteLease::acquire(&path).is_ok());
        manager.set_spawn_test_gate(None);
        manager.shutdown().await.unwrap();
        parent_release.notify_one();
        let _ = tokio::time::timeout(Duration::from_secs(3), open.completion)
            .await
            .unwrap()
            .unwrap();
        fixture.stop().await;
        tokio::time::timeout(Duration::from_secs(3), pump)
            .await
            .unwrap()
            .unwrap();
        return;
    }
    if fail_last_close {
        chat::persist_fault::fail_history_close_for(path.clone());
    }
    let manager = if drop_manager {
        drop(manager);
        None
    } else {
        Some(manager)
    };
    cancelled.release.notify_one();
    bootstrap.0.release();
    tokio::time::timeout(Duration::from_secs(3), async {
        while live.load(Ordering::SeqCst) != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("original background owner confirms final actor/writer stop");
    assert_eq!(
        fixture.handle.open_checkpoint_taints().unwrap(),
        original_taints
    );
    assert_eq!(resident.snapshot().items, base_resident);
    assert_eq!(state.lock().unwrap().reserved, 0);
    let observer = child_observer.lock().unwrap().take().unwrap();
    let lease = chat::SessionWriteLease::acquire(&path)
        .expect("same history lease after actual join with observer retained");
    assert!(observer.items().await.is_err());
    drop(lease);
    if let Some(manager) = manager {
        manager.set_spawn_test_gate(None);
        if let Some((id, path, observer)) = &peer {
            let live = manager.lookup(id).unwrap();
            assert_eq!(live.status, SubagentStatus::Running);
            assert!(live.resident);
            assert!(chat::SessionWriteLease::acquire(path).is_err());
            assert!(observer.items().await.is_ok());
        }
        manager.shutdown().await.unwrap();
        assert_eq!(resident.snapshot().items, 0);
        if let Some((_, path, observer)) = &peer {
            assert!(observer.items().await.is_err());
            assert!(chat::SessionWriteLease::acquire(path).is_ok());
        }
    }
    parent_release.notify_one();
    let _ = tokio::time::timeout(Duration::from_secs(3), open.completion)
        .await
        .unwrap()
        .unwrap();
    fixture.stop().await;
    tokio::time::timeout(Duration::from_secs(3), pump)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn cancelled_child_bootstrap_keeps_actual_resident_and_attempt_slot() {
    bootstrap_cancel_case(false, false, false, false, false, false).await;
}
#[tokio::test]
async fn dropped_child_bootstrap_keeps_actual_resident_and_attempt_slot() {
    bootstrap_cancel_case(false, true, false, false, false, false).await;
}
#[tokio::test]
async fn cancelled_reload_bootstrap_keeps_actual_resident_and_attempt_slot() {
    bootstrap_cancel_case(true, false, false, false, false, false).await;
}
#[tokio::test]
async fn dropped_reload_bootstrap_keeps_actual_resident_and_attempt_slot() {
    bootstrap_cancel_case(true, true, false, false, false, false).await;
}
#[tokio::test]
async fn dropped_last_manager_keeps_original_bootstrap_cleanup_owned() {
    bootstrap_cancel_case(false, true, true, false, false, false).await;
}

#[tokio::test]
async fn late_bootstrap_shutdown_preserves_actual_close_failure_after_join() {
    bootstrap_cancel_case(false, false, false, true, false, false).await;
}

#[tokio::test]
async fn bootstrap_cancel_preserves_real_running_peer_taint_and_owners() {
    bootstrap_cancel_case(false, false, false, false, false, true).await;
}

async fn two_blocked_bootstrap_cancellations_case(next_checkpoint: bool) {
    let parent_started = Arc::new(Notify::new());
    let parent_release = Arc::new(Notify::new());
    let script = || sampler::ScriptedResponse::Gated {
        started: parent_started.clone(),
        release: parent_release.clone(),
        events: vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant("parent done", vec![]),
        }],
    };
    let fixture = Fixture::with_script_and_subagents(vec![script(), script()], true).await;
    let _release_parent = NoticeTestReleases(vec![parent_release.clone()]);
    let resident = protocol::ContentBudget::new(16, 0);
    let directory = fixture.manager.shared.store.directory().to_owned();
    let find_directory = directory.clone();
    let bootstraps = Arc::new(Mutex::new(Vec::<(PathBuf, chat::WriterPauseGate)>::new()));
    let capture_bootstraps = bootstraps.clone();
    let observers = Arc::new(Mutex::new(Vec::new()));
    let capture_observers = observers.clone();
    let factory = ChildSessionFactory::new(
        fixture.handle.permission(),
        fixture.handle.file_op_lock().unwrap(),
        directory,
    )
    .with_resident_budget(Some(resident.clone()))
    .with_sampler_factory(|_| scripted_handle(Vec::new()).0)
    .with_turn_admission(move |_| {
        let mut held = capture_bootstraps.lock().unwrap();
        let path = std::fs::read_dir(&find_directory)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| {
                path.extension().is_some_and(|ext| ext == "jsonl")
                    && !held.iter().any(|(old, _)| old == path)
            })
            .unwrap();
        let gate = chat::arm_writer_pause_for_test(&path, chat::WriterPause::HistoryBootstrap);
        held.push((path, gate));
        Ok(())
    })
    .on_created(move |handle| {
        capture_observers
            .lock()
            .unwrap()
            .push(handle.fork_handle().unwrap().chat)
    });
    let manager = SubagentManager::new(
        SubagentParent::from_session(&fixture.handle, Arc::new(UnusedResolver)).unwrap(),
        factory,
        SubagentBoot::empty(fixture.manager.shared.store.clone()),
    );
    let mut events = fixture.handle.subscribe().unwrap();
    let pump = tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            events.finish_write();
            if let SessionEvent::SubagentTranscript {
                written: Some(written),
                ..
            } = event
            {
                written.confirm(crate::SubagentWriteStatus::Written);
            }
        }
    });
    let mut open = fixture
        .handle
        .submit_prompt("original checkpoint".into())
        .unwrap();
    open.accepted.await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(3), parent_started.notified())
        .await
        .unwrap();
    let cancelled = SpawnTestGate::new(SpawnPause::CancelledFactoryBeforeHandoff);
    manager.set_spawn_test_gate(Some(cancelled.clone()));
    let _release_cancel = NoticeTestReleases(vec![cancelled.release.clone()]);
    let mut tasks = Vec::new();
    let mut cancels = Vec::new();
    for index in 0..2 {
        let cancel = CancellationToken::new();
        cancels.push(cancel.clone());
        let manager = manager.clone();
        tasks.push(tokio::spawn(async move {
            manager.spawn(format!("blocked-{index}"), &cancel).await
        }));
        tokio::time::timeout(Duration::from_secs(3), async {
            while bootstraps.lock().unwrap().len() != index + 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    struct ReleaseBootstraps(Vec<(PathBuf, chat::WriterPauseGate)>);
    impl Drop for ReleaseBootstraps {
        fn drop(&mut self) {
            for (_, gate) in &self.0 {
                gate.release();
            }
        }
    }
    let bootstraps = ReleaseBootstraps(std::mem::take(&mut *bootstraps.lock().unwrap()));
    for (path, gate) in &bootstraps.0 {
        tokio::time::timeout(Duration::from_secs(3), gate.wait_entered())
            .await
            .unwrap();
        assert!(chat::SessionWriteLease::acquire(path).is_err());
    }
    for (index, (cancel, task)) in cancels.into_iter().zip(tasks).enumerate() {
        cancel.cancel();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(3), task)
                .await
                .unwrap()
                .unwrap(),
            Err(SubagentError::Cancelled)
        ));
        assert_eq!(resident.snapshot().items, 2);
        {
            let state = manager.shared.state.lock().unwrap();
            assert_eq!(state.reserved, 2);
            assert_eq!(state.cancelled_before_submit, index + 1);
        }
        assert_eq!(manager.live_supervisors(), 2);
        if index == 0 {
            assert!(
                !fixture.handle.open_checkpoint_taints().unwrap().is_empty(),
                "the other original Attempt can still submit"
            );
            if next_checkpoint {
                parent_release.notify_one();
                open.completion.await.unwrap();
                open = fixture
                    .handle
                    .submit_prompt("next checkpoint".into())
                    .unwrap();
                open.accepted.await.unwrap().unwrap();
                tokio::time::timeout(Duration::from_secs(3), parent_started.notified())
                    .await
                    .unwrap();
                assert!(!fixture.handle.open_checkpoint_taints().unwrap().is_empty());
            }
        } else {
            assert!(fixture.handle.open_checkpoint_taints().unwrap().is_empty(), "both original Attempts are known unable to submit, while both actual bootstraps remain owned");
        }
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        while cancelled.entered_count.load(Ordering::SeqCst) != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    cancelled.release.notify_waiters();
    for (_, gate) in &bootstraps.0 {
        gate.release();
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        while manager.live_supervisors() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(resident.snapshot().items, 0);
    {
        let state = manager.shared.state.lock().unwrap();
        assert_eq!(state.reserved, 0);
        assert_eq!(state.cancelled_before_submit, 0);
    }
    assert!(fixture.handle.open_checkpoint_taints().unwrap().is_empty());
    let observers = std::mem::take(&mut *observers.lock().unwrap());
    assert_eq!(observers.len(), 2);
    for observer in &observers {
        assert!(observer.items().await.is_err());
    }
    for (path, _) in &bootstraps.0 {
        assert!(chat::SessionWriteLease::acquire(path).is_ok());
    }
    manager.set_spawn_test_gate(None);
    manager.shutdown().await.unwrap();
    parent_release.notify_one();
    open.completion.await.unwrap();
    fixture.stop().await;
    tokio::time::timeout(Duration::from_secs(3), pump)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn two_blocked_bootstrap_cancellations_release_only_their_taint() {
    two_blocked_bootstrap_cancellations_case(false).await;
}
#[tokio::test]
async fn two_blocked_bootstrap_cancellations_preserve_checkpoint_identity() {
    two_blocked_bootstrap_cancellations_case(true).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CloseReportMode {
    Direct,
    Concurrent,
    DropUnconsumed,
}

async fn two_uncommitted_failure_case(mode: CloseReportMode) {
    let parent_started = Arc::new(Notify::new());
    let parent_release = Arc::new(Notify::new());
    let fixture = Fixture::with_script_and_subagents(
        vec![sampler::ScriptedResponse::Gated {
            started: parent_started.clone(),
            release: parent_release.clone(),
            events: vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("parent done", vec![]),
            }],
        }],
        true,
    )
    .await;
    let _parent_release = NoticeTestReleases(vec![parent_release.clone()]);
    let resident = protocol::ContentBudget::new(16, 0);
    let observed = Arc::new(Mutex::new(Vec::new()));
    let capture = observed.clone();
    let factory = ChildSessionFactory::new(
        fixture.handle.permission(),
        fixture.handle.file_op_lock().unwrap(),
        fixture.manager.shared.store.directory().to_owned(),
    )
    .with_resident_budget(Some(resident.clone()))
    .with_sampler_factory(|_| scripted_handle(Vec::new()).0)
    .on_created(move |handle| {
        capture.lock().unwrap().push((
            handle.session_path().to_owned(),
            handle.fork_handle().unwrap().chat,
        ))
    });
    let manager = SubagentManager::new(
        SubagentParent::from_session(&fixture.handle, Arc::new(UnusedResolver)).unwrap(),
        factory,
        SubagentBoot::empty(fixture.manager.shared.store.clone()),
    );
    let open = fixture
        .handle
        .submit_prompt("hold parent checkpoint".into())
        .unwrap();
    open.accepted.await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(3), parent_started.notified())
        .await
        .unwrap();
    let gate = SpawnTestGate::new(SpawnPause::AfterActorCreated);
    manager.set_spawn_test_gate(Some(gate.clone()));
    let mut tasks = Vec::new();
    let mut cancels = Vec::new();
    for index in 0..2 {
        let manager = manager.clone();
        let cancel = CancellationToken::new();
        cancels.push(cancel.clone());
        tasks.push(tokio::spawn(async move {
            manager.spawn(format!("owned-{index}"), &cancel).await
        }));
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        while gate.entered_count.load(Ordering::SeqCst) != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let mut children = observed.lock().unwrap().drain(..).collect::<Vec<_>>();
    children.sort_by(|a, b| a.0.cmp(&b.0));
    for ((path, _), message) in children.iter().zip([
        "distinct child A close failure",
        "distinct child B close failure",
    ]) {
        chat::persist_fault::fail_history_close_with_message_for(path.clone(), message);
    }
    for cancel in cancels {
        cancel.cancel();
    }
    for task in tasks {
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(3), task)
                .await
                .unwrap()
                .unwrap(),
            Err(SubagentError::Runtime(_))
        ));
    }
    let (watchers, ids) = {
        let state = manager.shared.state.lock().unwrap();
        (
            state
                .runtimes
                .values()
                .map(|r| r.stop_rx.clone().unwrap())
                .collect::<Vec<_>>(),
            state.runtimes.keys().cloned().collect::<Vec<_>>(),
        )
    };
    // The actual old receivers stay deliberately unpolled until both retries
    // and physical joins complete; a latest-value watch alone loses their Err.
    let mut reports = Vec::new();
    if mode == CloseReportMode::Direct {
        reports.push(manager.close_all().await);
    } else {
        struct ReleaseWriters(Vec<chat::WriterPauseGate>);
        impl Drop for ReleaseWriters {
            fn drop(&mut self) {
                for gate in &self.0 {
                    gate.release();
                }
            }
        }
        let writers = ReleaseWriters(
            children
                .iter()
                .map(|(path, _)| {
                    chat::arm_writer_pause_for_test(path, chat::WriterPause::HistoryClose)
                })
                .collect(),
        );
        let consume = SpawnTestGate::new(SpawnPause::BeforeStopReplyConsume);
        let sent = SpawnTestGate::new(SpawnPause::AfterStopReplySent);
        let _release_reports =
            NoticeTestReleases(vec![consume.release.clone(), sent.release.clone()]);
        manager.set_spawn_test_gate(Some(consume.clone()));
        let count = if mode == CloseReportMode::Concurrent {
            2
        } else {
            1
        };
        let mut closes = Vec::new();
        for _ in 0..count {
            let manager = manager.clone();
            closes.push(tokio::spawn(async move { manager.close_all().await }));
        }
        tokio::time::timeout(Duration::from_secs(3), async {
            while consume.entered_count.load(Ordering::SeqCst) != count {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        for writer in &writers.0 {
            tokio::time::timeout(Duration::from_secs(3), writer.wait_entered())
                .await
                .unwrap();
        }
        assert_eq!(resident.snapshot().items, 2);
        assert_eq!(manager.live_supervisors(), 2);
        manager.set_spawn_test_gate(Some(sent.clone()));
        for writer in &writers.0 {
            writer.release();
        }
        tokio::time::timeout(Duration::from_secs(3), async {
            while sent.entered_count.load(Ordering::SeqCst) != count {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("actual stop replies sent into unconsumed original oneshots");
        assert_eq!(resident.snapshot().items, 0);
        assert_eq!(manager.live_supervisors(), 0);
        assert_eq!(
            manager.shared.stop_workers.load(Ordering::SeqCst),
            count,
            "sent stop replies still have their actual worker owners"
        );
        {
            let state = manager.shared.state.lock().unwrap();
            assert_eq!(state.reserved, 0);
            assert_eq!(state.runtimes.len(), 2);
            assert!(state
                .runtimes
                .values()
                .all(|r| r.physically_stopped() && r.pending_diagnostics()));
        }
        if mode == CloseReportMode::DropUnconsumed {
            let close = closes.pop().unwrap();
            close.abort();
            assert!(close.await.unwrap_err().is_cancelled());
            assert!(manager
                .shared
                .state
                .lock()
                .unwrap()
                .runtimes
                .values()
                .all(Resident::pending_diagnostics));
        } else {
            consume.release.notify_waiters();
            for close in closes {
                reports.push(
                    tokio::time::timeout(Duration::from_secs(3), close)
                        .await
                        .unwrap()
                        .unwrap(),
                );
            }
        }
        sent.release.notify_waiters();
        manager.set_spawn_test_gate(None);
        tokio::time::timeout(Duration::from_secs(3), async {
            while manager.shared.stop_workers.load(Ordering::SeqCst) != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("actual sent-reply workers must exit");
        if mode == CloseReportMode::DropUnconsumed {
            reports.push(manager.close_all().await);
        }
    }
    for report in reports {
        let error = match report.unwrap_err() {
            SubagentError::Runtime(error) => error,
            error => panic!("original cleanup diagnostic variant: {error:?}"),
        };
        for id in &ids {
            assert!(error.contains(id));
        }
        assert!(
            error.contains("distinct child A close failure")
                && error.contains("distinct child B close failure")
        );
    }

    assert_eq!(resident.snapshot().items, 0);
    assert_eq!(manager.live_supervisors(), 0);
    assert_eq!(manager.shared.state.lock().unwrap().reserved, 0);
    for (path, observer) in &children {
        assert!(chat::SessionWriteLease::acquire(path).is_ok());
        assert!(observer.items().await.is_err());
    }
    for watcher in watchers {
        assert!(original_stop_failure(&watcher).is_some(), "a slow original watcher must retain its own first actual error after later successful join");
    }
    manager.close_all().await.unwrap();
    if mode == CloseReportMode::Direct {
        for index in 0..17 {
            let pause = SpawnTestGate::new(SpawnPause::AfterActorCreated);
            manager.set_spawn_test_gate(Some(pause.clone()));
            let cancel = CancellationToken::new();
            let task_cancel = cancel.clone();
            let task_manager = manager.clone();
            let task = tokio::spawn(async move {
                task_manager
                    .spawn(format!("repeat-{index}"), &task_cancel)
                    .await
            });
            tokio::time::timeout(Duration::from_secs(3), pause.entered.notified())
                .await
                .unwrap();
            let (path, observer) = observed.lock().unwrap().pop().unwrap();
            cancel.cancel();
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(3), task)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap_err(),
                SubagentError::Cancelled
            );
            assert_eq!(
                resident.snapshot().items,
                0,
                "repeated operations cannot exhaust the same real 16-slot budget"
            );
            assert_eq!(manager.live_supervisors(), 0);
            assert_eq!(manager.shared.state.lock().unwrap().reserved, 0);
            assert!(chat::SessionWriteLease::acquire(&path).is_ok());
            assert!(observer.items().await.is_err());
        }
    }
    manager.set_spawn_test_gate(None);
    manager.shutdown().await.unwrap();
    parent_release.notify_one();
    let _ = tokio::time::timeout(Duration::from_secs(3), open.completion)
        .await
        .unwrap()
        .unwrap();
    fixture.stop().await;
}

#[tokio::test]
async fn two_uncommitted_failures_survive_slow_watchers_and_parent_close() {
    two_uncommitted_failure_case(CloseReportMode::Direct).await;
}
#[tokio::test]
async fn two_uncommitted_failures_survive_concurrent_parent_closes() {
    two_uncommitted_failure_case(CloseReportMode::Concurrent).await;
}
#[tokio::test]
async fn two_uncommitted_failures_survive_sent_unconsumed_reply_drop() {
    two_uncommitted_failure_case(CloseReportMode::DropUnconsumed).await;
}

#[tokio::test]
async fn dropped_last_manager_recovers_actual_once_failed_history_close() {
    bootstrap_cancel_case(false, true, true, false, true, false).await;
}

struct PendingDiscoveryRead {
    entered: Arc<Notify>,
    release: Arc<Notify>,
    active: Arc<AtomicUsize>,
}
#[async_trait]
impl tools::FileBackend for PendingDiscoveryRead {
    fn authority(&self) -> String {
        "controlled-discovery-authority".into()
    }
    async fn resolve(
        &self,
        _path: &Path,
        _intent: tools::FileIntent,
        op: &tools::BackendOperationContext,
    ) -> Result<tools::PathIdentity, tools::BackendError> {
        struct Active(Arc<AtomicUsize>);
        impl Drop for Active {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        self.active.fetch_add(1, Ordering::SeqCst);
        let _active = Active(self.active.clone());
        self.entered.notify_one();
        tokio::select! { _ = self.release.notified() => {}, _ = op.cancel.cancelled() => {} }
        Err(tools::BackendError::cancelled())
    }
    async fn read_text(
        &self,
        _: &tools::PathIdentity,
        _: &tools::BackendOperationContext,
    ) -> Result<tools::TextSnapshot, tools::BackendError> {
        Err(tools::BackendError::io(
            "unexpected resolved discovery read",
        ))
    }
    async fn write_text(
        &self,
        _: &tools::PathIdentity,
        _: &str,
        _: tools::WritePrecondition,
        _: &tools::BackendOperationContext,
    ) -> Result<tools::WriteReceipt, tools::BackendError> {
        Err(tools::BackendError::io("discovery is read only"))
    }
    async fn read_binary(
        &self,
        _: &tools::PathIdentity,
        _: &tools::BackendOperationContext,
    ) -> Result<Vec<u8>, tools::BackendError> {
        Err(tools::BackendError::io("unexpected discovery binary read"))
    }
    async fn list_dir(
        &self,
        _: &tools::PathIdentity,
        _: &tools::BackendOperationContext,
    ) -> Result<Vec<tools::DirectoryEntry>, tools::BackendError> {
        Err(tools::BackendError::io(
            "unexpected resolved discovery directory",
        ))
    }
}

#[tokio::test]
async fn cancellable_discovery_does_not_wait_for_unstarted_bootstrap() {
    let parent_started = Arc::new(Notify::new());
    let parent_release = Arc::new(Notify::new());
    let fixture = Fixture::with_script_and_subagents(
        vec![sampler::ScriptedResponse::Gated {
            started: parent_started.clone(),
            release: parent_release.clone(),
            events: vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("parent done", vec![]),
            }],
        }],
        true,
    )
    .await;
    let _parent_release = NoticeTestReleases(vec![parent_release.clone()]);
    let resident = protocol::ContentBudget::new(16, 0);
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let active = Arc::new(AtomicUsize::new(0));
    let files = Arc::new(PendingDiscoveryRead {
        entered: entered.clone(),
        release: release.clone(),
        active: active.clone(),
    });
    let workspace = protocol::WorkspaceIdentity::new(
        "prebootstrap-discovery".into(),
        fixture._dir.path().to_owned(),
        vec![],
    )
    .unwrap();
    let inherited = crate::SessionInheritance {
        authorized_workspace: Some(workspace.clone()),
        workspace,
        backends: crate::ToolBackends {
            files: files.clone(),
            discovery_files: files,
            commands: Arc::new(tools::NativeCommandBackend::new()),
        },
        budget: None,
        discovery: None,
        interaction: None,
    };
    let created = Arc::new(AtomicUsize::new(0));
    let count = created.clone();
    let factory = ChildSessionFactory::new(
        fixture.handle.permission(),
        fixture.handle.file_op_lock().unwrap(),
        fixture.manager.shared.store.directory().to_owned(),
    )
    .with_resident_budget(Some(resident.clone()))
    .with_inherited(inherited)
    .with_sampler_factory(|_| scripted_handle(Vec::new()).0)
    .on_created(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
    });
    let manager = SubagentManager::new(
        SubagentParent::from_session(&fixture.handle, Arc::new(UnusedResolver)).unwrap(),
        factory,
        SubagentBoot::empty(fixture.manager.shared.store.clone()),
    );
    let open = fixture
        .handle
        .submit_prompt("hold parent checkpoint".into())
        .unwrap();
    open.accepted.await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(3), parent_started.notified())
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let task_manager = manager.clone();
    let task = tokio::spawn(async move {
        task_manager
            .spawn("cancel during remote discovery".into(), &task_cancel)
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), entered.notified())
        .await
        .unwrap();
    assert_eq!(active.load(Ordering::SeqCst), 1);
    assert_eq!(resident.snapshot().items, 1);
    cancel.cancel();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("no background bootstrap means original discovery is still cancellable")
            .unwrap()
            .unwrap_err(),
        SubagentError::Cancelled
    );
    assert_eq!(active.load(Ordering::SeqCst), 0);
    assert_eq!(created.load(Ordering::SeqCst), 0);
    assert_eq!(resident.snapshot().items, 0);
    assert_eq!(manager.live_supervisors(), 0);
    assert_eq!(manager.shared.state.lock().unwrap().reserved, 0);
    for entry in std::fs::read_dir(manager.shared.store.directory())
        .unwrap()
        .filter_map(Result::ok)
    {
        if entry.path().extension().is_some_and(|ext| ext == "jsonl") {
            assert_eq!(std::fs::metadata(entry.path()).unwrap().len(), 0);
            assert!(chat::SessionWriteLease::acquire(&entry.path()).is_ok());
        }
    }
    manager.shutdown().await.unwrap();
    release.notify_one();
    parent_release.notify_one();
    let _ = tokio::time::timeout(Duration::from_secs(3), open.completion)
        .await
        .unwrap()
        .unwrap();
    fixture.stop().await;
}

async fn native_child_existing_watch_case(
    failed_before_bind: bool,
    blocked_bind: bool,
    slow_waiter: bool,
) {
    const FAILURE: &str = "legacy native close failure";
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let _release_parent = NoticeTestReleases(vec![release.clone()]);
    let fixture = Fixture::with_script_and_subagents(
        vec![sampler::ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("parent done", vec![]),
            }],
        }],
        true,
    )
    .await;
    let resident = protocol::ContentBudget::new(16, 0);
    let observed = Arc::new(Mutex::new(None));
    let capture = observed.clone();
    let factory = ChildSessionFactory::new(
        fixture.handle.permission(),
        fixture.handle.file_op_lock().unwrap(),
        fixture.manager.shared.store.directory().to_owned(),
    )
    .with_resident_budget(Some(resident.clone()))
    .with_sampler_factory(|_| {
        scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
            sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("child done", vec![]),
            },
        ])])
        .0
    })
    .on_created(move |handle| {
        *capture.lock().unwrap() = Some((
            handle.fork_handle().unwrap().chat,
            handle.actor_exit_probe(),
            handle.session_path().to_owned(),
        ));
    });
    let manager = SubagentManager::new(
        SubagentParent::from_session(&fixture.handle, Arc::new(UnusedResolver)).unwrap(),
        factory,
        SubagentBoot::empty(fixture.manager.shared.store.clone()),
    );
    let mut events = fixture.handle.subscribe().unwrap();
    let stop = CancellationToken::new();
    let receiver_stop = stop.clone();
    let pump = tokio::spawn(async move {
        while let Some(event) =
            tokio::select! { _ = receiver_stop.cancelled() => None, event = events.recv() => event }
        {
            events.finish_write();
            if let SessionEvent::SubagentTranscript {
                written: Some(written),
                ..
            } = event
            {
                written.confirm(crate::SubagentWriteStatus::Written);
            }
        }
    });
    let parent = fixture
        .handle
        .submit_prompt("hold native parent checkpoint".into())
        .unwrap();
    parent.accepted.await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .unwrap();
    let child = manager
        .spawn("actual native child".into(), &CancellationToken::new())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while manager.lookup(&child.agent_id).unwrap().status != SubagentStatus::Completed {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("real native child completed and its notice persisted");
    let (chat, actor, path) = observed.lock().unwrap().take().unwrap();
    let original_watch = {
        let state = manager.shared.state.lock().unwrap();
        let funding = state
            .runtimes
            .get(&child.agent_id)
            .unwrap()
            .handle
            .as_ref()
            .unwrap()
            .stop_funding();
        assert!(
            funding.workspace().is_none(),
            "the original operation really began in legacy Native(None)"
        );
        let receiver = funding.channel.lock().unwrap().as_ref().unwrap().1.clone();
        receiver
    };
    assert_eq!(resident.snapshot().items, 1);
    if failed_before_bind {
        chat::persist_fault::fail_history_close_with_message_for(path.clone(), FAILURE);
        let native = manager
            .close_all()
            .await
            .expect_err("a real original native failure precedes binding");
        assert!(matches!(native, SubagentError::Runtime(_)));
    }
    let prior_source = original_watch
        .borrow()
        .first_error
        .as_ref()
        .and_then(|error| error.error.diagnostic())
        .cloned();
    let budget = protocol::ContentBudget::new(usize::MAX / 4, 512 * 1024 * 1024);
    let sender = fixture
        .handle
        .event_sender()
        .unwrap()
        .frozen_test_sender()
        .unwrap()
        .with_policy(crate::EventDeliveryPolicy::Reliable(budget.clone()));
    assert!(Arc::ptr_eq(
        &manager.shared.parent.events.budget().unwrap(),
        &budget
    ));
    if blocked_bind {
        let gate = SpawnTestGate::new(SpawnPause::AfterStopRuntimeSnapshot);
        let _release_snapshot = NoticeTestReleases(vec![gate.release.clone()]);
        manager.set_spawn_test_gate(Some(gate.clone()));
        let pending_manager = manager.clone();
        let pending = tokio::spawn(async move { pending_manager.close_all_owned().await });
        tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
            .await
            .unwrap();
        let current = budget.snapshot();
        // Explicit same-ledger test pressure starts after the actual report
        // channel/snapshot owners, at the real pre-cleanup handoff.
        let pressure = budget
            .try_reserve(
                current.max_items - current.items,
                current.max_bytes - current.bytes,
            )
            .unwrap();
        assert_eq!(budget.snapshot().items, current.max_items);
        assert_eq!(budget.snapshot().bytes, current.max_bytes);
        gate.release.notify_one();
        let rejected = tokio::time::timeout(Duration::from_secs(3), pending)
            .await
            .unwrap()
            .unwrap()
            .expect_err("full actual handoff is rejected");
        assert!(matches!(rejected, tools::OwnedSubagentError::Quota(_)));
        assert!(
            !actor.exited(),
            "failed handoff did not begin actor shutdown"
        );
        assert_eq!(resident.snapshot().items, 1);
        assert!(chat::SessionWriteLease::acquire(&path).is_err());
        assert_eq!(
            original_watch.borrow().first_error.is_some(),
            failed_before_bind,
            "admission failure neither consumes an original diagnostic nor invents one"
        );
        drop(rejected);
        drop(pressure);
        manager.set_spawn_test_gate(None);
    }
    chat::persist_fault::fail_history_close_with_message_for(path.clone(), FAILURE);
    let mut original_ticket = None;
    let first = if slow_waiter {
        let (_, ticket) = begin_stop(&manager.shared, child.agent_id.clone()).await;
        let error = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(Err(error)) = original_watch.borrow().result() {
                    break error;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the real first close publishes its error before retry");
        original_ticket = Some(ticket);
        error.into_native()
    } else {
        manager
            .close_all()
            .await
            .expect_err("real first writer close fails after the original policy transition")
    };
    assert!(
        matches!(&first, SubagentError::Runtime(message) if message.contains(&child.agent_id) && message.contains(FAILURE))
    );
    drop(first);
    assert_eq!(resident.snapshot().items, 1);
    assert!(chat::SessionWriteLease::acquire(&path).is_err());
    let original_source_paid = original_watch
        .borrow()
        .first_error
        .as_ref()
        .and_then(|error| error.error.diagnostic())
        .is_some_and(|source| source.belongs_to(&budget));
    let original_identity = prior_source.as_ref().is_none_or(|prior| {
        original_watch
            .borrow()
            .first_error
            .as_ref()
            .and_then(|error| error.error.diagnostic())
            .is_some_and(|current| current.same_source(prior))
    });
    let actual_failures = {
        let receipt = original_watch.borrow();
        match (
            receipt.first_error.as_ref(),
            receipt
                .result
                .as_ref()
                .and_then(|result| result.as_ref().err()),
        ) {
            (Some(first), Some(last)) if !first.error.same_source(&last.error) => 2,
            (Some(_), _) => 1,
            _ => 0,
        }
    };
    // Finish real recovery before asserting the ownership RED, including when
    // the first original watcher was incorrectly replaced or never funded.
    let second = manager.close_all().await;
    assert!(
        second.is_err(),
        "the original first failure remains observable on explicit retry"
    );
    drop(second);
    manager.close_all().await.unwrap();
    assert!(actor.exited());
    assert_eq!(resident.snapshot().items, 0);
    assert!(chat::SessionWriteLease::acquire(&path).is_ok());
    let slow_observed_original_error = match original_ticket {
        Some(ticket) => wait_ticket(ticket).await.is_err(),
        None => true,
    };
    drop(chat);
    release.notify_one();
    parent.completion.await.unwrap();
    stop.cancel();
    pump.await.unwrap();
    drop(sender);
    drop(manager);
    drop(prior_source);
    fixture.stop().await;
    let held = budget.snapshot();
    let original_message = original_stop_failure(&original_watch);
    drop(original_watch);
    let retired = budget.snapshot();
    eprintln!("native-existing-source prior_failure={failed_before_bind} paid={original_source_paid} original_identity={original_identity} failures={actual_failures} original_watch_error={} held_items={} held_bytes={} final_items={} final_bytes={}",
        original_message.is_some(), held.items, held.bytes, retired.items, retired.bytes);
    assert!(
        original_message
            .as_deref()
            .is_some_and(|message| message.contains(FAILURE)),
        "the same pretransition watch receives the actual first error"
    );
    assert_eq!((retired.items, retired.bytes), (0, 0));
    assert!(
        original_identity,
        "the actual original source node is not replaced during same-ledger admission"
    );
    assert!(slow_observed_original_error, "the original slow stop waiter cannot observe a later retry's success instead of its actual first error");
    assert_eq!(
        actual_failures,
        if failed_before_bind { 2 } else { 1 },
        "distinct real IO failures with identical text are retained separately"
    );
    assert!(original_source_paid && held.items >= 2 && held.bytes > 0,
        "the original source and pre-existing watch remain paid on the actual new parent ledger until their last Drop");
}

#[tokio::test]
async fn native_child_existing_watch_binds_first_cleanup_error_to_new_parent_ledger() {
    native_child_existing_watch_case(false, false, false).await;
}
#[tokio::test]
async fn native_child_failed_existing_watch_binds_first_cleanup_error_to_new_parent_ledger() {
    native_child_existing_watch_case(true, false, false).await;
}

#[tokio::test]
async fn native_child_existing_watch_binds_after_real_full_ledger_rejection() {
    native_child_existing_watch_case(false, true, false).await;
}

#[test]
fn repeating_original_stop_source_keeps_other_unacknowledged_diagnostics() {
    // This is the native collector's real source identity contract, independent
    // of the source allocation payer. The integration tests above prove billing.
    let a = tools::OwnedSubagentError::Runtime(
        tools::PreparedDiagnostic::prepare(None)
            .unwrap()
            .static_error("same actual message"),
    );
    let b = tools::OwnedSubagentError::Runtime(
        tools::PreparedDiagnostic::prepare(None)
            .unwrap()
            .static_error("same actual message"),
    );
    assert!(!a.same_source(&b));
    let (sender, receiver) = watch::channel(StopReceipt::default());
    publish_stop_result(&sender, Err(a.clone()), None);
    publish_stop_result(&sender, Err(b.clone()), None);
    publish_stop_result(&sender, Err(a.clone()), None);
    let receipt = receiver.borrow();
    assert_eq!(
        receipt.failures().count(),
        2,
        "replaying a cached source must not detach a different actual failure"
    );
    assert!(receipt.failures().any(|error| error.error.same_source(&a)));
    assert!(receipt.failures().any(|error| error.error.same_source(&b)));
}

#[tokio::test]
async fn slow_original_stop_waiter_preserves_actual_error_after_successful_retry() {
    native_child_existing_watch_case(false, false, true).await;
}

#[tokio::test]
async fn aborted_supervisor_discards_an_unforwarded_buffered_terminal() {
    let (written, presentation) = tools::TerminalPresentation::channel(None);
    let event = SessionEvent::ToolTerminalAvailable {
        call_id: "buffered-call".into(),
        terminal_id: "buffered-terminal".into(),
        written,
    };
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let _owned = UnforwardedChildEvent(Some(event));
        let _ = ready_tx.send(());
        std::future::pending::<()>().await;
    });
    ready_rx.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(
        presentation.settled().await,
        Some(tools::TerminalPresentationStatus::Discarded)
    );
}
