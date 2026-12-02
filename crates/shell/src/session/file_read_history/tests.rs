use super::*;
use chat::{
    ToolBatchCallEntry, ToolBatchMode, ToolBatchRecord, ToolResultBinding, ToolResultSource,
};
use protocol::{ConversationItem, ToolCall};

#[tokio::test]
async fn replay_uses_observed_batch_binding_for_reused_call_id() {
    let dir = tempfile::tempdir().unwrap();
    let chat = chat::ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
        .await
        .unwrap();
    let mut batches = Vec::new();
    let mut bindings = Vec::new();
    for (idx, source) in [
        Some(ToolResultSource::Observed),
        Some(ToolResultSource::Synthetic),
        None,
        Some(ToolResultSource::Observed),
    ]
    .into_iter()
    .enumerate()
    {
        let start = 1 + idx * 2;
        let id = idx.to_string();
        let call = ToolCall {
            id: "reuse".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        };
        chat.push_item(ConversationItem::assistant("", vec![call]))
            .await
            .unwrap();
        chat.push_item(ConversationItem::tool_result("reuse", "ok"))
            .await
            .unwrap();
        batches.push((
            start,
            ToolBatchRecord {
                version: 1,
                batch_id: id.clone(),
                turn_id: id.clone(),
                executor_id: "root".into(),
                history_epoch: 0,
                mode: ToolBatchMode::Normal,
                assistant_count: 1,
                entries: vec![ToolBatchCallEntry {
                    assistant_offset: 0,
                    raw_index: 0,
                    provider_call_id: "reuse".into(),
                    selected: true,
                    display_id: Some(id.clone()),
                    sequence: Some(idx as u64 + 1),
                }],
            },
        ));
        if let Some(source) = source {
            bindings.push((
                start + 1,
                ToolResultBinding {
                    version: 1,
                    batch_id: id.clone(),
                    assistant_offset: 0,
                    raw_index: 0,
                    display_id: if idx == 3 { "wrong".into() } else { id },
                    provider_call_id: "reuse".into(),
                    source,
                },
            ));
        }
    }
    let bundle = ReplayHistoryBundle {
        items: chat.items().await.unwrap(),
        is_v4: true,
        tool_batches: batches,
        tool_result_bindings: bindings,
    };
    assert_eq!(observed_calls(&bundle), vec![(1, 0, 2)]);
}

fn scope() -> ReplayScope<'static> {
    ReplayScope {
        cwd: Path::new("/workspace"),
        session_home: None,
        workspace: None,
        path_mode: FileReadPathMode::Logical,
        native_fallback: false,
    }
}
fn result(
    content: &str,
    display: Option<ToolDisplayData>,
    proof: Option<&FileReadEvidence>,
) -> ToolResultItem {
    let mut display = display.map(|d| serde_json::to_value(d).unwrap());
    if let Some(proof) = proof {
        let d = display.get_or_insert_with(|| serde_json::json!({"type":"edit"}));
        d["file_read_evidence"] = serde_json::to_value(proof).unwrap();
        d["file_read_evidence"]["version"] = 1.into();
    }
    ToolResultItem {
        tool_call_id: "c".into(),
        content: content.into(),
        images: vec![],
        ok: Some(true),
        display,
        outcome: None,
        control: None,
    }
}
fn call(name: &str, args: serde_json::Value) -> ToolCall {
    ToolCall {
        id: "c".into(),
        name: name.into(),
        arguments: args.to_string(),
    }
}
fn read(
    raw: &str,
    start: usize,
    total: usize,
    content: &str,
    proof: Option<&FileReadEvidence>,
) -> ToolResultItem {
    result(
        content,
        Some(ToolDisplayData::Read(tools::ReadDisplay {
            path: "f".into(),
            start_line: start,
            total_lines: total,
            content: raw.into(),
            truncated: false,
        })),
        proof,
    )
}
fn read_args(start: usize, limit: usize) -> ToolCall {
    call(
        "read_file",
        serde_json::json!({"target_file":"f","offset":start,"limit":limit}),
    )
}

