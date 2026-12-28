use chat::{ChatStateHandle, NativeAppendError, NativeAppendPhase, SessionWriteLease};
use protocol::{ContentBudget, ConversationItem};
use std::io::Write;

async fn fixture() -> (tempfile::TempDir, std::path::PathBuf, ChatStateHandle) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "system".into())
        .await
        .unwrap();
    (dir, path, chat)
}
fn budget() -> std::sync::Arc<ContentBudget> {
    ContentBudget::new(256, 1024 * 1024)
}
fn count(path: &std::path::Path, text: &str) -> usize {
    String::from_utf8(std::fs::read(path).unwrap())
        .unwrap()
        .matches(text)
        .count()
}

#[tokio::test]
async fn original_short_prefix_repeated_fault_and_dropped_receiver_resume_once() {
    let (_dir, path, chat) = fixture().await;
    let budget = budget();
    let mut request = chat
        .prepare_native_assistant("original bounded native", &budget)
        .unwrap();
    let paid = budget.snapshot();
    let prefix = std::fs::read(&path).unwrap();
    chat::persist_fault::fail_short_append_for(path.clone());
    assert!(matches!(
        request.resume().await,
        Err(NativeAppendError::Io {
            phase: NativeAppendPhase::Partial,
            ..
        })
    ));
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        prefix.len() as u64 + 4
    );
    assert!(chat.items().await.is_err());
    assert!(
        chat.shutdown_history().await.is_err(),
        "close cannot release an unresolved writer"
    );
    assert!(matches!(
        SessionWriteLease::acquire(&path),
        Err(chat::ChatError::WriterActive)
    ));
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "--ignored",
            "native_append_recovery::native_lease_probe",
        ])
        .env("ACP_NATIVE_LEASE_PROBE", &path)
        .output()
        .unwrap();
    // Keep the nested harness summary out of Cargo's test totals. A stale
    // --exact filter also exits successfully, but runs no probe.
    let stdout = String::from_utf8_lossy(&child.stdout);
    assert!(
        child.status.success() && stdout.contains("1 passed"),
        "second process did not confirm writer exclusion: {stdout}\n{}",
        String::from_utf8_lossy(&child.stderr)
    );
    for n in 2..=4 {
        chat::persist_fault::fail_short_append_for(path.clone());
        assert!(request.resume().await.is_err());
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            prefix.len() as u64 + n * 4
        );
        assert_eq!(
            budget.snapshot(),
            paid,
            "the original row is retained; retries do not allocate another intent"
        );
        assert!(chat
            .push_item(ConversationItem::assistant("blocked", vec![]))
            .await
            .is_err());
    }
    let gate = chat::arm_writer_pause_for_test(&path, chat::WriterPause::NativeAppend);
    {
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(request.poll_resume(&mut context).is_pending());
    }
    gate.wait_entered().await;
    gate.release();
    let receipt = request.resume().await.unwrap();
    assert_eq!(receipt, request.resume().await.unwrap());
    assert_eq!(count(&path, "original bounded native"), 1);
    assert_eq!(&std::fs::read(&path).unwrap()[..prefix.len()], &prefix);
    assert_eq!(
        chat.items()
            .await
            .unwrap()
            .iter()
            .filter(|item| matches!(item,
        ConversationItem::Assistant(a) if a.content == "original bounded native"))
            .count(),
        1
    );
    chat.push_item(ConversationItem::assistant("ordinary after repair", vec![]))
        .await
        .unwrap();
    drop(request);
    assert!(
        budget.snapshot().bytes > 0,
        "native item allocation remains owned after its request retires"
    );
    chat.shutdown_history().await.unwrap();
    assert_eq!(budget.snapshot().bytes, 0);
    assert_eq!(budget.snapshot().items, 0);
    drop(SessionWriteLease::acquire(&path).unwrap());
}

#[tokio::test]
async fn complete_original_row_unknown_commit_requires_real_sync_and_never_reappends() {
    let (_dir, path, chat) = fixture().await;
    let budget = budget();
    let mut first = chat
        .prepare_native_assistant("same independent body", &budget)
        .unwrap();
    chat::persist_fault::fail_parent_sync_for(path.clone());
    assert!(matches!(
        first.resume().await,
        Err(NativeAppendError::Io {
            phase: NativeAppendPhase::CompleteUnconfirmed,
            ..
        })
    ));
    let complete = std::fs::read(&path).unwrap();
    assert!(complete.ends_with(b"\n"));
    assert_eq!(count(&path, "same independent body"), 1);
    for _ in 0..3 {
        chat::persist_fault::fail_parent_sync_for(path.clone());
        assert!(first.resume().await.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), complete);
    }
    let first_receipt = first.resume().await.unwrap();
    assert_eq!(first_receipt, first.resume().await.unwrap());
    let mut second = chat
        .prepare_native_assistant("same independent body", &budget)
        .unwrap();
    let second_receipt = second.resume().await.unwrap();
    assert_eq!(second_receipt.item_index, first_receipt.item_index + 1);
    assert_eq!(
        second_receipt.assistant_ordinal,
        first_receipt.assistant_ordinal + 1
    );
    assert!(second_receipt.byte_offset > first_receipt.byte_offset);
    assert_eq!(count(&path, "same independent body"), 2);
    chat.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn foreign_prefix_suffix_and_replacement_are_refused_without_editing() {
    for change in ["prefix", "suffix", "replacement"] {
        let (_dir, path, chat) = fixture().await;
        let mut request = chat
            .prepare_native_assistant("protected original body", &budget())
            .unwrap();
        chat::persist_fault::fail_short_append_for(path.clone());
        assert!(request.resume().await.is_err());
        let mut bytes = std::fs::read(&path).unwrap();
        match change {
            "prefix" => {
                bytes[0] ^= 1;
                std::fs::write(&path, &bytes).unwrap();
            }
            "suffix" => {
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&path)
                    .unwrap()
                    .write_all(b"FOREIGN")
                    .unwrap();
            }
            _ => {
                let replacement = path.with_extension("replacement");
                std::fs::write(&replacement, &bytes).unwrap();
                std::fs::rename(replacement, &path).unwrap();
            }
        }
        let foreign = std::fs::read(&path).unwrap();
        for _ in 0..2 {
            assert_eq!(
                request.resume().await,
                Err(NativeAppendError::ForeignMutation)
            );
            assert_eq!(std::fs::read(&path).unwrap(), foreign);
            assert!(matches!(
                SessionWriteLease::acquire(&path),
                Err(chat::ChatError::WriterActive)
            ));
        }
        assert!(chat.shutdown_history().await.is_err());
    }
}

