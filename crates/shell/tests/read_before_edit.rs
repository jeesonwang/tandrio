use agent::AgentDefinition;
use chat::ChatStateHandle;
use protocol::{ApiBackend, ConversationItem, ConversationResponse, ProviderScope, ToolCall};
use sampler::{scripted_handle, SamplingEvent, ScriptedResponse};
use shell::{AgentHost, FollowUpRoute, SessionCommand, SessionHandle, SessionWiring, TurnOutcome};
use std::sync::Arc;
use tokio::sync::oneshot;
use tools::AtomicPermission;

fn call(id: &str, name: &str, args: serde_json::Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: args.to_string(),
    }
}

fn response(calls: Vec<ToolCall>) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant("done", calls),
    }])
}

async fn prompt(handle: &SessionHandle, id: &str, text: &str) {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: id.into(),
        text: text.into(),
        route: FollowUpRoute::Queue,
        accepted_to: None,
        client_submission: None,
        respond_to: tx,
        image_spans: vec![],
    });
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), rx)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn file_mentions_only_authorize_requests_that_include_the_attachment() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    std::fs::write(&path, "one\ntwo\n").unwrap();
    let replace = |id, old, new| {
        call(
            id,
            "search_replace",
            serde_json::json!({"file_path":"a","old_string":old,"new_string":new}),
        )
    };
    let scripts = vec![
        response(vec![replace("first", "one", "1")]),
        ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: sampler::SamplingError::ContextWindowExceeded,
        }]),
        ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                format!(
                    "<summary>\nretained attachment test\n{}\n</summary>",
                    "x".repeat(500)
                ),
                vec![],
            ),
        }]),
        response(vec![replace("next", "two", "2")]),
        response(vec![]),
        response(vec![replace("absent", "1", "oops")]),
        response(vec![]),
    ];
    let (sampler, probe) = scripted_handle(scripts);
    let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    for i in 0..5 {
        chat.push_user_message(format!("previous prompt {i}"))
            .await
            .unwrap();
        chat.push_item(ConversationItem::assistant(
            format!("previous reply {i}"),
            vec![],
        ))
        .await
        .unwrap();
    }
    let handle = AgentHost::new_session_with_handles_and_max_turns(
        dir.path().into(),
        AgentDefinition::builtin(),
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::allow_all()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "model",
        )),
        None,
    );
    prompt(&handle, "first", "update @a").await;
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "1\n2\n");
    assert!(probe.captured_requests().iter().any(|request| request.items.iter().any(|item|
        matches!(item, ConversationItem::SystemReminder(reminder) if reminder.content.contains("retained attachment test")))));
    prompt(&handle, "later", "edit again").await;
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "1\n2\n");
    let items = chat.items().await.unwrap();
    let results: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) => Some(result),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 3);
    let display = results[0].display.as_ref().unwrap();
    assert_eq!(display["file_read_evidence"]["version"], 1);
    let _: tools::ToolDisplayData = serde_json::from_value(display.clone()).unwrap();
    assert!(!results[0].content.contains("file_read_evidence"));
    assert_eq!(results[2].ok, Some(false));
}

fn scripted_session(
    cwd: &std::path::Path,
    chat: ChatStateHandle,
    scripts: Vec<ScriptedResponse>,
) -> SessionHandle {
    scripted_session_mode(cwd, chat, scripts, false)
}

fn scripted_session_mode(
    cwd: &std::path::Path,
    chat: ChatStateHandle,
    scripts: Vec<ScriptedResponse>,
    persisted: bool,
) -> SessionHandle {
    let mut wiring = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "model",
    ));
    if persisted {
        wiring = wiring.with_delivery_policy(shell::EventDeliveryPolicy::Reliable(
            protocol::ContentBudget::new(2048, 64 * 1024 * 1024),
        ));
    }
    AgentHost::new_session_with_handles_and_max_turns(
        cwd.into(),
        AgentDefinition::builtin(),
        scripted_handle(scripts).0,
        chat,
        Arc::new(AtomicPermission::allow_all()),
        wiring,
        None,
    )
}

