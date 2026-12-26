use std::path::Path;
use std::sync::Arc;

use chat::rewind::{prepare_rewind_transaction, RewindPhase};
use chat::{ChatStateHandle, RequestAnchor, ToolWait};
use protocol::{ConversationItem, ToolCall, INTERRUPTED_APPROVAL_RESULT, INTERRUPTED_TOOL_RESULT};

fn call(id: &str, args: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: "read_file".into(),
        arguments: args.into(),
    }
}

async fn fixture() -> (tempfile::TempDir, ChatStateHandle) {
    let dir = tempfile::tempdir().unwrap();
    let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    chat.push_user_message("read".into()).await.unwrap();
    (dir, chat)
}

async fn anchor(chat: &ChatStateHandle) -> RequestAnchor {
    let snap = chat.snapshot_for_compact().await.unwrap();
    RequestAnchor {
        history_epoch: snap.history_epoch,
        item_count: snap.items.len() as u64,
        notice_seq: snap.notice_seq,
    }
}

fn has_wait(path: &Path) -> bool {
    std::fs::read_to_string(chat::usage::meta_path_for(path))
        .unwrap_or_default()
        .contains("\"tool_waits\"")
}

async fn restored_results(path: &Path) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("session.jsonl");
    std::fs::copy(path, &copy).unwrap();
    std::fs::copy(
        chat::usage::meta_path_for(path),
        chat::usage::meta_path_for(&copy),
    )
    .unwrap();
    let restored = ChatStateHandle::load(copy, "sys".into()).await.unwrap();
    let items = restored.items().await.unwrap();
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(r) => Some(r.content.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn duplicate_provider_ids_require_an_unambiguous_wait_identity() {
    for (v4, id) in [(false, "same"), (false, ""), (true, ""), (true, "same")] {
        let (_dir, chat) = fixture().await;
        let batch = chat
            .commit_sample_with_batch(
                anchor(&chat).await,
                vec![ConversationItem::assistant(
                    "",
                    vec![
                        call(id, r#"{"file_path":"first"}"#),
                        call(id, r#"{"file_path":"second"}"#),
                    ],
                )],
                Default::default(),
                "",
                None,
                v4.then(|| chat::ToolBatchRequest {
                    mode: chat::ToolBatchMode::Normal,
                    turn_id: "t".into(),
                    executor_id: "exec".into(),
                    session_id: "sess".into(),
                }),
            )
            .await
            .unwrap()
            .tool_batch;
        chat.during_tool_wait(id, false, ToolWait::Approval, async {
            let results = restored_results(&chat.path()).await;
            if v4 && !id.is_empty() {
                // v4 normal mode selects only the first nonempty provider id.
                assert_eq!(results, [INTERRUPTED_APPROVAL_RESULT]);
            } else {
                assert_eq!(results, [INTERRUPTED_TOOL_RESULT, INTERRUPTED_TOOL_RESULT]);
            }
        })
        .await
        .unwrap();
        if let Some(display) = batch
            .as_ref()
            .and_then(|b| b.entries[1].display_id.as_deref())
        {
            chat.during_tool_wait(display, true, ToolWait::Approval, async {
                assert_eq!(
                    restored_results(&chat.path()).await,
                    [INTERRUPTED_TOOL_RESULT, INTERRUPTED_APPROVAL_RESULT]
                );
            })
            .await
            .unwrap();
        }
    }
}

#[tokio::test]
async fn failed_sample_rollback_rebinds_open_stream_approval_on_retry() {
    let (_dir, chat) = fixture().await;
    let path = chat.path();
    let original = anchor(&chat).await;
    let sample = |args: &str| {
        chat.commit_sample(
            original.clone(),
            vec![ConversationItem::assistant("", vec![call("r", args)])],
            Default::default(),
            "",
        )
    };
    chat.during_tool_wait("r", false, ToolWait::Approval, async {
        let mut tmp = chat::usage::meta_path_for(&path).into_os_string();
        tmp.push(".tmp");
        std::fs::create_dir(&tmp).unwrap();
        assert!(sample("{}").await.is_err());
        std::fs::remove_dir(&tmp).unwrap();
        assert_eq!(anchor(&chat).await, original);
        sample(r#"{"file_path":"retry"}"#).await.unwrap();
        assert_eq!(restored_results(&path).await, [INTERRUPTED_APPROVAL_RESULT]);
    })
    .await
    .unwrap();
    assert_eq!(restored_results(&path).await, [INTERRUPTED_TOOL_RESULT]);
}

async fn rewind(
    chat: &ChatStateHandle,
    root: &Path,
) -> (chat::ChatRewindGuard, chat::rewind::RewindTransaction) {
    let (guard, mut txn) = staged_rewind(chat, root, &[]).await;
    txn.apply_files().await.unwrap();
    txn.apply_points().await.unwrap();
    (guard, txn)
}

async fn staged_rewind(
    chat: &ChatStateHandle,
    root: &Path,
    plans: &[chat::rewind::RewindFilePlan],
) -> (chat::ChatRewindGuard, chat::rewind::RewindTransaction) {
    let guard = chat
        .prepare_rewind(
            vec![
                ConversationItem::system("sys"),
                ConversationItem::user("rewound"),
            ],
            "guarded".into(),
        )
        .await
        .unwrap();
    let mut txn = prepare_rewind_transaction(
        &chat.path(),
        root,
        guard.txn_id().into(),
        1,
        plans,
        &[],
        guard.conversation_tmp().into(),
        guard.meta_tmp().into(),
        guard.history_tmp().into(),
        &[],
        None,
    )
    .await
    .unwrap();
    txn.set_phase(RewindPhase::Applying).await.unwrap();
    (guard, txn)
}

#[tokio::test]
async fn history_changes_discard_bound_and_streaming_waits() {
    for operation in ["replace", "compact", "rewind"] {
        let (dir, chat) = fixture().await;
        let path = chat.path();
        chat.push_item(ConversationItem::assistant("", vec![call("old", "{}")]))
            .await
            .unwrap();
        chat.during_tool_wait("old", false, ToolWait::Approval, async {
            assert!(has_wait(&path));
            chat.during_tool_wait("next", false, ToolWait::Approval, async {
                let items = vec![
                    ConversationItem::system("sys"),
                    ConversationItem::user("new"),
                ];
                match operation {
                    "replace" => chat.replace_items(items).await.unwrap(),
                    "compact" => {
                        let snap = chat.snapshot_for_compact().await.unwrap();
                        let budget = chat::CompactCommitBudget {
                            context_window: 4096,
                            estimate: Arc::new(|_| 1),
                        };
                        assert!(
                            chat.commit_compact(snap, items, budget)
                                .await
                                .unwrap()
                                .applied
                        );
                    }
                    _ => {
                        let (guard, mut txn) = rewind(&chat, dir.path()).await;
                        guard.commit().await.unwrap();
                        txn.note_session_artifacts_applied();
                        txn.finish_committed().await.unwrap();
                    }
                }
                assert!(!has_wait(&path), "{operation}");
                chat.commit_sample(
                    anchor(&chat).await,
                    vec![ConversationItem::assistant("", vec![call("next", "{}")])],
                    Default::default(),
                    "",
                )
                .await
                .unwrap();
                assert!(!has_wait(&path), "{operation}");
            })
            .await
            .unwrap();
        })
        .await
        .unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn rewind_refuses_external_history_changes_even_during_rollback() {
    for replace in [false, true] {
        for recover in [false, true] {
            let (dir, chat) = fixture().await;
            let path = chat.path();
            let (guard, mut txn) = rewind(&chat, dir.path()).await;
            std::fs::rename(&path, dir.path().join("moved")).unwrap();
            if replace {
                std::fs::write(&path, "external replacement").unwrap();
            }
            let err = guard.commit().await.unwrap_err();
            assert!(
                err.to_string()
                    .contains("session history path missing or replaced"),
                "{err}"
            );
            if recover {
                chat.shutdown_history().await.unwrap();
                drop(txn);
                assert!(
                    chat::rewind::recover_incomplete_rewind(&path)
                        .await
                        .unwrap()
                        .recovered
                );
            } else {
                txn.rollback_live().await.unwrap();
                assert!(chat.restore_after_rewind_rollback().await.is_err());
                assert!(chat.push_user_message("blocked".into()).await.is_err());
            }
            if replace {
                assert_eq!(
                    std::fs::read_to_string(&path).unwrap(),
                    "external replacement"
                );
            } else {
                assert!(!path.exists());
            }
        }
    }
}

#[tokio::test]
async fn paused_or_failed_writer_rejects_new_tool_waits() {
    let (_dir, chat) = fixture().await;
    let path = chat.path();
    chat.push_item(ConversationItem::assistant("", vec![call("x", "{}")]))
        .await
        .unwrap();
    let paused = chat
        .prepare_rewind(vec![ConversationItem::system("sys")], "test".into())
        .await
        .unwrap();
    let check = || {
        chat.during_tool_wait("x", false, ToolWait::Approval, async {
            panic!("must not start approval")
        })
    };
    assert!(check().await.is_err());
    assert!(!has_wait(&path));
    paused.abort().await.unwrap();
    chat::persist_fault::fail_short_append_for(path.clone());
    assert!(chat
        .push_item(ConversationItem::system_reminder("fail"))
        .await
        .is_err());
    assert!(check().await.is_err());
    assert!(!has_wait(&path));
}

#[cfg(unix)]
#[tokio::test]
async fn rewind_abort_before_publish_preserves_external_history() {
    use chat::rewind::{FileSnapshot, RewindFilePlan};
    for fail_files in [false, true] {
        for recover in [false, true] {
            let (dir, chat) = fixture().await;
            let root = dir.path().canonicalize().unwrap();
            let path = chat.path();
            let file = root.join("new.txt");
            let snapshot = |content| FileSnapshot {
                path: file.clone(),
                content,
                unix_mode: None,
            };
            let plans = [RewindFilePlan {
                path: file.clone(),
                expected_now: snapshot(None),
                restore_to: snapshot(Some("restored".into())),
            }];
            let (guard, mut txn) = staged_rewind(&chat, &root, &plans).await;
            std::fs::rename(&path, root.join("moved")).unwrap();
            let replacement = r#"{"type":"user","content":"external replacement"}"#;
            std::fs::write(&path, replacement).unwrap();
            if fail_files {
                std::fs::remove_file(&txn.journal.staged_files[0]).unwrap();
                assert!(txn.apply_files().await.is_err());
            } else {
                txn.apply_files().await.unwrap();
                std::fs::remove_file(&txn.journal.points_tmp).unwrap();
                assert!(txn.apply_points().await.is_err());
            }
            guard.abort().await.unwrap();
            if recover {
                chat.shutdown_history().await.unwrap();
                assert!(
                    chat::rewind::recover_incomplete_rewind(&path)
                        .await
                        .unwrap()
                        .recovered
                );
            } else {
                txn.rollback_live().await.unwrap();
                let error = chat.restore_after_rewind_rollback().await.unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("session history path missing or replaced"),
                    "{error}"
                );
                assert!(chat.push_user_message("blocked".into()).await.is_err());
            }
            assert_eq!(std::fs::read_to_string(&path).unwrap(), replacement);
            assert!(!file.exists());
            assert!(!txn.journal.conversation_tmp.exists());
        }
    }
}

#[tokio::test]
async fn dropping_wait_while_paused_revokes_bound_and_streamed_tokens() {
    for bound in [false, true] {
        let (_dir, chat) = fixture().await;
        let path = chat.path();
        let sample = || ConversationItem::assistant("", vec![call("reuse", "{}")]);
        if bound {
            chat.push_item(sample()).await.unwrap();
        }
        let pause = {
            let (started, ready) = tokio::sync::oneshot::channel();
            let wait = chat.during_tool_wait("reuse", false, ToolWait::Approval, async {
                started.send(()).unwrap();
                std::future::pending::<()>().await
            });
            tokio::pin!(wait);
            tokio::select! {
                _ = ready => {},
                result = &mut wait => panic!("unexpected wait completion {result:?}"),
            }
            assert_eq!(has_wait(&path), bound);
            chat.prepare_rewind(vec![ConversationItem::system("sys")], "paused".into())
                .await
                .unwrap()
        };
        pause.abort().await.unwrap();
        if !bound {
            chat.commit_sample(anchor(&chat).await, vec![sample()], Default::default(), "")
                .await
                .unwrap();
        }
        assert!(!has_wait(&path));
        assert_eq!(restored_results(&path).await, [INTERRUPTED_TOOL_RESULT]);
    }
}
