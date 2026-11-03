use std::time::Duration;

use chat::{ChatStateHandle, WriterPause};
use protocol::ConversationItem;
use tokio::time::timeout;

fn question() -> ConversationItem {
    let mut item = ConversationItem::tool_result("call", "waiting for an answer");
    if let ConversationItem::ToolResult(result) = &mut item {
        result.control = Some(protocol::WaitingUserControl {
            version: 1,
            question_id: "question".into(),
            call_id: "call".into(),
            message: "answer?".into(),
            consumed: false,
        });
    }
    item
}

struct ReleaseOnDrop<'a>(&'a chat::WriterPauseGate);
impl Drop for ReleaseOnDrop<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

#[tokio::test]
async fn waiting_question_rewrite_serializes_with_real_history_append() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("question.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "system".into())
        .await
        .unwrap();
    chat.push_item(question()).await.unwrap();
    let original = chat.items().await.unwrap();
    let epoch = chat.history_epoch().await.unwrap();
    let gate = chat::arm_writer_pause_for_test(&path, WriterPause::Rewrite);
    let _release = ReleaseOnDrop(&gate);
    let consuming = tokio::spawn({
        let chat = chat.clone();
        async move { chat.consume_waiting_questions().await }
    });
    timeout(Duration::from_secs(5), gate.wait_entered())
        .await
        .expect("actual rewrite reaches its commit gate");
    let mut appended = tokio::spawn({
        let chat = chat.clone();
        async move {
            chat.push_item(ConversationItem::system_reminder("CONCURRENT_APPEND"))
                .await
        }
    });
    assert!(
        timeout(Duration::from_millis(150), &mut appended)
            .await
            .is_err(),
        "the writer cannot append into a stale copied history during replacement"
    );
    gate.release();
    assert_eq!(
        timeout(Duration::from_secs(5), consuming)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Some(epoch + 1)
    );
    timeout(Duration::from_secs(5), appended)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let current = chat.items().await.unwrap();
    assert!(
        matches!(&original[1], ConversationItem::ToolResult(result) if !result.control.as_ref().unwrap().consumed)
    );
    assert!(
        matches!(&current[1], ConversationItem::ToolResult(result) if result.control.as_ref().unwrap().consumed)
    );
    assert!(current.iter().any(|item| matches!(item, ConversationItem::SystemReminder(item) if item.content == "CONCURRENT_APPEND")));
    assert_eq!(chat.history_epoch().await.unwrap(), epoch + 1);
    assert_eq!(chat.consume_waiting_questions().await.unwrap(), None);
    assert_eq!(chat.history_epoch().await.unwrap(), epoch + 1);
    chat.shutdown_history().await.unwrap();
    let persisted = tokio::fs::read_to_string(path).await.unwrap();
    assert!(persisted.contains("CONCURRENT_APPEND"));
    assert!(persisted.contains("\"consumed\":true"));
}

#[tokio::test]
async fn waiting_question_uncommitted_rewrite_failure_keeps_file_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("failure.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "system".into())
        .await
        .unwrap();
    chat.push_item(question()).await.unwrap();
    let before = tokio::fs::read(&path).await.unwrap();
    chat::persist_fault::fail_atomic_replace_for(path.clone());
    assert!(chat.consume_waiting_questions().await.is_err());
    assert_eq!(tokio::fs::read(&path).await.unwrap(), before);
    let _ = chat.shutdown_history().await;
}

#[tokio::test]
async fn waiting_question_rechecks_admission_at_the_atomic_commit_boundary() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("guarded-question.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "system".into())
        .await
        .unwrap();
    chat.push_item(question()).await.unwrap();
    let before = tokio::fs::read(&path).await.unwrap();
    let epoch = chat.history_epoch().await.unwrap();
    let gate = chat::arm_writer_pause_for_test(&path, WriterPause::Rewrite);
    let _release = ReleaseOnDrop(&gate);
    let allowed = Arc::new(AtomicBool::new(true));
    let observer = allowed.clone();
    let consuming = tokio::spawn({
        let chat = chat.clone();
        async move {
            chat.consume_waiting_questions_if(move || observer.load(Ordering::SeqCst))
                .await
        }
    });
    timeout(Duration::from_secs(5), gate.wait_entered())
        .await
        .expect("real atomic rewrite reaches its commit boundary");
    allowed.store(false, Ordering::SeqCst);
    gate.release();
    assert!(matches!(
        timeout(Duration::from_secs(5), consuming)
            .await
            .unwrap()
            .unwrap(),
        Err(chat::ChatError::PreconditionRejected)
    ));
    assert_eq!(tokio::fs::read(&path).await.unwrap(), before);
    assert_eq!(chat.history_epoch().await.unwrap(), epoch);
    assert!(chat
        .items()
        .await
        .unwrap()
        .iter()
        .any(|item| matches!(item, ConversationItem::ToolResult(result)
        if result.control.as_ref().is_some_and(|control| !control.consumed))));
    chat.push_item(ConversationItem::system_reminder("ACTOR_REMAINS_USABLE"))
        .await
        .unwrap();
    chat.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn waiting_writer_preparation_failure_preserves_question_and_allows_retry() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("waiting-preopen-failure.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "system".into())
        .await
        .unwrap();
    chat.push_item(question()).await.unwrap();
    let before = tokio::fs::read(&path).await.unwrap();
    let epoch = chat.history_epoch().await.unwrap();
    let admissions = Arc::new(AtomicUsize::new(0));
    let claims = admissions.clone();
    chat::persist_fault::fail_waiting_preopen_for(path.clone());
    let result = chat
        .consume_waiting_questions_with_admission(
            || true,
            move || {
                claims.fetch_add(1, Ordering::SeqCst);
                true
            },
            |from, to| std::fs::rename(from, to).map_err(Into::into),
        )
        .await;
    assert!(result.is_err(), "the actual writer preparation failed");
    assert_eq!(
        admissions.load(Ordering::SeqCst),
        0,
        "a failed writer must not claim a turn"
    );
    assert_eq!(tokio::fs::read(&path).await.unwrap(), before);
    assert_eq!(chat.history_epoch().await.unwrap(), epoch);
    assert!(chat
        .items()
        .await
        .unwrap()
        .iter()
        .any(|item| matches!(item, ConversationItem::ToolResult(result)
        if result.control.as_ref().is_some_and(|control| !control.consumed))));
    chat.push_item(ConversationItem::system_reminder(
        "APPEND_AFTER_FAILED_PREOPEN",
    ))
    .await
    .unwrap();
    assert_eq!(
        chat.consume_waiting_questions_with_admission(
            || true,
            || true,
            |from, to| std::fs::rename(from, to).map_err(Into::into)
        )
        .await
        .unwrap(),
        Some(epoch + 1)
    );
    chat.shutdown_history().await.unwrap();
    let persisted = tokio::fs::read_to_string(path).await.unwrap();
    assert!(persisted.contains("APPEND_AFTER_FAILED_PREOPEN"));
    assert!(persisted.contains("\"consumed\":true"));
}