#[tokio::test]
async fn cold_resume_first_batch_keeps_early_read() {
    for persisted in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let read = |id, name| call(id, "read_file", serde_json::json!({"target_file":name}));
        let write = |id, path| {
            call(
                id,
                "write_file",
                serde_json::json!({"path":path,"content":"updated"}),
            )
        };
        for name in ["unchanged", "changed", "early", "mentioned"] {
            std::fs::write(dir.path().join(name), "before\n").unwrap();
        }
        let chat = ChatStateHandle::spawn(session.clone(), "sys".into())
            .await
            .unwrap();
        let first = scripted_session_mode(
            dir.path(),
            chat.clone(),
            vec![
                response(vec![read("r1", "unchanged"), read("r2", "changed")]),
                response(vec![]),
            ],
            persisted,
        );
        prompt(&first, "before", "read files").await;
        chat.shutdown_history().await.unwrap();
        drop(first);
        std::fs::write(dir.path().join("changed"), "AFTER!\n").unwrap();
        let chat = ChatStateHandle::load(session, "sys".into()).await.unwrap();
        let resumed = scripted_session_mode(
            dir.path(),
            chat.clone(),
            vec![
                response(vec![
                    read("early", "early"),
                    write("write-early", "early"),
                    write("write-old", "unchanged"),
                    write("write-stale", "changed"),
                    write("write-mention", "mentioned"),
                ]),
                response(vec![]),
            ],
            persisted,
        );
        prompt(&resumed, "after", "edit files including @mentioned").await;
        assert_eq!(
            std::fs::read_to_string(dir.path().join("unchanged")).unwrap(),
            "updated",
            "restore unchanged complete read"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("changed")).unwrap(),
            "AFTER!\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("early")).unwrap(),
            "updated"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("mentioned")).unwrap(),
            "updated"
        );
        let bundle = chat.working_replay_bundle(true).await.unwrap().0;
        assert_eq!(bundle.is_v4, persisted);
    }
}

#[tokio::test]
async fn rewind_rebuilds_only_committed_surviving_evidence() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["past", "future"] {
        std::fs::write(dir.path().join(name), "original").unwrap();
    }
    let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let read = |name| {
        response(vec![call(
            name,
            "read_file",
            serde_json::json!({"target_file":name}),
        )])
    };
    let write = |name| {
        call(
            name,
            "write_file",
            serde_json::json!({"path":name,"content":"updated"}),
        )
    };
    let handle = scripted_session(
        dir.path(),
        chat,
        vec![
            read("past"),
            response(vec![]),
            read("future"),
            response(vec![]),
            response(vec![write("past"), write("future")]),
            response(vec![]),
        ],
    );
    prompt(&handle, "first", "first").await;
    prompt(&handle, "second", "second").await;
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target: Some(2),
        respond_to: tx,
    });
    assert_eq!(rx.await.unwrap().message, "rewound");
    prompt(&handle, "third", "third").await;
    assert_eq!(
        std::fs::read_to_string(dir.path().join("past")).unwrap(),
        "updated"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("future")).unwrap(),
        "original"
    );
}