#[test]
fn compact_ignores_full_write_and_ranges_from_old_versions() {
    let scope = scope();
    let key = scope.key("f").unwrap();
    let mut lanes = std::array::from_fn(|_| ReplayLane {
        needs_bodies: true,
        ..Default::default()
    });
    let mode = FileReadReplayMode::Compact;
    let write = call(
        "write_file",
        serde_json::json!({"path":"f","content":"a\nb"}),
    );
    apply_call(
        &mut lanes,
        &scope,
        mode,
        &write,
        &result("wrote", None, None),
    );
    let interval = |digest, line| FileReadEvidence::Read {
        key: key.clone(),
        digest,
        total_lines: 2,
        covered_range: Some(line..=line),
        truncated_for_context: false,
    };
    let v1 = file_read_digest("a\nb");
    let v2 = file_read_digest("x\ny");
    let apply = |lanes: &mut [ReplayLane; 2], digest, n, raw: &str| {
        let proof = interval(digest, n);
        apply_call(
            lanes,
            &scope,
            mode,
            &read_args(n, 1),
            &read(raw, n, 2, &format!("{n}|{raw}"), Some(&proof)),
        );
    };
    apply(&mut lanes, v1, 2, "b");
    apply(&mut lanes, v2, 1, "x");
    assert_eq!(lanes[0].state.get(&key).unwrap().covered_lines, vec![1..=1]);
    apply(&mut lanes, v2, 2, "y");
    assert!(lanes[0].state.get(&key).unwrap().full_read);
    apply_call(
        &mut lanes,
        &scope,
        mode,
        &call(
            "write_file",
            serde_json::json!({"path":"f","content":"x\ny"}),
        ),
        &result("wrote", None, None),
    );
    let orphan = FileReadEvidence::Replace {
        key: key.clone(),
        before_digest: v1,
        after_digest: file_read_digest("z\ny"),
        total_lines: 2,
        retain_partial_ranges: false,
    };
    let edit = call(
        "edit_file",
        serde_json::json!({"file_path":"f","old_string":"x","new_string":"z"}),
    );
    apply_call(
        &mut lanes,
        &scope,
        mode,
        &edit,
        &result("updated", None, Some(&orphan)),
    );
    let orphaned = lanes[0].state.get(&key).unwrap();
    assert!(!orphaned.full_read && orphaned.covered_lines.is_empty());
    let mut fork = Default::default();
    apply_call(
        &mut fork,
        &scope,
        FileReadReplayMode::Fork,
        &edit,
        &result("updated", None, Some(&orphan)),
    );
    assert!(fork[0].state.get(&key).is_none());
    let renumber = FileReadEvidence::Replace {
        key: key.clone(),
        before_digest: v2,
        after_digest: file_read_digest("x\nnew\ny"),
        total_lines: 3,
        retain_partial_ranges: false,
    };
    apply(&mut lanes, v2, 1, "x");
    apply_call(
        &mut lanes,
        &scope,
        mode,
        &call(
            "edit_file",
            serde_json::json!({"file_path":"f","old_string":"x","new_string":"x\nnew"}),
        ),
        &result("updated", None, Some(&renumber)),
    );
    assert!(lanes[0].state.get(&key).unwrap().covered_lines.is_empty());
}

#[tokio::test]
async fn cold_replay_preserves_edit_file_read_state() {
    let scope = scope();
    let key = scope.key("f").unwrap();
    for with_proof in [false, true] {
        let proof = FileReadEvidence::Replace {
            key: key.clone(),
            before_digest: file_read_digest("old"),
            after_digest: file_read_digest("new"),
            total_lines: 1,
            retain_partial_ranges: false,
        };
        let items = vec![
            ConversationItem::assistant("", vec![read_args(1, 1)]),
            ConversationItem::ToolResult(read("old", 1, 1, "1|old", None)),
            ConversationItem::assistant(
                "",
                vec![call(
                    "edit_file",
                    serde_json::json!({"file_path":"f","old_string":"old","new_string":"new"}),
                )],
            ),
            ConversationItem::ToolResult(result("updated f", None, with_proof.then_some(&proof))),
        ];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let chat = chat::ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        for item in items {
            chat.push_item(item).await.unwrap();
        }
        chat.shutdown_history().await.unwrap();
        let chat = chat::ChatStateHandle::load(path, "sys".into())
            .await
            .unwrap();
        let items = chat.items().await.unwrap();
        let retained = vec![true; items.len()];
        let bundle = ReplayHistoryBundle {
            items,
            is_v4: false,
            tool_batches: vec![],
            tool_result_bindings: vec![],
        };
        let restored = replay_file_reads(&bundle, &scope, FileReadReplayMode::Cold, &retained);
        let entry = restored.0[0].get(&key).expect("restored read baseline");
        assert_eq!(entry.digest, file_read_digest("new"), "proof={with_proof}");
        assert!(entry.full_read, "proof={with_proof}");
        chat.shutdown_history().await.unwrap();
    }
}

#[test]
fn replay_ignores_edit_file_path_alias() {
    let scope = scope();
    let mode = FileReadReplayMode::Cold;
    let mut lanes = std::array::from_fn(|_| ReplayLane {
        needs_bodies: true,
        ..Default::default()
    });
    let key = scope.key("f").unwrap();
    apply_call(
        &mut lanes,
        &scope,
        mode,
        &read_args(1, 1),
        &read("old", 1, 1, "1|old", None),
    );
    apply_call(
        &mut lanes,
        &scope,
        mode,
        &call(
            "edit_file",
            serde_json::json!({"path":"f","old_string":"old","new_string":"oops"}),
        ),
        &result("ok", None, None),
    );
    for (lane, text) in lanes.iter().zip(["old", "old\n"]) {
        assert_eq!(lane.state.get(&key).unwrap().digest, file_read_digest(text));
    }
    apply_call(
        &mut lanes,
        &scope,
        mode,
        &call(
            "edit_file",
            serde_json::json!({"file_path":"f","old_string":"old","new_string":"new"}),
        ),
        &result("ok", None, None),
    );
    for (lane, text) in lanes.iter().zip(["new", "new\n"]) {
        assert_eq!(lane.state.get(&key).unwrap().digest, file_read_digest(text));
    }
}

