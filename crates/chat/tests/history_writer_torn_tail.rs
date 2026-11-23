//! Bounded live-writer recovery for incomplete historical JSONL records.
#![cfg(unix)]

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use chat::rewind::{prepare_rewind_transaction, RewindPhase};
use chat::{
    arm_writer_pause_for_test, persist_fault, ChatStateHandle, ClientContentStore, TokenLedger,
    WriterPause,
};
use protocol::{ContentBudget, ConversationItem};

struct Fixture {
    _directory: tempfile::TempDir,
    path: PathBuf,
    sidecar: PathBuf,
    raw: Vec<u8>,
    unsealed: Vec<u8>,
    budget: Arc<ContentBudget>,
}

impl Fixture {
    async fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let writer = ChatStateHandle::spawn(path.clone(), "system".into())
            .await
            .unwrap();
        writer
            .push_user_message("preserved user".into())
            .await
            .unwrap();
        let content = ClientContentStore::open(&path).unwrap();
        let staged = content
            .stage(vec![
                serde_json::json!({"type":"text","text":"owned sidecar"}),
            ])
            .await
            .unwrap();
        let prepared = content.publish_ready(staged).await.unwrap();
        let sidecar = content.resolve(prepared.content_ref()).unwrap();
        let mut raw = vec![0xff; 3 * chat::history_writer_scratch_bytes() + 17];
        raw.extend_from_slice(prepared.content_ref().relative_path.as_bytes());
        drop(prepared);
        writer.shutdown_history().await.unwrap();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(&raw).unwrap();
        file.sync_all().unwrap();
        let unsealed = std::fs::read(&path).unwrap();
        let budget = ContentBudget::new(32, 64 * 1024);
        Self {
            _directory: directory,
            path,
            sidecar,
            raw,
            unsealed,
            budget,
        }
    }

    async fn load(&self, system: &str) -> ChatStateHandle {
        ChatStateHandle::load_with_environment_budget(
            self.path.clone(),
            system.into(),
            None,
            Some(Arc::clone(&self.budget)),
        )
        .await
        .unwrap()
    }

    fn assert_raw_once(&self) {
        let bytes = std::fs::read(&self.path).unwrap();
        assert_eq!(
            bytes
                .windows(self.raw.len())
                .filter(|window| *window == self.raw)
                .count(),
            1
        );
        assert!(self.sidecar.is_file());
    }
}

fn has_user(items: &[ConversationItem], name: &str) -> bool {
    items
        .iter()
        .any(|item| matches!(item, ConversationItem::User(user) if user.content == name))
}