#[tokio::test]
async fn resume_does_not_promote_default_page_after_truncate() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("paged");
    let page = "x\n".repeat(1000);
    std::fs::write(&file, format!("{page}last\n")).unwrap();
    let chat = ChatStateHandle::spawn(dir.path().join("original.jsonl"), "sys".into())
        .await
        .unwrap();
    let first = scripted_session(
        dir.path(),
        chat.clone(),
        vec![
            response(vec![call(
                "read",
                "read_file",
                serde_json::json!({"target_file":"paged"}),
            )]),
            response(vec![]),
        ],
    );
    prompt(&first, "read", "read default page").await;
    let original = chat.items().await.unwrap();
    std::fs::write(&file, &page).unwrap();
    for legacy in [false, true] {
        let mut items = original.to_vec();
        let result = items
            .iter_mut()
            .find_map(|item| match item {
                ConversationItem::ToolResult(r) => Some(r),
                _ => None,
            })
            .unwrap();
        assert_eq!(result.content.lines().count(), 1000);
        assert_eq!(
            result.display.as_ref().unwrap()["data"]["total_lines"],
            1001
        );
        if legacy {
            assert!(result
                .display
                .as_mut()
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove("file_read_evidence")
                .is_some());
        }
        let chat =
            ChatStateHandle::spawn_forked(dir.path().join(format!("paged-{legacy}.jsonl")), items)
                .await
                .unwrap();
        let resumed = scripted_session(
            dir.path(),
            chat.clone(),
            vec![
                response(vec![call(
                    "write",
                    "write_file",
                    serde_json::json!({"path":"paged","content":"wrong"}),
                )]),
                response(vec![]),
            ],
        );
        prompt(&resumed, "after", "overwrite").await;
        assert_eq!(std::fs::read_to_string(&file).unwrap(), page);
        assert!(chat.items().await.unwrap().iter().any(|item|matches!(item,ConversationItem::ToolResult(r) if r.tool_call_id=="write" && r.content.contains("before editing"))));
    }
}

#[tokio::test]
async fn refusal_removes_read_proof_from_both_refusal_forms() {
    for terminal_response in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let read = |name| call(name, "read_file", serde_json::json!({"target_file":name}));
        let write = |name| {
            call(
                name,
                "write_file",
                serde_json::json!({"path":name,"content":"changed"}),
            )
        };
        for name in ["visible", "refused"] {
            std::fs::write(dir.path().join(name), "before").unwrap();
        }
        let refusal = if terminal_response {
            let mut r = ConversationResponse::assistant("refused", vec![]);
            r.stop_reason = Some(protocol::StopReason::ProviderRefusal);
            ScriptedResponse::Events(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: r,
            }])
        } else {
            ScriptedResponse::Events(vec![SamplingEvent::Error {
                request_id: String::new(),
                error: sampler::SamplingError::ProviderRefusal {
                    message: "refused".into(),
                },
            }])
        };
        let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
            .await
            .unwrap();
        let h = scripted_session(
            dir.path(),
            chat.clone(),
            vec![
                response(vec![read("visible")]),
                response(vec![]),
                response(vec![read("refused")]),
                refusal,
                response(vec![write("visible"), write("refused")]),
                response(vec![]),
            ],
        );
        prompt(&h, "first", "read visible").await;
        let (tx, rx) = oneshot::channel();
        h.send(SessionCommand::Prompt {
            prompt_id: "refusal".into(),
            text: "hidden request".into(),
            route: FollowUpRoute::Queue,
            accepted_to: None,
            client_submission: None,
            respond_to: tx,
            image_spans: vec![],
        });
        rx.await.unwrap();
        assert!(!chat
            .model_context_items()
            .await
            .unwrap()
            .iter()
            .any(|i| matches!(i,ConversationItem::User(u) if u.content=="hidden request")));
        prompt(&h, "third", "overwrite").await;
        assert_eq!(
            std::fs::read_to_string(dir.path().join("visible")).unwrap(),
            "changed"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("refused")).unwrap(),
            "before",
            "terminal_response={terminal_response}"
        );
    }
}