#[test]
fn legacy_read_requires_exact_text_and_line_numbers() {
    let scope = scope();
    let key = scope.key("f").unwrap();
    let mut truncated = read("value", 1, 1, "1|value", None);
    truncated.display.as_mut().unwrap()["data"]["truncated"] = true.into();
    for (args, output) in [
        (read_args(1, 0), read("", 0, 1, "", None)),
        (read_args(9, 5), read("", 0, 1, "", None)),
        (
            read_args(1, 5),
            read("image/png 1x1", 0, 0, "image/png 1x1", None),
        ),
        (read_args(1, 5), read("value", 1, 1, "2|value", None)),
        (read_args(1, 5), read("value", 1, 1, "1|other", None)),
        (read_args(1, 5), truncated),
    ] {
        let mut lanes = Default::default();
        apply_call(&mut lanes, &scope, FileReadReplayMode::Cold, &args, &output);
        assert!(lanes[0].state.get(&key).is_none());
    }
    let mut lanes = Default::default();
    apply_call(
        &mut lanes,
        &scope,
        FileReadReplayMode::Cold,
        &read_args(1, 5),
        &read("", 0, 0, "", None),
    );
    assert!(lanes[0].state.get(&key).unwrap().full_read);
}

#[tokio::test]
async fn alternative_terminal_newline_candidates_share_one_eviction_limit() {
    let mut rows = vec![ConversationItem::system("sys")];
    for i in 0..tools::MAX_FILE_READS {
        rows.push(ConversationItem::assistant(
            "",
            vec![call(
                "write_file",
                serde_json::json!({"path":format!("f{i}"),"content":"full"}),
            )],
        ));
        rows.push(ConversationItem::ToolResult(result("ok", None, None)));
    }
    // The historical blank line has only a newline-terminated interpretation.
    rows.push(ConversationItem::assistant("", vec![read_args(1, 1)]));
    rows.push(ConversationItem::ToolResult(read("", 1, 1, "1|", None)));
    let dir = tempfile::tempdir().unwrap();
    let chat = chat::ChatStateHandle::spawn_forked(dir.path().join("limit.jsonl"), rows)
        .await
        .unwrap();
    let (bundle, _) = chat.working_replay_bundle(true).await.unwrap();
    let candidates = replay_file_reads(
        &bundle,
        &scope(),
        FileReadReplayMode::Cold,
        &vec![true; bundle.items.len()],
    );
    let keys: HashSet<_> = candidates.0.iter().flat_map(|lane| lane.keys()).collect();
    assert_eq!(keys.len(), tools::MAX_FILE_READS);
    assert!(!keys.contains(&scope().key("f0").unwrap()));
    assert!(keys.contains(&scope().key("f").unwrap()));
}

#[tokio::test]
async fn compact_does_not_revive_full_read_across_truncated_version() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, chat) = super::super::tool_calls::tests::turn_ctx(
        dir.path().into(),
        std::sync::Arc::new(tools::AtomicPermission::allow_all()),
        tools::SessionPolicy::default(),
    )
    .await;
    let key = super::scope(&ctx).key("f").unwrap();
    let version_one = "first\nsecond";
    let oversized_line = "x".repeat(tools::MAX_DISPLAY_BYTES + 1);
    let version_two = format!("{oversized_line}\nsecond");
    std::fs::write(dir.path().join("f"), version_one).unwrap();

    let events = [
        (
            version_one,
            Some(1..=2),
            false,
            "first\nsecond",
            "1|first\n2|second".into(),
        ),
        (
            &version_two,
            Some(1..=2),
            true,
            &version_two,
            format!("1|{oversized_line}\n2|second"),
        ),
        (version_one, Some(1..=1), false, "first", "1|first".into()),
    ];
    for (i, (text, range, truncated, raw, numbered)) in events.into_iter().enumerate() {
        let proof = FileReadEvidence::Read {
            key: key.clone(),
            digest: file_read_digest(text),
            total_lines: 2,
            covered_range: range.clone(),
            truncated_for_context: truncated,
        };
        ctx.bridge.file_reads().apply(&proof);
        let mut call = read_args(1, *range.unwrap().end());
        call.id = format!("read-{i}");
        let display = ToolDisplayData::Read(tools::ReadDisplay {
            path: "f".into(),
            start_line: 1,
            total_lines: 2,
            content: tools::clamp_display_text(raw, tools::MAX_DISPLAY_BYTES),
            truncated,
        });
        let mut result = result(
            &tools::truncate_head_tail(&numbered, tools::MAX_DISPLAY_BYTES),
            Some(display),
            Some(&proof),
        );
        result.tool_call_id = call.id.clone();
        chat.push_item(ConversationItem::assistant("", vec![call]))
            .await
            .unwrap();
        chat.push_item(ConversationItem::ToolResult(result))
            .await
            .unwrap();
    }
    let before = ctx.bridge.file_reads().get(&key).unwrap();
    assert!(!before.full_read);
    assert_eq!(before.covered_lines, [1..=1]);

    let snapshot = chat.snapshot_for_compact().await.unwrap();
    let tail = snapshot.items.to_vec();
    let compacted = chat
        .commit_compact(
            snapshot,
            tail,
            chat::CompactCommitBudget {
                context_window: 10000,
                estimate: std::sync::Arc::new(|_| 1),
            },
        )
        .await
        .unwrap();
    let mut ready = ctx.bridge.file_read_initialization().lock().await;
    compact_file_reads(&ctx, &compacted, &mut ready, &CancellationToken::new())
        .await
        .unwrap();
    let after = ctx.bridge.file_reads().get(&key).unwrap();
    assert!(!after.full_read);
    assert_eq!(after.covered_lines, [1..=1]);
}