#[tokio::test]
async fn actual_occurrence_counts_provider_and_fallback_in_same_native_turn() {
    let (_dir, path, chat) = fixture().await;
    chat.push_user_message("turn".into()).await.unwrap();
    chat.push_item(ConversationItem::assistant("provider first", vec![]))
        .await
        .unwrap();
    let budget = budget();
    let mut first = chat
        .prepare_native_assistant("fallback same", &budget)
        .unwrap();
    let first_receipt = first.resume().await.unwrap();
    let history = chat.items().await.unwrap();
    let anchor = chat::RequestAnchor {
        history_epoch: first_receipt.history_epoch,
        item_count: history.len() as u64,
        notice_seq: 0,
    };
    drop(first);
    chat.commit_sample(
        anchor,
        vec![ConversationItem::assistant("provider between", vec![])],
        protocol::TokenUsage::default(),
        "",
    )
    .await
    .unwrap();
    assert!(
        budget.snapshot().bytes > 0,
        "the conservative native history hold is not refunded by provider rewrite"
    );
    let mut second = chat
        .prepare_native_assistant("fallback same", &budget)
        .unwrap();
    let second_receipt = second.resume().await.unwrap();
    assert_eq!(first_receipt.assistant_ordinal, 1);
    assert_eq!(second_receipt.assistant_ordinal, 3);
    assert_eq!(
        first_receipt.turn_item_index,
        second_receipt.turn_item_index
    );
    assert_eq!(second_receipt.item_index, first_receipt.item_index + 2);
    assert_eq!(first_receipt.history_epoch, second_receipt.history_epoch);
    assert_eq!(count(&path, "fallback same"), 2);
    chat.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn exact_unknown_bytes_order_and_missing_final_separator_survive_repair() {
    let (_dir, path, chat) = fixture().await;
    chat.shutdown_history().await.unwrap();
    let unknown = b"{\"future_header\":9}\nmalformed-line\n{\"unknown_tail\":true}";
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(unknown)
        .unwrap();
    let prefix = std::fs::read(&path).unwrap();
    let chat = ChatStateHandle::load(path.clone(), "system".into())
        .await
        .unwrap();
    let mut request = chat
        .prepare_native_assistant("after unknown bytes", &budget())
        .unwrap();
    chat::persist_fault::fail_short_append_for(path.clone());
    assert!(request.resume().await.is_err());
    request.resume().await.unwrap();
    let after = std::fs::read(&path).unwrap();
    assert_eq!(&after[..prefix.len()], &prefix);
    assert_eq!(after[prefix.len()], b'\n');
    assert_eq!(count(&path, "after unknown bytes"), 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    chat.shutdown_history().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn true_zero_write_open_error_retries_original_request_after_permission_repair() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, path, chat) = fixture().await;
    let mut request = chat
        .prepare_native_assistant("zero native IO", &budget())
        .unwrap();
    let prefix = std::fs::read(&path).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
    assert!(matches!(
        request.resume().await,
        Err(NativeAppendError::Io {
            phase: NativeAppendPhase::Unwritten,
            kind: std::io::ErrorKind::PermissionDenied,
        })
    ));
    assert_eq!(std::fs::read(&path).unwrap(), prefix);
    assert_eq!(request.phase(), NativeAppendPhase::Unwritten);
    assert!(matches!(
        SessionWriteLease::acquire(&path),
        Err(chat::ChatError::WriterActive)
    ));
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    request.resume().await.unwrap();
    assert_eq!(count(&path, "zero native IO"), 1);
    chat.shutdown_history().await.unwrap();
}

#[test]
#[ignore = "launched by the parent native recovery test with a live writer"]
fn native_lease_probe() {
    let path = std::env::var_os("ACP_NATIVE_LEASE_PROBE").expect("parent writer path");
    assert!(matches!(
        SessionWriteLease::acquire(std::path::Path::new(&path)),
        Err(chat::ChatError::WriterActive)
    ));
}