#[tokio::test]
async fn binary_candidate_does_not_block_restoration_of_other_files() {
    let dir = tempfile::tempdir().unwrap();
    let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
        .await
        .unwrap();
    for name in ["good", "binary"] {
        std::fs::write(dir.path().join(name), "text").unwrap();
    }
    let reads = ["good", "binary"]
        .map(|name| call(name, "read_file", serde_json::json!({"target_file":name})));
    let h = scripted_session(
        dir.path(),
        chat.clone(),
        vec![response(reads.into()), response(vec![])],
    );
    prompt(&h, "before", "read both").await;
    chat.shutdown_history().await.unwrap();
    std::fs::write(dir.path().join("binary"), [255, 254]).unwrap();
    let chat = ChatStateHandle::load(dir.path().join("s.jsonl"), "sys".into())
        .await
        .unwrap();
    let h = scripted_session(
        dir.path(),
        chat,
        vec![
            response(vec![call(
                "write",
                "write_file",
                serde_json::json!({"path":"good","content":"changed"}),
            )]),
            response(vec![]),
        ],
    );
    prompt(&h, "after", "write good").await;
    assert_eq!(
        std::fs::read_to_string(dir.path().join("good")).unwrap(),
        "changed"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn legacy_parent_directory_read_does_not_seed_lexical_sibling() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("physical/sub")).unwrap();
    std::os::unix::fs::symlink(dir.path().join("physical/sub"), dir.path().join("link")).unwrap();
    for path in ["physical/f", "f"] {
        std::fs::write(dir.path().join(path), "same bytes").unwrap();
    }
    let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
        .await
        .unwrap();
    let h = scripted_session(
        dir.path(),
        chat.clone(),
        vec![
            response(vec![call(
                "read",
                "read_file",
                serde_json::json!({"target_file":"link/../f"}),
            )]),
            response(vec![]),
        ],
    );
    prompt(&h, "before", "read physical f").await;
    assert!(chat.items().await.unwrap().iter().any(|i|matches!(i,ConversationItem::ToolResult(r) if r.content=="1|same bytes" && r.display.as_ref().unwrap().get("file_read_evidence").is_none())));
    chat.shutdown_history().await.unwrap();
    let chat = ChatStateHandle::load(dir.path().join("s.jsonl"), "sys".into())
        .await
        .unwrap();
    let h = scripted_session(
        dir.path(),
        chat,
        vec![
            response(vec![call(
                "write",
                "write_file",
                serde_json::json!({"path":"f","content":"changed"}),
            )]),
            response(vec![]),
        ],
    );
    prompt(&h, "after", "write sibling").await;
    assert_eq!(
        std::fs::read_to_string(dir.path().join("f")).unwrap(),
        "same bytes"
    );
}

#[tokio::test]
async fn refused_terminal_tools_execute_without_publishing_hidden_reads() {
    for persisted in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        for name in ["hidden", "later"] {
            std::fs::write(dir.path().join(name), "before").unwrap();
        }
        let read = |id, name| call(id, "read_file", serde_json::json!({"target_file":name}));
        let write = |id, name, body| {
            call(
                id,
                "write_file",
                serde_json::json!({"path":name,"content":body}),
            )
        };
        let first = read("terminal-read", "hidden");
        let mut terminal = ConversationResponse::assistant(
            "refusal",
            vec![
                first.clone(),
                write("terminal-edit", "hidden", "same batch"),
            ],
        );
        terminal.stop_reason = Some(protocol::StopReason::ProviderRefusal);
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let h = scripted_session_mode(
            dir.path(),
            chat.clone(),
            vec![
                ScriptedResponse::Events(vec![
                    SamplingEvent::ToolCallReady {
                        request_id: String::new(),
                        tool_index: 0,
                        call: first,
                    },
                    SamplingEvent::Completed {
                        request_id: String::new(),
                        response: terminal,
                    },
                ]),
                response(vec![read("later-read", "later")]),
                response(vec![]),
                response(vec![
                    write("next-hidden", "hidden", "wrong"),
                    write("next-later", "later", "wrong"),
                ]),
                response(vec![]),
            ],
            persisted,
        );
        prompt(&h, "refused", "tools in a refused turn").await;
        assert_eq!(
            std::fs::read_to_string(dir.path().join("hidden")).unwrap(),
            "same batch"
        );
        let rows = chat.items().await.unwrap();
        for id in ["terminal-read", "terminal-edit", "later-read"] {
            assert!(rows.iter().any(|i|matches!(i,ConversationItem::ToolResult(r) if r.tool_call_id==id && r.ok==Some(true))),"{id}");
        }
        assert!(!chat.model_context_items().await.unwrap().iter().any(
            |i| matches!(i,ConversationItem::ToolResult(r) if r.tool_call_id=="terminal-read")
        ));
        if persisted {
            h.send(SessionCommand::ReleaseTurn {
                prompt_id: "refused".into(),
            });
        }
        prompt(&h, "next", "write both").await;
        assert_eq!(
            std::fs::read_to_string(dir.path().join("hidden")).unwrap(),
            "same batch",
            "persisted={persisted}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("later")).unwrap(),
            "before",
            "persisted={persisted}"
        );
    }
}

