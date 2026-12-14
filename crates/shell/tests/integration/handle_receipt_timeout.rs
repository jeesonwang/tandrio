use shell::{session_event_channel, SessionHandle};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tools::AtomicPermission;

#[tokio::test]
async fn unresponsive_actor_receipts_time_out() {
    let (tx, _commands) = tokio::sync::mpsc::unbounded_channel();
    let (_events, events_rx) = session_event_channel();
    let handle = SessionHandle::from_parts(
        tx,
        events_rx,
        "test".into(),
        PathBuf::from("/"),
        PathBuf::from("/tmp/test"),
        Arc::new(AtomicPermission::deny_by_default()),
    )
    .with_receipt_timeout(Duration::from_millis(10));
    macro_rules! timeout_error {
        ($future:expr) => {{
            let error = $future.await.expect_err("must time out");
            assert!(format!("{error:?}").contains("timed out"), "{error:?}");
        }};
    }
    timeout_error!(handle.list_tasks());
    timeout_error!(handle.read_task_log_page("id", 0, 1));
    timeout_error!(handle.kill_task_from_ui("id"));
    timeout_error!(handle.background_active_bash());
    timeout_error!(handle.snapshot_for_subagent());
    timeout_error!(handle.items());
    timeout_error!(handle.delete());
    timeout_error!(handle.set_model("model".into(), None, None));
    timeout_error!(handle.replace_routes(vec![], protocol::ThinkingLevel::Medium));
    timeout_error!(handle.replace_routes_with_provider_origins(
        vec![],
        protocol::ThinkingLevel::Medium,
        shell::session::RouteCatalogOrigins {
            prompt_cache_enabled: None,
            providers: Default::default(),
            startup: None,
            live: Arc::new(std::sync::Mutex::new(None)),
            bind_active: None
        }
    ));
    timeout_error!(handle.set_route("route".into(), "model".into()));
    timeout_error!(handle.set_effort(protocol::ThinkingLevel::Medium));
    timeout_error!(handle.auto_compact_threshold_percent());
    let (first, second) = tokio::join!(handle.shutdown_with_report(), handle.shutdown());
    assert!(first.unwrap_err().contains("timed out"));
    assert!(second.unwrap_err().contains("timed out"));
}

#[tokio::test]
async fn shutdown_rejects_dropped_actor_and_recovers_late_receipt() {
    let (tx, commands) = tokio::sync::mpsc::unbounded_channel();
    drop(commands);
    let (_events, events_rx) = session_event_channel();
    let closed = SessionHandle::from_parts(
        tx,
        events_rx,
        "closed".into(),
        PathBuf::from("/"),
        PathBuf::from("/tmp/closed"),
        Arc::new(AtomicPermission::deny_by_default()),
    );
    assert!(closed
        .shutdown_with_report()
        .await
        .unwrap_err()
        .contains("closed"));

    let (tx, mut commands) = tokio::sync::mpsc::unbounded_channel();
    let (_events, events_rx) = session_event_channel();
    let handle = SessionHandle::from_parts(
        tx,
        events_rx,
        "late".into(),
        PathBuf::from("/"),
        PathBuf::from("/tmp/late"),
        Arc::new(AtomicPermission::deny_by_default()),
    )
    .with_receipt_timeout(Duration::from_millis(30));
    let actor = tokio::spawn(async move {
        let shell::SessionCommand::ConfirmShutdownWithReport { respond_to } =
            commands.recv().await.unwrap()
        else {
            panic!("unexpected command");
        };
        tokio::time::sleep(Duration::from_millis(60)).await;
        respond_to
            .send(Ok(tools::ShutdownCleanupReport::default()))
            .unwrap();
    });
    assert!(handle
        .shutdown_with_report()
        .await
        .unwrap_err()
        .contains("timed out"));
    actor.await.unwrap();
    assert_eq!(
        handle.shutdown_with_report().await.unwrap(),
        tools::ShutdownCleanupReport::default()
    );
}