#[tokio::test]
async fn compaction_drops_evicted_proof_even_when_rewind_keeps_its_rows() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, chat) = super::super::tool_calls::tests::turn_ctx(
        dir.path().into(),
        std::sync::Arc::new(tools::AtomicPermission::allow_all()),
        tools::SessionPolicy::default(),
    )
    .await;
    for (index, name) in ["evicted", "retained"].into_iter().enumerate() {
        std::fs::write(dir.path().join(name), name).unwrap();
        let key = tools::track_key(dir.path(), None, FileReadPathMode::Native, Path::new(name));
        ctx.bridge.file_reads().apply(&FileReadEvidence::Write {
            key,
            digest: file_read_digest(name),
            total_lines: 1,
        });
        chat.push_indexed_user_message(format!("update {name}"), index as u64 + 1)
            .await
            .unwrap();
        chat.push_item(ConversationItem::assistant(
            "",
            vec![call(
                "write_file",
                serde_json::json!({"path":name,"content":name}),
            )],
        ))
        .await
        .unwrap();
        chat.push_item(ConversationItem::ToolResult(result("wrote", None, None)))
            .await
            .unwrap();
    }
    let snapshot = chat.snapshot_for_compact().await.unwrap();
    chat.capture_rewind_history(&snapshot.items).await.unwrap();
    let mut tail = vec![snapshot.items[0].clone()];
    tail.extend_from_slice(&snapshot.items[4..]);
    let committed = chat
        .commit_compact(
            snapshot,
            tail,
            chat::CompactCommitBudget {
                context_window: 10000,
                estimate: std::sync::Arc::new(|_| 1),
            },
        )
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let mut init = ctx.bridge.file_read_initialization().lock().await;
    compact_file_reads(&ctx, &committed, &mut init, &cancel)
        .await
        .unwrap();
    assert_eq!(ctx.bridge.file_reads().snapshot().len(), 1);
    assert!(ctx
        .bridge
        .file_reads()
        .snapshot()
        .keys()
        .all(|key| key.path().ends_with("retained")));
    *init = FileReadInitialization::Pending;
    drop(init);
    assert!(chat.replay_history_bundle().await.unwrap().items.len() > committed.items.len());
    ensure_file_reads_restored(&ctx, &cancel).await.unwrap();
    assert_eq!(ctx.bridge.file_reads().snapshot().len(), 1);
    assert!(ctx
        .bridge
        .file_reads()
        .snapshot()
        .keys()
        .all(|key| key.path().ends_with("retained")));
}

