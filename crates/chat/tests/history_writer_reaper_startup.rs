//! A separate integration-test process keeps the reaper initially uninitialized.
use chat::{ChatError, ChatStateHandle, SessionWriteLease};

#[tokio::test]
async fn failed_reaper_start_releases_real_bootstrap_owners_and_can_retry() {
    let directory = tempfile::tempdir().unwrap();
    let first_path = directory.path().join("failed-first.jsonl");
    let second_path = directory.path().join("successful-retry.jsonl");
    let budget = protocol::ContentBudget::new(32, 512 * 1024 * 1024);
    chat::persist_fault::fail_next_history_reaper_start_for_test();
    let error = ChatStateHandle::spawn_with_environment_budget(
        first_path.clone(),
        "real first body".into(),
        None,
        Some(budget.clone()),
    )
    .await
    .err()
    .expect("controlled first reaper start failure");
    assert!(
        matches!(error, ChatError::PersistenceFailed(ref message) if message.contains("reaper thread creation"))
    );
    assert!(
        std::fs::read(&first_path).unwrap().ends_with(b"\n"),
        "the failure follows actual file writes and sync, not a fake resource"
    );
    assert!(SessionWriteLease::acquire(&first_path).is_ok());
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
    let retry = ChatStateHandle::spawn_with_environment_budget(
        second_path.clone(),
        "actual retry".into(),
        None,
        Some(budget.clone()),
    )
    .await
    .expect("a transient thread creation failure must not permanently poison the reaper");
    retry
        .push_user_message("real write after reaper retry".into())
        .await
        .unwrap();
    assert!(std::fs::read(&second_path).unwrap().ends_with(b"\n"));
    assert!(SessionWriteLease::acquire(&second_path).is_err());
    retry.shutdown_history().await.unwrap();
    assert!(SessionWriteLease::acquire(&second_path).is_ok());
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}
