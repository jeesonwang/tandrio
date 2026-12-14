//! Local fixture for the existing physical JSONL line limit.
use std::io::Write;

use chat::{ChatError, ChatStateHandle};
use protocol::ConversationItem;

const MAX_LINE: usize = 16 * 1024 * 1024;

async fn restore_blank_eof_and_append(rollback: bool) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("history.jsonl");
    let writer = ChatStateHandle::spawn(path.clone(), "system".into())
        .await
        .unwrap();
    writer
        .push_user_message("preserved prior user".into())
        .await
        .unwrap();
    writer.shutdown_history().await.unwrap();

    let rollback_path = directory.path().join("rollback.jsonl");
    let (writer, edited) = if rollback {
        std::fs::copy(&path, &rollback_path).unwrap();
        (
            Some(
                ChatStateHandle::load(path.clone(), "system".into())
                    .await
                    .unwrap(),
            ),
            &rollback_path,
        )
    } else {
        (None, &path)
    };
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(edited)
        .unwrap();
    for _ in 0..MAX_LINE / 8192 {
        file.write_all(&[b' '; 8192]).unwrap();
    }
    file.sync_all().unwrap();
    let prior_len = file.metadata().unwrap().len();
    drop(file);
    let writer = if let Some(writer) = writer {
        std::fs::rename(&rollback_path, &path).unwrap();
        writer.restore_after_rewind_rollback().await.unwrap();
        writer
    } else {
        ChatStateHandle::load(path.clone(), "system".into())
            .await
            .unwrap()
    };
    writer
        .push_user_message("user after the blank line".into())
        .await
        .unwrap();
    writer.shutdown_history().await.unwrap();
    let reloaded = ChatStateHandle::load(path.clone(), "system".into()).await;
    assert!(!matches!(
        &reloaded,
        Err(ChatError::OversizedJsonlLine { .. })
    ));
    let reloaded = reloaded.unwrap();
    let items = reloaded.items().await.unwrap();
    let known_users = items
        .iter()
        .filter_map(|row| match row {
            ConversationItem::User(user) => Some(user.content.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        known_users,
        ["preserved prior user", "user after the blank line"]
    );
    reloaded.shutdown_history().await.unwrap();

    let bytes = std::fs::read(&path).unwrap();
    let boundary = prior_len as usize;
    assert!(bytes[boundary - MAX_LINE..boundary]
        .iter()
        .all(|byte| *byte == b' '));
    assert_eq!(bytes[boundary], b'\n');
}

#[tokio::test]
async fn accepted_blank_eof_at_limit_reopens_after_append() {
    restore_blank_eof_and_append(false).await;
}

#[tokio::test]
async fn rollback_restored_blank_eof_at_limit_reopens_after_append() {
    restore_blank_eof_and_append(true).await;
}