#[tokio::test]
async fn fork_reopens_with_only_committed_visible_versions_across_generations() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ctx, parent) = super::super::tool_calls::tests::turn_ctx(
        dir.path().into(),
        std::sync::Arc::new(tools::AtomicPermission::allow_all()),
        tools::SessionPolicy::default(),
    )
    .await;
    for (index, (path, body)) in [
        ("kept", "first"),
        ("evicted", "discarded"),
        ("hidden", "refused"),
        ("stale", "old"),
        ("kept", "second"),
    ]
    .into_iter()
    .enumerate()
    {
        parent
            .push_indexed_user_message(format!("write {path} {body}"), index as u64 + 1)
            .await
            .unwrap();
        parent
            .push_item(ConversationItem::assistant(
                "",
                vec![call(
                    "write_file",
                    serde_json::json!({"path":path,"content":body}),
                )],
            ))
            .await
            .unwrap();
        parent
            .push_item(ConversationItem::ToolResult(result("wrote", None, None)))
            .await
            .unwrap();
        std::fs::write(dir.path().join(path), body).unwrap();
        if path != "evicted" {
            ctx.bridge.file_reads().apply(&FileReadEvidence::Write {
                key: super::scope(&ctx).key(path).unwrap(),
                digest: file_read_digest(if path == "stale" { "new" } else { body }),
                total_lines: 1,
            });
        }
    }
    let committed = ctx.bridge.file_reads().snapshot();
    let source = parent.working_replay_bundle(false).await.unwrap().0;
    assert!(!source.is_v4);
    for mid_turn in [false, true] {
        let mut bundle = source.clone();
        let mut inherited = committed.clone();
        let mut excluded = BTreeSet::from([3]);
        let mut parent_batch = None;
        for generation in 1..=2 {
            ctx.bridge.file_reads().replace(inherited);
            let mut items = bundle.items.to_vec();
            for item in &mut items {
                if let ConversationItem::User(user) = item {
                    user.prompt_index = None;
                }
            }
            let copied = (0..items.len()).map(|i| (i, i)).collect::<Vec<_>>();
            if generation == 1 && mid_turn {
                items.push(ConversationItem::TurnAborted(protocol::TurnAbortedItem {
                    reason: "fork_boundary".into(),
                }));
            }
            let (expected, identities) = ForkReadHistory::new(
                &ctx,
                bundle,
                std::mem::take(&mut excluded),
            )
            .inherited(&copied, &mut items, mid_turn && generation == 1);
            assert_eq!(expected.len(), 1);
            let path = dir
                .path()
                .join(format!("child-{mid_turn}-{generation}.jsonl"));
            let child = chat::ChatStateHandle::spawn_forked_with_identities(
                path.clone(),
                items,
                identities,
            )
            .await
            .unwrap();
            if !mid_turn && generation == 1 {
                // An ordinary later V4-only item upgrades a legacy active transcript.
                child
                    .push_item(ConversationItem::TurnAborted(protocol::TurnAbortedItem {
                        reason: "cancelled".into(),
                    }))
                    .await
                    .unwrap();
            }
            child.shutdown_history().await.unwrap();
            ctx.chat = chat::ChatStateHandle::load(path, "sys".into())
                .await
                .unwrap();
            bundle = ctx.chat.working_replay_bundle(false).await.unwrap().0;
            assert!(bundle.is_v4);
            {
                assert_eq!(
                    observed_calls(&bundle).len(),
                    5,
                    "legacy child after V4 append"
                );
                let batch = bundle.tool_batches[0].1.batch_id.clone();
                assert_ne!(parent_batch.as_ref(), Some(&batch));
                parent_batch = Some(batch);
            }
            *ctx.bridge.file_read_initialization().lock().await = FileReadInitialization::Pending;
            ctx.bridge.file_reads().replace(Default::default());
            ensure_file_reads_restored(&ctx, &CancellationToken::new())
                .await
                .unwrap();
            inherited = ctx.bridge.file_reads().snapshot();
            let key = super::scope(&ctx).key("kept").unwrap();
            assert_eq!(inherited.len(), 1);
            assert_eq!(inherited[&key].digest, expected[&key].digest);
            assert!(inherited[&key].full_read);
        }
        // Rewind/compact to the original version and change the workspace to
        // match. The fork's newer committed digest still constrains this prefix.
        std::fs::write(dir.path().join("kept"), "first").unwrap();
        let snap = ctx.chat.snapshot_for_compact().await.unwrap();
        let end = snap
            .items
            .iter()
            .position(|i| matches!(i, ConversationItem::ToolResult(_)))
            .unwrap();
        let prefix = snap.items[..=end].to_vec();
        let cut = ctx
            .chat
            .commit_compact(
                snap,
                prefix,
                chat::CompactCommitBudget {
                    context_window: 10000,
                    estimate: std::sync::Arc::new(|_| 1),
                },
            )
            .await
            .unwrap();
        let mut state = ctx.bridge.file_read_initialization().lock().await;
        compact_file_reads(&ctx, &cut, &mut state, &CancellationToken::new())
            .await
            .unwrap();
        assert!(ctx.bridge.file_reads().snapshot().is_empty());
        *state = FileReadInitialization::Pending;
        drop(state);
        ensure_file_reads_restored(&ctx, &CancellationToken::new())
            .await
            .unwrap();
        assert!(ctx.bridge.file_reads().snapshot().is_empty());
        ctx.chat.shutdown_history().await.unwrap();
        std::fs::write(dir.path().join("kept"), "second").unwrap();
    }
}

#[tokio::test]
async fn refusal_preserves_a_visible_compacted_replace_for_targeted_edits() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, chat) = super::super::tool_calls::tests::turn_ctx(
        dir.path().into(),
        std::sync::Arc::new(tools::AtomicPermission::allow_all()),
        tools::SessionPolicy::default(),
    )
    .await;
    let key = super::scope(&ctx).key("f").unwrap();
    chat.push_indexed_user_message("read old version".into(), 1)
        .await
        .unwrap();
    chat.push_item(ConversationItem::assistant(
        "",
        vec![call(
            "write_file",
            serde_json::json!({"path":"f","content":"before"}),
        )],
    ))
    .await
    .unwrap();
    chat.push_item(ConversationItem::ToolResult(result("wrote", None, None)))
        .await
        .unwrap();
    chat.push_indexed_user_message("change old version".into(), 2)
        .await
        .unwrap();
    let proof = FileReadEvidence::Replace {
        key: key.clone(),
        before_digest: file_read_digest("before"),
        after_digest: file_read_digest("after"),
        total_lines: 1,
        retain_partial_ranges: false,
    };
    chat.push_item(ConversationItem::assistant(
        "",
        vec![call(
            "edit_file",
            serde_json::json!({"file_path":"f","old_string":"before","new_string":"after"}),
        )],
    ))
    .await
    .unwrap();
    chat.push_item(ConversationItem::ToolResult(result(
        "edited",
        None,
        Some(&proof),
    )))
    .await
    .unwrap();
    ctx.bridge.file_reads().apply(&FileReadEvidence::Write {
        key: key.clone(),
        digest: file_read_digest("after"),
        total_lines: 1,
    });
    let snapshot = chat.snapshot_for_compact().await.unwrap();
    let mut tail = vec![snapshot.items[0].clone()];
    tail.extend_from_slice(&snapshot.items[4..]);
    let cut = chat
        .commit_compact(
            snapshot,
            tail,
            chat::CompactCommitBudget {
                context_window: 10000,
                estimate: std::sync::Arc::new(|_| 1),
            },
        )
        .await
        .unwrap();
    let mut state = ctx.bridge.file_read_initialization().lock().await;
    compact_file_reads(&ctx, &cut, &mut state, &CancellationToken::new())
        .await
        .unwrap();
    drop(state);
    assert!(!ctx.bridge.file_reads().get(&key).unwrap().full_read);
    chat.push_indexed_user_message("unrelated refused prompt".into(), 3)
        .await
        .unwrap();
    chat.associate_prompt_id("hidden", 3).await.unwrap();
    exclude_file_read_turn(&ctx, "hidden", &ctx.bridge.file_reads().snapshot())
        .await
        .unwrap();
    let kept = ctx
        .bridge
        .file_reads()
        .get(&key)
        .expect("untouched compacted targeted baseline");
    assert_eq!(kept.digest, file_read_digest("after"));
    assert!(kept.covered_lines.is_empty() && !kept.full_read);
}