#[tokio::test]
async fn native_v4_child_binds_new_observations_and_keeps_the_streamed_call_identity() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    for name in [
        "parent",
        "fresh",
        "wrong",
        "streamed",
        "duplicate",
        "empty-a",
        "empty-b",
    ] {
        std::fs::write(cwd.join(name), "old").unwrap();
    }
    let read = |id, path| call(id, "read_file", serde_json::json!({"target_file":path}));
    let write = |id, path, body| {
        call(
            id,
            "write_file",
            serde_json::json!({"path":path,"content":body}),
        )
    };
    let parent = ChatStateHandle::spawn(cwd.join("p.jsonl"), "sys".into())
        .await
        .unwrap();
    let h = scripted_session(
        cwd,
        parent.clone(),
        vec![
            response(vec![read("parent-read", "parent")]),
            response(vec![]),
        ],
    );
    prompt(&h, "p", "read parent").await;
    let source = parent.working_replay_bundle(false).await.unwrap().0;
    assert!(!source.is_v4);
    let p=source.items.iter().position(|i| matches!(i,ConversationItem::Assistant(a) if a.tool_calls.iter().any(|c|c.id=="parent-read"))).unwrap();
    let r = source
        .items
        .iter()
        .position(|i| matches!(i,ConversationItem::ToolResult(r) if r.tool_call_id=="parent-read"))
        .unwrap();
    let path = cwd.join("child.jsonl");
    let child = ChatStateHandle::spawn_forked_with_identities(
        path.clone(),
        source.items.to_vec(),
        chat::ForkToolHistory {
            is_v4: true,
            legacy_observed: vec![(p, 0, r)],
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let mut terminal = ConversationResponse::assistant(
        "",
        vec![read("fresh-id", "fresh"), write("mismatch", "wrong", "old")],
    );
    std::fs::write(cwd.join("empty-a"), "left").unwrap();
    std::fs::write(cwd.join("empty-b"), "right").unwrap();
    terminal.items.push(ConversationItem::assistant(
        "",
        vec![
            read("fresh-id", "duplicate"),
            read("", "empty-a"),
            read("", "empty-b"),
        ],
    ));
    let h = scripted_session(
        cwd,
        child.clone(),
        vec![
            ScriptedResponse::Events(vec![
                SamplingEvent::ToolCallReady {
                    request_id: String::new(),
                    tool_index: 0,
                    call: read("fresh-id", "fresh"),
                },
                SamplingEvent::ToolCallReady {
                    request_id: String::new(),
                    tool_index: 1,
                    call: read("mismatch", "streamed"),
                },
                SamplingEvent::Completed {
                    request_id: String::new(),
                    response: terminal,
                },
            ]),
            response(vec![]),
        ],
    );
    let mut events = h.subscribe().unwrap();
    prompt(&h, "c", "stream tools").await;
    let mut finished = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let shell::SessionEvent::ToolFinished { call_id, .. } = event {
            finished.push(call_id);
        }
    }
    let live = child.working_replay_bundle(false).await.unwrap().0;
    assert!(
        live.tool_result_bindings
            .iter()
            .any(|(_, b)| b.provider_call_id == "fresh-id"),
        "missing native child read binding"
    );
    assert!(
        finished.contains(&"fresh-id".to_string()) && finished.contains(&"mismatch".to_string())
    );
    assert!(finished.iter().all(|id| !id.starts_with("tool:v4:")));
    child.shutdown_history().await.unwrap();
    let child = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let saved = child.working_replay_bundle(false).await.unwrap().0;
    assert_eq!(saved.tool_result_bindings, live.tool_result_bindings);
    let batch = &saved.tool_batches.last().unwrap().1;
    assert_eq!(
        batch
            .entries
            .iter()
            .map(|e| (e.assistant_offset, e.raw_index, e.selected))
            .collect::<Vec<_>>(),
        vec![
            (0, 0, true),
            (0, 1, true),
            (1, 0, false),
            (1, 1, true),
            (1, 2, true)
        ]
    );
    let (_, fresh) = saved
        .tool_result_bindings
        .iter()
        .find(|(_, b)| b.provider_call_id == "fresh-id")
        .unwrap();
    assert_eq!(fresh.batch_id, batch.batch_id);
    assert_eq!(fresh.assistant_offset, 0);
    assert_eq!(fresh.raw_index, 0);
    assert_eq!(
        fresh.display_id,
        batch.entries[0].display_id.clone().unwrap()
    );
    assert_eq!(fresh.source, chat::ToolResultSource::Observed);
    let (mismatch_row, mismatch) = saved
        .tool_result_bindings
        .iter()
        .find(|(_, b)| b.provider_call_id == "mismatch")
        .unwrap();
    assert_eq!(mismatch.source, chat::ToolResultSource::Synthetic);
    assert!(
        matches!(&saved.items[*mismatch_row],ConversationItem::ToolResult(r) if r.content=="1|old" && r.ok==Some(true) && r.display.as_ref().unwrap()["file_read_evidence"].is_null())
    );
    for (raw, text) in [(1, "1|left"), (2, "1|right")] {
        let (row, b) = saved
            .tool_result_bindings
            .iter()
            .find(|(_, b)| {
                b.batch_id == batch.batch_id && b.assistant_offset == 1 && b.raw_index == raw
            })
            .unwrap();
        assert!(b.provider_call_id.is_empty());
        assert!(
            matches!(&saved.items[*row],ConversationItem::ToolResult(r) if r.content==text && r.ok==Some(true))
        );
    }
    let resumed = scripted_session(
        cwd,
        child,
        vec![
            response(vec![
                write("ok", "fresh", "changed"),
                write("wrong", "wrong", "bad"),
                write("streamed", "streamed", "bad"),
                write("dup", "duplicate", "bad"),
            ]),
            response(vec![]),
        ],
    );
    prompt(&resumed, "resume", "edit candidates").await;
    assert_eq!(
        std::fs::read_to_string(cwd.join("fresh")).unwrap(),
        "changed"
    );
    for name in ["wrong", "streamed", "duplicate"] {
        assert_eq!(
            std::fs::read_to_string(cwd.join(name)).unwrap(),
            "old",
            "{name}"
        );
    }
}