#[tokio::test]
async fn malformed_eof_append_and_two_rewrites_preserve_the_live_raw_range() {
    let fixture = Fixture::new().await;
    let writer = fixture.load("system").await;
    assert!(std::fs::read(&fixture.path).unwrap() == fixture.unsealed);
    writer.push_user_message("new user".into()).await.unwrap();
    let disk_after_append = std::fs::read(&fixture.path).unwrap();
    assert!(disk_after_append.starts_with(&fixture.unsealed));
    assert_eq!(disk_after_append.get(fixture.unsealed.len()), Some(&b'\n'));

    let used = fixture.budget.snapshot();
    let hold = fixture
        .budget
        .try_reserve(0, used.max_bytes - used.bytes - 6000)
        .unwrap();
    assert!(
        fixture.budget.snapshot().max_bytes - fixture.budget.snapshot().bytes < fixture.raw.len()
    );
    for text in ["first rewrite", "second with a different output offset"] {
        writer
            .replace_items(vec![
                ConversationItem::system("system"),
                ConversationItem::user(text),
            ])
            .await
            .unwrap();
        fixture.assert_raw_once();
    }
    drop(hold);
    writer.shutdown_history().await.unwrap();
    let reopened = fixture.load("system").await;
    assert!(has_user(
        &reopened.items().await.unwrap(),
        "second with a different output offset"
    ));
    fixture.assert_raw_once();
    reopened.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn abandoned_rewrite_receiver_does_not_lose_the_raw_line_or_sidecar() {
    let fixture = Fixture::new().await;
    let writer = fixture.load("system").await;
    let gate = arm_writer_pause_for_test(&fixture.path, WriterPause::Rewrite);
    let sender = writer.clone();
    let caller = tokio::spawn(async move {
        sender
            .replace_items(vec![
                ConversationItem::system("system"),
                ConversationItem::user("rewrite received by actor"),
            ])
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(3), gate.wait_entered())
        .await
        .unwrap();
    assert!(std::fs::read(&fixture.path).unwrap() == fixture.unsealed);
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    gate.release();
    assert!(has_user(
        &writer.items().await.unwrap(),
        "rewrite received by actor"
    ));
    fixture.assert_raw_once();
    writer.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn load_time_repair_keeps_the_original_malformed_eof_bytes() {
    let fixture = Fixture::new().await;
    let writer = fixture
        .load("different system requests a boot rewrite")
        .await;
    fixture.assert_raw_once();
    assert!(has_user(&writer.items().await.unwrap(), "preserved user"));
    writer.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn paid_and_native_appends_can_be_replayed_after_malformed_eof() {
    for native in [false, true] {
        let fixture = Fixture::new().await;
        let writer = fixture.load("system").await;
        let message = "owned row after the malformed legacy tail";
        if native {
            let mut request = writer
                .prepare_native_assistant(message, &fixture.budget)
                .unwrap();
            let receipt = request.resume().await.unwrap();
            assert_eq!(receipt.byte_offset, fixture.unsealed.len() as u64);
        } else {
            let workspace =
                protocol::ContentWorkspace::reserve_with_items(&fixture.budget, 1, 16 * 1024)
                    .unwrap();
            let agent = "synthetic-agent";
            let submission = "synthetic-receipt";
            let content = workspace
                .take(1, agent.len() + submission.len() + message.len())
                .unwrap();
            writer
                .append_subagent_notice_owned(protocol::SubagentNoticePayload {
                    draft: protocol::SubagentNoticeDraft {
                        agent_id: agent.into(),
                        submission_id: submission.into(),
                        status: protocol::SubagentNoticeStatus::Completed,
                        message: message.into(),
                        result_truncated: false,
                    },
                    content: Some(content),
                    workspace: Some(workspace),
                })
                .await
                .unwrap();
        }
        let disk = std::fs::read(&fixture.path).unwrap();
        assert!(disk.starts_with(&fixture.unsealed));
        assert_eq!(disk.get(fixture.unsealed.len()), Some(&b'\n'));
        writer.shutdown_history().await.unwrap();
        let writer = fixture.load("system").await;
        let items = writer.items().await.unwrap();
        assert!(items.iter().any(|item| match item {
            ConversationItem::Assistant(row) if native => row.content == message,
            ConversationItem::SubagentNotice(row) if !native => row.message == message,
            _ => false,
        }));
        fixture.assert_raw_once();
        writer.shutdown_history().await.unwrap();
    }
}

#[tokio::test]
async fn precommit_rewrite_failure_keeps_raw_owner_for_retry() {
    let fixture = Fixture::new().await;
    let writer = fixture.load("system").await;
    persist_fault::fail_atomic_replace_for(fixture.path.clone());
    let replacement = vec![
        ConversationItem::system("system"),
        ConversationItem::user("retry"),
    ];
    assert!(writer.replace_items(replacement.clone()).await.is_err());
    assert!(std::fs::read(&fixture.path).unwrap() == fixture.unsealed);
    assert!(writer.items().await.is_err());
    writer.shutdown_history().await.unwrap();
    let writer = fixture.load("system").await;
    assert!(has_user(&writer.items().await.unwrap(), "preserved user"));
    writer.replace_items(replacement).await.unwrap();
    fixture.assert_raw_once();
    writer.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn short_write_keeps_legacy_tail_after_restart_and_new_append() {
    let fixture = Fixture::new().await;
    let writer = fixture.load("system").await;
    persist_fault::fail_short_append_for(fixture.path.clone());
    assert!(writer
        .push_user_message("interrupted user".into())
        .await
        .is_err());
    writer.shutdown_history().await.unwrap();
    let interrupted = std::fs::read(&fixture.path).unwrap();
    assert!(interrupted.starts_with(&fixture.unsealed));
    assert_eq!(interrupted.get(fixture.unsealed.len()), Some(&b'\n'));
    let writer = fixture.load("system").await;
    writer
        .push_user_message("recovered append".into())
        .await
        .unwrap();
    writer.shutdown_history().await.unwrap();
    let current = std::fs::read(&fixture.path).unwrap();
    assert!(current.starts_with(&interrupted));
    let reopened = fixture.load("system").await;
    let items = reopened.items().await.unwrap();
    assert!(has_user(&items, "preserved user"));
    assert!(!has_user(&items, "interrupted user"));
    assert!(has_user(&items, "recovered append"));
    fixture.assert_raw_once();
    reopened.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn real_rewind_commit_and_rollback_rebind_the_raw_tail() {
    for rollback in [false, true] {
        let fixture = Fixture::new().await;
        let writer = fixture.load("system").await;
        let replacement = vec![
            ConversationItem::system("system"),
            ConversationItem::user("rewound"),
        ];
        let guard = writer
            .prepare_rewind(
                replacement.clone(),
                TokenLedger::reseeded_for_items(&replacement),
                "synthetic-rewind".into(),
            )
            .await
            .unwrap();
        let staged = std::fs::read(guard.conversation_tmp()).unwrap();
        assert!(staged
            .windows(fixture.raw.len())
            .any(|part| part == fixture.raw));
        assert!(std::fs::read(&fixture.path).unwrap() == fixture.unsealed);
        let mut transaction = prepare_rewind_transaction(
            &fixture.path,
            fixture._directory.path(),
            guard.txn_id().into(),
            1,
            &[],
            &[],
            guard.conversation_tmp().to_path_buf(),
            guard.meta_tmp().to_path_buf(),
            guard.history_tmp().to_path_buf(),
            &[],
            None,
        )
        .await
        .unwrap();
        transaction.set_phase(RewindPhase::Applying).await.unwrap();
        transaction.apply_files().await.unwrap();
        transaction.apply_points().await.unwrap();
        guard.commit().await.unwrap();
        transaction.note_session_artifacts_applied();
        if rollback {
            transaction.rollback_live().await.unwrap();
            writer.restore_after_rewind_rollback().await.unwrap();
            assert!(std::fs::read(&fixture.path).unwrap() == fixture.unsealed);
            assert!(has_user(&writer.items().await.unwrap(), "preserved user"));
        } else {
            transaction.finish_committed().await.unwrap();
            assert!(has_user(&writer.items().await.unwrap(), "rewound"));
        }
        writer
            .push_user_message("after rewind transaction".into())
            .await
            .unwrap();
        let after = writer.items().await.unwrap();
        writer.replace_items(after).await.unwrap();
        fixture.assert_raw_once();
        writer.shutdown_history().await.unwrap();
        let writer = fixture.load("system").await;
        assert!(has_user(
            &writer.items().await.unwrap(),
            "after rewind transaction"
        ));
        fixture.assert_raw_once();
        writer.shutdown_history().await.unwrap();
    }
}