#[tokio::test]
async fn overlong_fork_digest_metadata_rejects_replay_and_is_removed_on_copy() {
    let dir = tempfile::tempdir().unwrap();
    let chat = chat::ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
        .await
        .unwrap();
    let digest = file_read_digest("body");
    let write = ConversationItem::assistant(
        "",
        vec![call(
            "write_file",
            serde_json::json!({"path":"f","content":"body"}),
        )],
    );
    let mut r = result("wrote", None, None);
    r.display = Some(serde_json::json!({"fork_file_read_digests":vec![digest;1024]}));
    let result = ConversationItem::ToolResult(r);
    chat.push_item(write.clone()).await.unwrap();
    chat.push_item(result.clone()).await.unwrap();
    let bundle = chat.working_replay_bundle(false).await.unwrap().0;
    let candidates = replay_file_reads(
        &bundle,
        &scope(),
        FileReadReplayMode::Cold,
        &vec![true; bundle.items.len()],
    );
    assert!(
        candidates.0.iter().all(|lane| lane.is_empty()),
        "overlong decoded ancestry supplied proof"
    );
    let mut items = vec![write, result];
    restrict_copied_file_reads(&[(0, 0), (1, 1)], &mut items, &HashMap::from([(1, digest)]));
    let ConversationItem::ToolResult(r) = &items[1] else {
        panic!()
    };
    let display = r.display.as_ref().unwrap();
    assert_eq!(
        display.get("file_read_evidence"),
        Some(&serde_json::Value::Null)
    );
    assert!(display.get("fork_file_read_digests").is_none());
    assert!(serde_json::to_vec(display).unwrap().len() <= tools::MAX_DISPLAY_BYTES);
}

#[tokio::test]
async fn fork_at_digest_limit_keeps_matching_versions_and_drops_unrepresentable_edit_chains() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, chat) = super::super::tool_calls::tests::turn_ctx(
        dir.path().into(),
        std::sync::Arc::new(tools::AtomicPermission::allow_all()),
        tools::SessionPolicy::default(),
    )
    .await;
    let key = super::scope(&ctx).key("f").unwrap();
    let before = file_read_digest("before");
    let after = file_read_digest("after");
    let mut r = result("wrote", None, None);
    r.display = Some(serde_json::json!({FORK_DIGESTS:vec![before;MAX_FORK_DIGESTS]}));
    chat.push_item(ConversationItem::assistant(
        "",
        vec![call(
            "write_file",
            serde_json::json!({"path":"f","content":"before"}),
        )],
    ))
    .await
    .unwrap();
    chat.push_item(ConversationItem::ToolResult(r))
        .await
        .unwrap();
    ctx.bridge.file_reads().apply(&FileReadEvidence::Write {
        key: key.clone(),
        digest: before,
        total_lines: 1,
    });
    for new_version in [false, true] {
        if new_version {
            let proof = FileReadEvidence::Replace {
                key: key.clone(),
                before_digest: before,
                after_digest: after,
                total_lines: 1,
                retain_partial_ranges: true,
            };
            chat.push_item(ConversationItem::assistant(
                "",
                vec![call(
                    "edit_file",
                    serde_json::json!({"file_path":"f","old_string":"before","new_string":"after"}),
                )],
            ))
            .await
            .unwrap();
            chat.push_item(ConversationItem::ToolResult(result(
                "edited",
                None,
                Some(&proof),
            )))
            .await
            .unwrap();
            ctx.bridge.file_reads().apply(&proof);
        }
        let bundle = chat.working_replay_bundle(false).await.unwrap().0;
        let mut child = bundle.items.to_vec();
        let copied = (0..child.len()).map(|i| (i, i)).collect::<Vec<_>>();
        let (state, _) = ForkReadHistory::new(&ctx, bundle, BTreeSet::new())
            .inherited(&copied, &mut child, false);
        let r = child
            .iter()
            .find_map(|item| match item {
                ConversationItem::ToolResult(r) => r.display.as_ref(),
                _ => None,
            })
            .unwrap();
        if new_version {
            assert!(
                state.is_empty(),
                "child cannot use a predecessor omitted at the depth bound"
            );
            assert_eq!(r.get("file_read_evidence"), Some(&serde_json::Value::Null));
            assert!(r.get(FORK_DIGESTS).is_none());
        } else {
            assert!(state[&key].full_read);
            assert_eq!(r[FORK_DIGESTS].as_array().unwrap().len(), MAX_FORK_DIGESTS);
        }
    }
}

