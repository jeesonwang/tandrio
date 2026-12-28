//! Cross-language fixture. Regenerate with UPDATE_TOOL_RESULTS_FIXTURE=1 cargo test -p chat --lib measurement_fixture.
use super::*;
use crate::{history_items::HistoryItems, readonly_results::RequestProjection};
use protocol::{InvocationOutcome, ToolCall, ToolResultItem};
use serde_json::json;
use tools::{
    implementations::read_file::{ReadFileArgs, ReadFileTool},
    Tool, ToolContext,
};

#[tokio::test]
async fn measurement_fixture_matches_native_writer_and_projection() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("input"),
        "a deterministic numbered line for testing the projection of a repeated file read\n",
    )
    .unwrap();
    let ctx = ToolContext::new(dir.path().to_owned(), Default::default())
        .with_file_reads(Default::default(), Default::default());
    let args = r#"{"file_path":"input"}"#;
    let read = ReadFileTool
        .run(&ctx, serde_json::from_str::<ReadFileArgs>(args).unwrap())
        .await;
    let mut proof = serde_json::to_value(read.file_read_evidence.unwrap()).unwrap();
    // Keep the real digest and range, but never store host-specific paths.
    proof["key"] =
        json!({"namespace":"native","workspace_root":"/workspace","path":"/workspace/input"});
    proof["version"] = json!(1);
    let display = json!({
        "type": "read",
        "data": {
            "path": "input", "start_line": 1, "total_lines": 1,
            "truncated": false, "content": read.prompt_text
        },
        "file_read_evidence": proof,
        "executed_tool": {"version": 1, "name": "read_file", "origin": "builtin", "bridged": false}
    });
    let mcp_display = json!({
        "executed_tool": {"version": 1, "name": "docs__query", "origin": "mcp", "bridged": true}
    });
    let call = |id: &str, name: &str, arguments: &str| ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: arguments.into(),
    };
    let mut items = vec![
        ConversationItem::assistant("", vec![call("a", "read_file", args)]),
        ConversationItem::assistant(
            "",
            vec![
                call("a", "bash", "{}"),
                call("b", "read_file", args),
                call("c", "tool_call", r#"{"name":"docs__query","arguments":{}}"#),
                call("d", "grep", "{}"),
            ],
        ),
    ];
    let initial = crate::IdentityWatermark {
        version: 1,
        namespace: "0123456789abcdef0123456789abcdef".into(),
        history_epoch: 0,
        next_sequence: 1,
    };
    let request = crate::ToolBatchRequest {
        mode: crate::ToolBatchMode::Normal,
        turn_id: "turn".into(),
        executor_id: "executor".into(),
        session_id: "session".into(),
    };
    let (planned, watermark) = crate::identity_batch::plan_tool_batch(
        &[],
        &[],
        &[],
        &items,
        &request,
        0,
        Some(&initial),
        None,
        None,
    )
    .unwrap();
    let (batch, last) = planned.unwrap();
    let mut bindings = vec![None; items.len()];
    for entry in batch.entries.iter().filter(|e| e.selected) {
        let id = entry.provider_call_id.clone();
        let synthetic = id == "d";
        let mcp = id == "c";
        bindings.push(Some(crate::ToolResultBinding {
            version: 1,
            batch_id: batch.batch_id.clone(),
            assistant_offset: entry.assistant_offset,
            raw_index: entry.raw_index,
            display_id: entry.display_id.clone().unwrap(),
            provider_call_id: id.clone(),
            source: if synthetic {
                crate::ToolResultSource::Synthetic
            } else {
                crate::ToolResultSource::Observed
            },
        }));
        items.push(if synthetic {
            ConversationItem::tool_result(id, protocol::INTERRUPTED_TOOL_RESULT)
        } else {
            ConversationItem::ToolResult(ToolResultItem {
                tool_call_id: id,
                ok: Some(true),
                outcome: Some(InvocationOutcome::Succeeded),
                control: None,
                content: if mcp {
                    r#"{ "result": "ok" }"#.into()
                } else {
                    read.prompt_text.clone()
                },
                display: Some(if mcp { &mcp_display } else { &display }.clone()),
                images: if mcp {
                    vec![protocol::ImageRef::path("test.png")]
                } else {
                    vec![]
                },
            })
        });
    }
    let mut batches = vec![None; items.len()];
    batches[last] = Some(batch);
    let path = dir.path().join("session.jsonl");
    write_jsonl_file_atomic_keeping_raw_v4(
        &path,
        &items,
        &[],
        V4WriteView {
            version_floor: JSONL_SCHEMA_VERSION,
            watermark: Some(&watermark),
            tool_batches: &batches,
            tool_result_bindings: &bindings,
        },
    )
    .await
    .unwrap();
    let loaded = read_jsonl_transcript(&path).unwrap();
    assert_eq!(loaded.items, items);
    let observed = crate::observed_call_triples(
        &loaded.items,
        true,
        |i| loaded.tool_batches[i].as_ref(),
        |i| loaded.tool_result_bindings[i].as_ref(),
    );
    assert_eq!(observed, [(0, 0, 2), (1, 1, 3), (1, 2, 4)]);
    assert_eq!(crate::estimate_items_tokens(&items[4..5]), 6005);
    let history = HistoryItems::adopt_with_identities(
        loaded.items,
        loaded.tool_batches,
        loaded.tool_result_bindings,
        None,
    )
    .unwrap();
    let projected = RequestProjection::new(&history, true, &Default::default(), 0);
    assert_eq!(
        projected.shortened,
        [(
            3,
            "[read_file unchanged] See the earlier read of this file and range."
        )]
    );
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/tests/fixtures/tool_results_v4.jsonl");
    if std::env::var("UPDATE_TOOL_RESULTS_FIXTURE").as_deref() == Ok("1") {
        std::fs::create_dir_all(fixture.parent().unwrap()).unwrap();
        std::fs::copy(&path, &fixture).unwrap();
    }
    let golden = read_jsonl_transcript(&fixture).unwrap();
    assert_eq!(golden.items, items);
    assert_eq!(golden.tool_batches, batches);
    assert_eq!(golden.tool_result_bindings, bindings);
    assert_eq!(golden.watermark, Some(watermark));
}