#[tokio::test]
async fn native_stream_mismatch_cannot_replay_a_metadata_free_legacy_write() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    for path in ["actual", "claimed"] {
        std::fs::write(cwd.join(path), "old").unwrap();
    }
    let path = cwd.join("s.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let claimed = |body| {
        call(
            "id",
            "write_file",
            serde_json::json!({"path":"claimed","content":body}),
        )
    };
    let h = scripted_session(
        cwd,
        chat.clone(),
        vec![
            ScriptedResponse::Events(vec![
                SamplingEvent::ToolCallReady {
                    request_id: String::new(),
                    tool_index: 0,
                    call: call(
                        "id",
                        "read_file",
                        serde_json::json!({"target_file":"actual"}),
                    ),
                },
                SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant("", vec![claimed("old")]),
                },
            ]),
            response(vec![]),
        ],
    );
    prompt(&h, "first", "inspect").await;
    assert!(!chat.working_replay_bundle(false).await.unwrap().0.is_v4);
    chat.shutdown_history().await.unwrap();
    let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let h = scripted_session(
        cwd,
        chat,
        vec![response(vec![claimed("wrong")]), response(vec![])],
    );
    prompt(&h, "next", "edit").await;
    assert_eq!(std::fs::read_to_string(cwd.join("claimed")).unwrap(), "old");
}