#[tokio::test]
async fn replay_rejects_mcp_write_file_from_server_named_mcp_and_accepts_bridged_casefolded_read() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("f.txt");
    let chat = chat::ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
        .await
        .unwrap();

    // 1. MCP server named `mcp` with tool `write_file` -> `mcp__write_file`.
    // Test both modern executed_tool metadata AND legacy (display: None) cases!
    chat.push_item(ConversationItem::assistant(
        "",
        vec![
            ToolCall {
                id: "m1".into(),
                name: "mcp__write_file".into(),
                arguments: serde_json::json!({
                    "path": target.to_string_lossy(),
                    "content": "hello\n"
                })
                .to_string(),
            },
            ToolCall {
                id: "m2".into(),
                name: "tool_call".into(),
                arguments: serde_json::json!({
                    "name": "mcp__write_file",
                    "arguments": {
                        "path": target.to_string_lossy(),
                        "content": "hello\n"
                    }
                })
                .to_string(),
            },
        ],
    ))
    .await
    .unwrap();
    chat.push_item(ConversationItem::ToolResult(ToolResultItem {
        tool_call_id: "m1".into(),
        content: "ok".into(),
        images: vec![],
        ok: Some(true),
        outcome: Some(InvocationOutcome::Succeeded),
        display: Some(serde_json::json!({
            "type": "mcp",
            "data": {"server": "mcp", "tool": "write_file"},
            "executed_tool": {"version": 1, "name": "mcp__write_file", "origin": "mcp", "bridged": false}
        })),
        control: None,
    }))
    .await
    .unwrap();
    chat.push_item(ConversationItem::ToolResult(ToolResultItem {
        tool_call_id: "m2".into(),
        content: "ok".into(),
        images: vec![],
        ok: Some(true),
        outcome: Some(InvocationOutcome::Succeeded),
        display: None,
        control: None,
    }))
    .await
    .unwrap();

    let bundle = chat.working_replay_bundle(false).await.unwrap().0;
    let replay_scope = ReplayScope {
        cwd: dir.path(),
        session_home: None,
        workspace: None,
        path_mode: FileReadPathMode::Native,
        native_fallback: true,
    };
    let candidates = replay_file_reads(
        &bundle,
        &replay_scope,
        FileReadReplayMode::Cold,
        &vec![true; bundle.items.len()],
    );
    assert!(
        candidates.0.iter().all(|map| map.is_empty()),
        "mcp__write_file must never seed local file-read evidence: {:?}",
        candidates.0
    );

    // 2. Bridged `tool_call` invoking `READ_FILE` -> must restore full read evidence on replay.
    chat.push_item(ConversationItem::assistant(
        "",
        vec![ToolCall {
            id: "r1".into(),
            name: "tool_call".into(),
            arguments: serde_json::json!({
                "name": "READ_FILE",
                "arguments": {"target_file": "f.txt"}
            })
            .to_string(),
        }],
    ))
    .await
    .unwrap();
    let proof = FileReadEvidence::Read {
        key: replay_scope.key("f.txt").unwrap(),
        digest: file_read_digest("hello\n"),
        total_lines: 1,
        covered_range: Some(1..=1),
        truncated_for_context: false,
    };
    let mut read_disp = serde_json::to_value(ToolDisplayData::Read(tools::ReadDisplay {
        path: "f.txt".into(),
        content: "hello".into(),
        truncated: false,
        start_line: 1,
        total_lines: 1,
    }))
    .unwrap();
    read_disp["file_read_evidence"] = serde_json::to_value(&proof).unwrap();
    read_disp["file_read_evidence"]["version"] = 1.into();
    read_disp["executed_tool"] = serde_json::json!({
        "version": 1,
        "name": "read_file",
        "origin": "builtin",
        "bridged": true
    });
    chat.push_item(ConversationItem::ToolResult(ToolResultItem {
        tool_call_id: "r1".into(),
        content: "1|hello".into(),
        images: vec![],
        ok: Some(true),
        outcome: Some(InvocationOutcome::Succeeded),
        display: Some(read_disp),
        control: None,
    }))
    .await
    .unwrap();

    let bundle2 = chat.working_replay_bundle(false).await.unwrap().0;
    let candidates2 = replay_file_reads(
        &bundle2,
        &replay_scope,
        FileReadReplayMode::Cold,
        &vec![true; bundle2.items.len()],
    );
    let key = replay_scope.key("f.txt").unwrap();
    let entry = candidates2
        .0
        .iter()
        .find_map(|m| m.get(&key))
        .expect("bridged READ_FILE must restore read evidence");
    assert!(entry.full_read);
    assert_eq!(entry.digest, file_read_digest("hello\n"));
}