#[test]
fn measurement_fixture_wire_cases_match_native_decoder() {
    let cases = include_str!("../../../../scripts/tests/fixtures/tool_result_wire_cases.jsonl");
    let base = include_str!("../../../../scripts/tests/fixtures/tool_results_v4.jsonl");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sample.jsonl");
    for (index, line) in cases.lines().enumerate() {
        let case: serde_json::Value = serde_json::from_str(line).unwrap();
        std::fs::write(&path, format!("{base}\n{}\n", case["item"])).unwrap();
        assert_eq!(
            read_jsonl_transcript(&path).is_ok(),
            case["valid"].as_bool().unwrap(),
            "wire case {}",
            index + 1
        );
    }
}

#[tokio::test]
async fn measurement_fixture_compaction_keeps_one_overlapping_call() {
    let mut archive = vec![ConversationItem::system("fixture")];
    let mut batches = vec![None];
    let mut bindings = vec![None];
    let mut watermark = crate::IdentityWatermark {
        version: 1,
        namespace: "0123456789abcdef0123456789abcdef".into(),
        history_epoch: 0,
        next_sequence: 1,
    };
    // Identical provider IDs, arguments and text in distinct real batches.
    for prompt in 1..=2 {
        let request = crate::ToolBatchRequest {
            mode: crate::ToolBatchMode::Normal,
            turn_id: format!("turn-{prompt}"),
            executor_id: "executor".into(),
            session_id: "session".into(),
        };
        let assistant = ConversationItem::assistant(
            "",
            vec![ToolCall {
                id: "x".into(),
                name: "bash".into(),
                arguments: "{}".into(),
            }],
        );
        let (planned, next) = crate::identity_batch::plan_tool_batch(
            &archive,
            &batches,
            &bindings,
            std::slice::from_ref(&assistant),
            &request,
            0,
            Some(&watermark),
            None,
            None,
        )
        .unwrap();
        let (batch, _) = planned.unwrap();
        let binding = crate::ToolResultBinding {
            version: 1,
            batch_id: batch.batch_id.clone(),
            assistant_offset: 0,
            raw_index: 0,
            display_id: batch.entries[0].display_id.clone().unwrap(),
            provider_call_id: "x".into(),
            source: crate::ToolResultSource::Observed,
        };
        archive.extend([
            ConversationItem::indexed_user("run", prompt),
            assistant,
            ConversationItem::tool_result("x", "same"),
        ]);
        batches.extend([None, Some(batch), None]);
        bindings.extend([None, None, Some(binding)]);
        watermark = next;
    }
    let mut live = crate::compact::assemble_compacted_history(&archive, "summary").unwrap();
    assert_eq!(
        crate::compact::merge_rewind_history(&archive, &live),
        archive
    );
    live.push(
        serde_json::from_value(json!({
            "type": "assistant", "content": "Compaction completed.\n\nsummary",
            "display": {
                "id": "fallback-01234567-89ab-7def-8123-456789abcdef",
                "source": {"owner": {"session_id": "session"}, "history_epoch": 1},
                "fallback": "compaction_summary"
            }
        }))
        .unwrap(),
    );
    live.push(ConversationItem::assistant("continued", vec![]));
    let selected =
        protocol::RequestBuilder::selected_indices(&live, &Default::default()).collect::<Vec<_>>();
    assert_eq!(selected, [0, 1, 2, 3, 4, 6]);
    let archive = HistoryItems::adopt_with_identities(archive, batches, bindings, None).unwrap();
    check_compact_pair("compacted_v4", archive, live, watermark, 1).await;
}

#[tokio::test]
async fn measurement_fixture_clipped_progress_preserves_multiple_assistant_slots() {
    let call = |id: &str| {
        ConversationItem::assistant(
            "",
            vec![ToolCall {
                id: id.into(),
                name: "bash".into(),
                arguments: "{}".into(),
            }],
        )
    };
    let items = vec![
        ConversationItem::system("fixture"),
        ConversationItem::indexed_user("run", 1),
        call("x"),
        ConversationItem::tool_result("x", "same"),
        ConversationItem::indexed_user("run", 2),
        ConversationItem::assistant_with_phase(
            "progress",
            vec![],
            Some(protocol::AssistantPhase::Commentary),
        ),
        call("x"),
        call("y"),
        ConversationItem::tool_result("x", "same"),
        ConversationItem::tool_result("y", "same"),
    ];
    let mut archive = HistoryItems::adopt(items, None).unwrap();
    let watermark = crate::identity_batch::upgrade_legacy_observations(
        &mut archive,
        "clipped_v4",
        crate::IdentityWatermark::new("00001111222233334444555566667777".into(), 0),
    )
    .unwrap()
    .unwrap();
    let live = crate::assemble_compacted_history_with(
        &archive,
        "summary",
        crate::CompactAssembleOptions {
            tail_token_budget: crate::estimate_items_tokens(&archive[6..]),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(live[2..6], archive[6..]);
    check_compact_pair("clipped_v4", archive, live, watermark, 2).await;
}

async fn check_compact_pair(
    stem: &str,
    archive: HistoryItems,
    live: Vec<ConversationItem>,
    mut watermark: crate::IdentityWatermark,
    live_count: usize,
) {
    let dir = tempfile::tempdir().unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/tests/fixtures");
    let mut live = HistoryItems::adopt(live, None).unwrap();
    crate::actor::attach_compact_identities(&archive, &mut live).unwrap();
    let merged = archive.merged_replay_bundle(&live, true).unwrap();
    assert_eq!(merged.observed_calls().len(), live_count + 1);
    assert_eq!(merged.tool_result_bindings.len(), live_count + 1);
    for (suffix, items, epoch) in [(".rewind_history", archive, 0), ("", live, 1)] {
        let name = format!("{stem}.jsonl{suffix}");
        let path = dir.path().join(&name);
        watermark.history_epoch = epoch;
        let selected_batches = items.tool_batches_vec();
        let selected_bindings = items.tool_result_bindings_vec();
        write_jsonl_file_atomic_keeping_raw_v4(
            &path,
            &items,
            &[],
            V4WriteView {
                version_floor: JSONL_SCHEMA_VERSION,
                watermark: Some(&watermark),
                tool_batches: &selected_batches,
                tool_result_bindings: &selected_bindings,
            },
        )
        .await
        .unwrap();
        let golden = fixtures.join(name);
        if std::env::var("UPDATE_TOOL_RESULTS_FIXTURE").as_deref() == Ok("1") {
            std::fs::copy(&path, &golden).unwrap();
        }
        assert_eq!(
            std::fs::read(golden).unwrap(),
            std::fs::read(&path).unwrap()
        );
        let loaded = read_jsonl_transcript(&path).unwrap();
        let observed = crate::observed_call_triples(
            &loaded.items,
            true,
            |i| loaded.tool_batches[i].as_ref(),
            |i| loaded.tool_result_bindings[i].as_ref(),
        );
        assert_eq!(observed.len(), live_count + usize::from(epoch == 0));
    }
}

#[tokio::test]
async fn measurement_fixture_cancelled_legacy_compaction_keeps_the_overlap_once() {
    let dir = tempfile::tempdir().unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/tests/fixtures");
    let source =
        read_jsonl_transcript(&fixtures.join("compacted_v4.jsonl.rewind_history")).unwrap();
    // Keep only the plain conversation for the V3 archive. The copied call
    // and a later, independent call intentionally have the same provider ID.
    let archive = HistoryItems::adopt(source.items, None).unwrap();
    let mut live = crate::assemble_compacted_history(&archive, "summary").unwrap();
    live.extend([
        ConversationItem::indexed_user("again", 3),
        archive[5].clone(),
        archive[6].clone(),
        ConversationItem::TurnAborted(protocol::TurnAbortedItem {
            reason: "cancelled".into(),
        }),
    ]);
    let mut live = HistoryItems::adopt(live, None).unwrap();
    let watermark = crate::identity_batch::upgrade_legacy_observations(
        &mut live,
        "migrated_v4",
        crate::IdentityWatermark::new("11112222333344445555666677778888".into(), 1),
    )
    .unwrap()
    .unwrap();
    for (name, items, version, wm) in [
        ("migrated_v4.jsonl.rewind_history", &archive, 3, None),
        ("migrated_v4.jsonl", &live, 4, Some(&watermark)),
    ] {
        let path = dir.path().join(name);
        write_jsonl_file_atomic_keeping_raw_v4(
            &path,
            items,
            &[],
            V4WriteView {
                version_floor: version,
                watermark: wm,
                tool_batches: &items.tool_batches_vec(),
                tool_result_bindings: &items.tool_result_bindings_vec(),
            },
        )
        .await
        .unwrap();
        let golden = fixtures.join(name);
        if std::env::var("UPDATE_TOOL_RESULTS_FIXTURE").as_deref() == Ok("1") {
            std::fs::copy(&path, &golden).unwrap();
        }
        assert_eq!(
            std::fs::read(golden).unwrap(),
            std::fs::read(&path).unwrap()
        );
    }
    let chat = crate::ChatStateHandle::load(dir.path().join("migrated_v4.jsonl"), "fixture".into())
        .await
        .unwrap();
    let replay = chat.replay_history_bundle().await.unwrap();
    assert_eq!(replay.observed_calls().len(), 3);
    let working = chat.working_replay_bundle(false).await.unwrap().0;
    assert_eq!(working.observed_calls().len(), 2);
    assert_eq!(
        &replay.tool_result_bindings[1].1,
        &working.tool_result_bindings[0].1
    );
    assert_ne!(
        &replay.tool_result_bindings[1].1,
        &replay.tool_result_bindings[2].1
    );
}

#[test]
fn measurement_fixture_identical_calls_after_summary_keep_distinct_v4_bindings() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/tests/fixtures/compacted_v4.jsonl.rewind_history");
    let loaded = read_jsonl_transcript(&path).unwrap();
    // Put both occurrences under one prompt, separated only by compaction.
    // The working tail can be empty when the earlier batch exceeds its budget.
    let archive = HistoryItems::adopt_with_identities(
        loaded.items[..4].to_vec(),
        loaded.tool_batches[..4].to_vec(),
        loaded.tool_result_bindings[..4].to_vec(),
        None,
    )
    .unwrap();
    let mut live =
        crate::compact::assemble_compacted_history(&loaded.items[..2], "summary").unwrap();
    let mut batches = vec![None; live.len()];
    let mut bindings = vec![None; live.len()];
    live.extend_from_slice(&loaded.items[5..]);
    batches.extend_from_slice(&loaded.tool_batches[5..]);
    bindings.extend_from_slice(&loaded.tool_result_bindings[5..]);
    let live = HistoryItems::adopt_with_identities(live, batches, bindings, None).unwrap();
    let replay = archive.merged_replay_bundle(&live, true).unwrap();
    assert_eq!(replay.observed_calls().len(), 2);
    assert_eq!(replay.tool_batches.len(), 2);
    assert_eq!(replay.tool_result_bindings.len(), 2);
}