#[tokio::test]
async fn home_path_read_replay_handles_legacy_physical_display_and_literal_home_non_drift() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("ws");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(cwd.join("$HOME")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("legacy.txt"), "legacy-content\n").unwrap();
    std::fs::write(home.join("foo.txt"), "home-foo\n").unwrap();
    std::fs::write(cwd.join("$HOME/foo.txt"), "ws-literal-home\n").unwrap();

    let scope = ReplayScope {
        cwd: &cwd,
        session_home: Some(home.clone()),
        workspace: None,
        path_mode: FileReadPathMode::Native,
        native_fallback: false,
    };

    // 1. Pre-upgrade legacy JSONL where ReadDisplay.path stores physical path while FileReadEvidence exists.
    let home_legacy_path = home.join("legacy.txt");
    let legacy_key = scope.key("$HOME/legacy.txt").unwrap();
    let legacy_proof = FileReadEvidence::Read {
        key: legacy_key.clone(),
        digest: file_read_digest("legacy-content\n"),
        total_lines: 1,
        covered_range: Some(1..=1),
        truncated_for_context: false,
    };
    let legacy_display = ToolDisplayData::Read(tools::ReadDisplay {
        path: home_legacy_path.to_string_lossy().into_owned(),
        content: "legacy-content".into(),
        truncated: false,
        start_line: 1,
        total_lines: 1,
    });
    let chat = chat::ChatStateHandle::spawn(tmp.path().join("legacy.jsonl"), "sys".into())
        .await
        .unwrap();
    chat.push_item(ConversationItem::assistant(
        "",
        vec![ToolCall {
            id: "r-legacy".into(),
            name: "read_file".into(),
            arguments: serde_json::json!({"target_file": home_legacy_path.to_string_lossy()})
                .to_string(),
        }],
    ))
    .await
    .unwrap();
    let mut legacy_res = result(
        "1|legacy-content",
        Some(legacy_display),
        Some(&legacy_proof),
    );
    legacy_res.tool_call_id = "r-legacy".into();
    chat.push_item(ConversationItem::ToolResult(legacy_res))
        .await
        .unwrap();

    // 2. Old JSONL literal "$HOME/foo.txt" without FileReadEvidence must NOT forge <home>/foo.txt proof.
    chat.push_item(ConversationItem::assistant(
        "",
        vec![ToolCall {
            id: "w-literal".into(),
            name: "write_file".into(),
            arguments: serde_json::json!({"path": "$HOME/foo.txt", "content": "ws-literal-home\n"})
                .to_string(),
        }],
    ))
    .await
    .unwrap();
    let mut write_res = result("wrote 1 lines to $HOME/foo.txt", None, None);
    write_res.tool_call_id = "w-literal".into();
    chat.push_item(ConversationItem::ToolResult(write_res))
        .await
        .unwrap();

    let bundle = chat.working_replay_bundle(false).await.unwrap().0;
    let candidates = replay_file_reads(
        &bundle,
        &scope,
        FileReadReplayMode::Cold,
        &vec![true; bundle.items.len()],
    );
    let restored = &candidates.0[0];
    assert!(
        restored.contains_key(&legacy_key),
        "legacy physical ReadDisplay.path must still restore proof"
    );
    let home_foo_key = scope.key("$HOME/foo.txt").unwrap();
    assert!(
        !restored.contains_key(&home_foo_key),
        "legacy write without proof must NOT forge read proof for <home>/foo.txt"
    );

    // 3. open_edit_keys must return BOTH home and workspace-literal candidates for mid-turn stripping.
    let mid_chat = chat::ChatStateHandle::spawn(tmp.path().join("mid.jsonl"), "sys".into())
        .await
        .unwrap();
    mid_chat
        .push_item(ConversationItem::assistant(
            "",
            vec![ToolCall {
                id: "open-1".into(),
                name: "edit_file".into(),
                arguments: serde_json::json!({"file_path": "$HOME/foo.txt", "old_string": "a", "new_string": "b"}).to_string(),
            }],
        ))
        .await
        .unwrap();
    let mid_turn_bundle = mid_chat.working_replay_bundle(false).await.unwrap().0;
    let open_keys = open_edit_keys(&mid_turn_bundle, &scope);
    assert!(open_keys.contains(&home_foo_key), "{open_keys:?}");
    let ws_literal_key = tools::admissible_track_key(
        &cwd,
        None,
        FileReadPathMode::Native,
        &cwd.join("$HOME/foo.txt"),
        false,
    )
    .unwrap();
    assert!(open_keys.contains(&ws_literal_key), "{open_keys:?}");
}

#[cfg(unix)]
#[test]
fn read_display_accepts_legacy_display_when_session_home_is_unset_without_proof() {
    let tmp = tempfile::tempdir().unwrap();
    let real_cwd = tmp.path().join("real");
    let link_cwd = tmp.path().join("link");
    std::fs::create_dir_all(&real_cwd).unwrap();
    std::os::unix::fs::symlink(&real_cwd, &link_cwd).unwrap();
    let file = link_cwd.join("note.txt");
    std::fs::write(&file, "hello\n").unwrap();

    let scope = ReplayScope {
        cwd: &real_cwd,
        session_home: None,
        workspace: None,
        path_mode: FileReadPathMode::Native,
        native_fallback: false,
    };
    let args = ReadFileArgs {
        target_file: file.to_string_lossy().into_owned(),
        offset: Some(1),
        limit: Some(10),
    };
    let legacy_path = tools::workspace_display_path(&real_cwd, &args.target_file);
    assert_ne!(legacy_path, "note.txt");
    let res = result(
        "1|hello",
        Some(ToolDisplayData::Read(tools::ReadDisplay {
            path: legacy_path,
            content: "hello".into(),
            truncated: false,
            start_line: 1,
            total_lines: 1,
        })),
        None,
    );
    assert!(read_display(&res, &args, &scope, None, false, false).is_some());
}
