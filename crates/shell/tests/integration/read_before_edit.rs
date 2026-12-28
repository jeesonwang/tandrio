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
        .unwrap_or_else(|_| panic!("prompt {id} timed out"))
        .unwrap();
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "prompt {id}: {outcome:?}"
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
            "edit_file",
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
                    sampler::scripted::summary_body(500)
                ),
                vec![],
            ),
        }]),
        response(vec![replace("next", "two", "2")]),
        response(vec![]),
        response(vec![write_file("absent", "a", "oops")]),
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
        let read = |id, name| call(id, "read_file", serde_json::json!({"file_path":name}));
        let write = |id, path| {
            call(
                id,
                "write_file",
                serde_json::json!({"file_path":path,"content":"updated"}),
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
                    write("write-pending", "early"),
                    write("write-old", "unchanged"),
                    write("write-stale", "changed"),
                    write("write-mention", "mentioned"),
                ]),
                response(vec![write("write-early", "early")]),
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
        assert_tool(&chat, "write-pending", Failed, "pending read_file").await;
        for id in ["write-old", "write-early", "write-mention"] {
            assert_tool(&chat, id, Succeeded, "wrote").await;
        }
        assert_tool(&chat, "write-stale", Failed, "read_file").await;
        let bundle = chat.working_replay_bundle(true).await.unwrap().0;
        assert_eq!(bundle.is_v4, persisted);
    }
}

#[tokio::test]
async fn rewind_rebuilds_only_committed_surviving_evidence() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["past", "future", "changed"] {
        std::fs::write(dir.path().join(name), "original").unwrap();
    }
    let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let handle = scripted_session(
        dir.path(),
        chat.clone(),
        vec![
            response(vec![
                read_file("read-past", "past"),
                read_file("read-changed", "changed"),
            ]),
            response(vec![]),
            response(vec![read_file("read-future", "future")]),
            response(vec![]),
            response(vec![
                write_file("write-past", "past", "updated"),
                write_file("write-future", "future", "wrong"),
                write_file("write-changed", "changed", "wrong"),
            ]),
            response(vec![]),
        ],
    );
    prompt(&handle, "first", "first").await;
    prompt(&handle, "second", "second").await;
    std::fs::write(dir.path().join("changed"), "external").unwrap();
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target: Some(2),
        respond_to: tx,
    });
    assert_eq!(rx.await.unwrap().message, "rewound");
    prompt(&handle, "third", "third").await;
    assert_tool(&chat, "write-past", Succeeded, "wrote").await;
    assert_tool(&chat, "write-future", Failed, "read_file").await;
    assert_tool(&chat, "write-changed", Failed, "read_file").await;
    assert_eq!(
        std::fs::read(dir.path().join("changed")).unwrap(),
        b"external"
    );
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
async fn cold_resume_skips_a_read_target_replaced_by_directory() {
    let dir = tempfile::tempdir().unwrap();
    cold_resume_skips_non_regular_target(dir.path(), |path| std::fs::create_dir(path).unwrap())
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn cold_resume_skips_a_read_target_replaced_by_unix_socket() {
    // Keep the workspace short enough for the Unix socket address limit.
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    cold_resume_skips_non_regular_target(dir.path(), |path| {
        drop(std::os::unix::net::UnixListener::bind(path).unwrap());
    })
    .await;
}

async fn cold_resume_skips_non_regular_target(
    cwd: &std::path::Path,
    replace_target: impl FnOnce(&std::path::Path),
) {
    let changed = cwd.join("changed");
    let retained = cwd.join("retained");
    std::fs::write(&changed, "before").unwrap();
    std::fs::write(&retained, "before").unwrap();
    let path = cwd.join("session.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let first = scripted_session(
        cwd,
        chat.clone(),
        vec![
            response(vec![
                read_file("old", "changed"),
                read_file("keep", "retained"),
            ]),
            response(vec![]),
        ],
    );
    prompt(&first, "before", "read both files").await;
    first.shutdown().await.unwrap();
    chat.shutdown_history().await.unwrap();
    std::fs::remove_file(&changed).unwrap();
    replace_target(&changed);
    let replacement_type = std::fs::symlink_metadata(&changed).unwrap().file_type();

    let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let resumed = scripted_session(
        cwd,
        chat.clone(),
        vec![
            response(vec![write_file("update", "retained", "updated")]),
            response(vec![]),
        ],
    );
    prompt(&resumed, "after", "update the unchanged file").await;
    assert_tool(&chat, "update", Succeeded, "wrote").await;
    assert_eq!(std::fs::read_to_string(&retained).unwrap(), "updated");
    assert_eq!(
        std::fs::symlink_metadata(changed).unwrap().file_type(),
        replacement_type
    );
}

#[tokio::test]
async fn cold_resume_keeps_the_version_from_the_latest_truncated_read() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let target = cwd.join("target");
    let session = cwd.join("session.jsonl");
    let first_version = "first line\nsecond line\n";
    // Line prefixes push the model text over budget even though the display fits.
    let second_version = format!("{}\nx\n", "b".repeat(tools::MAX_DISPLAY_BYTES - 3));
    let chat = ChatStateHandle::spawn(session.clone(), "sys".into())
        .await
        .unwrap();
    let first = scripted_session(
        cwd,
        chat.clone(),
        vec![
            response(vec![read_file("full", "target")]),
            response(vec![]),
            response(vec![read_file("truncated", "target")]),
            response(vec![]),
            response(vec![write_file("live-overwrite", "target", "wrong")]),
            response(vec![]),
        ],
    );
    std::fs::write(&target, first_version).unwrap();
    prompt(&first, "v1", "read the full first version").await;
    std::fs::write(&target, &second_version).unwrap();
    prompt(&first, "v2", "read the second version").await;
    let truncated = assert_tool(&chat, "truncated", Succeeded, "truncated").await;
    assert!(truncated.content.starts_with("1|b"));
    assert_eq!(truncated.display.unwrap()["data"]["truncated"], true);
    std::fs::write(&target, first_version).unwrap();
    prompt(&first, "live", "attempt to overwrite").await;
    assert_tool(&chat, "live-overwrite", Failed, "changed since").await;
    assert_eq!(std::fs::read_to_string(&target).unwrap(), first_version);
    first.shutdown().await.unwrap();
    chat.shutdown_history().await.unwrap();

    let chat = ChatStateHandle::load(session, "sys".into()).await.unwrap();
    let resumed = scripted_session(
        cwd,
        chat.clone(),
        vec![
            response(vec![write_file("after-resume", "target", "wrong")]),
            response(vec![]),
        ],
    );
    prompt(&resumed, "resume", "try overwriting after resuming").await;
    assert_tool(&chat, "after-resume", Failed, "changed since").await;
    assert_eq!(std::fs::read_to_string(&target).unwrap(), first_version);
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
                serde_json::json!({"file_path":"paged"}),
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
        assert_eq!(result.content.lines().count(), 1001);
        assert!(result
            .content
            .ends_with("[Showing lines 1-1000 of 1001. Use offset=1001 to continue.]"));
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
                    serde_json::json!({"file_path":"paged","content":"wrong"}),
                )]),
                response(vec![]),
            ],
        );
        prompt(&resumed, "after", "overwrite").await;
        assert_eq!(std::fs::read_to_string(&file).unwrap(), page);
        assert!(chat.items().await.unwrap().iter().any(|item|matches!(item,ConversationItem::ToolResult(r) if r.tool_call_id=="write" && r.content.contains("read_file"))));
    }
}

#[tokio::test]
async fn refusal_removes_read_proof_from_both_refusal_forms() {
    for terminal_response in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let read = |name| call(name, "read_file", serde_json::json!({"file_path":name}));
        let write = |name| {
            call(
                name,
                "write_file",
                serde_json::json!({"file_path":name,"content":"changed"}),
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
        .map(|name| call(name, "read_file", serde_json::json!({"file_path":name})));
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
                serde_json::json!({"file_path":"good","content":"changed"}),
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
                serde_json::json!({"file_path":"link/../f"}),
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
                serde_json::json!({"file_path":"f","content":"changed"}),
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
        let read = |id, name| call(id, "read_file", serde_json::json!({"file_path":name}));
        let write = |id, name, body| {
            call(
                id,
                "write_file",
                serde_json::json!({"file_path":name,"content":body}),
            )
        };
        let first = read("terminal-read", "hidden");
        let mut terminal = ConversationResponse::assistant(
            "refusal",
            vec![
                first.clone(),
                replace_text("terminal-edit", "hidden", "before", "same batch"),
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
    let read = |id, path| call(id, "read_file", serde_json::json!({"file_path":path}));
    let write = |id, path, body| {
        call(
            id,
            "write_file",
            serde_json::json!({"file_path":path,"content":body}),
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
            serde_json::json!({"file_path":"claimed","content":body}),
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
                    call: call("id", "read_file", serde_json::json!({"file_path":"actual"})),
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

struct FilePermissionProbe {
    inner: AtomicPermission,
    requests: std::sync::Mutex<Vec<(String, Option<tools::PermissionGrant>)>>,
    before_approval: std::sync::Mutex<Option<(std::path::PathBuf, &'static str)>>,
}

#[async_trait::async_trait]
impl tools::PermissionHandle for FilePermissionProbe {
    async fn request(
        &self,
        name: &str,
        _summary: &str,
        grant: Option<tools::PermissionGrant>,
    ) -> tools::PermissionDecision {
        self.requests.lock().unwrap().push((name.into(), grant));
        if let Some((path, text)) = self.before_approval.lock().unwrap().take() {
            std::fs::write(path, text).unwrap();
        }
        tools::PermissionDecision::Allow
    }

    fn set_bypass(&self, on: bool) {
        self.inner.set_bypass(on);
    }

    fn bypass(&self) -> bool {
        self.inner.bypass()
    }

    fn set_accept_edits(&self, on: bool) {
        self.inner.set_accept_edits(on);
    }

    fn accept_edits(&self) -> bool {
        self.inner.accept_edits()
    }

    fn grant(&self, grant: tools::PermissionGrant) {
        self.inner.grant(grant);
    }

    fn is_granted(&self, grant: &tools::PermissionGrant) -> bool {
        self.inner.is_granted(grant)
    }
}

impl FilePermissionProbe {
    fn requested_tools(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|(name, _)| name.clone())
            .collect()
    }
}

async fn permissioned_session(
    cwd: &std::path::Path,
    mode: shell::PermissionMode,
    rules: &[tools::PermissionRule],
    scripts: Vec<ScriptedResponse>,
) -> (
    SessionHandle,
    ChatStateHandle,
    Arc<FilePermissionProbe>,
    sampler::ScriptedProbe,
) {
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let permission = Arc::new(FilePermissionProbe {
        inner: AtomicPermission::deny_by_default(),
        requests: std::sync::Mutex::default(),
        before_approval: std::sync::Mutex::default(),
    });
    let (sampler, probe) = scripted_handle(scripts);
    let handle = AgentHost::new_session_with_handles_and_max_turns(
        cwd.into(),
        sampler,
        chat.clone(),
        permission.clone(),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "model",
        ))
        .with_permission_mode(mode)
        .with_policy(tools::SessionPolicy {
            policy: tools::PermissionPolicy::compile(rules).unwrap(),
            ..tools::SessionPolicy::default()
        }),
        None,
    );
    (handle, chat, permission, probe)
}

fn read_file(id: &str, path: &str) -> ToolCall {
    call(id, "read_file", serde_json::json!({"file_path":path}))
}

fn read_page(id: &str, path: &str, offset: usize, limit: usize) -> ToolCall {
    call(
        id,
        "read_file",
        serde_json::json!({"file_path":path,"offset":offset,"limit":limit}),
    )
}

fn write_file(id: &str, path: &str, content: &str) -> ToolCall {
    call(
        id,
        "write_file",
        serde_json::json!({"file_path":path,"content":content}),
    )
}

fn replace_text(id: &str, path: &str, old: &str, new: &str) -> ToolCall {
    call(
        id,
        "edit_file",
        serde_json::json!({"file_path":path,"old_string":old,"new_string":new}),
    )
}

async fn assert_tool(
    chat: &ChatStateHandle,
    id: &str,
    outcome: protocol::InvocationOutcome,
    message: &str,
) -> protocol::ToolResultItem {
    let items = chat.items().await.unwrap();
    let result = items
        .iter()
        .find_map(|item| match item {
            ConversationItem::ToolResult(result) if result.tool_call_id == id => Some(result),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing result for {id}"));
    assert_eq!(result.outcome, Some(outcome), "{id}: {result:?}");
    assert!(result.content.contains(message), "{id}: {result:?}");
    result.clone()
}

use protocol::InvocationOutcome::{Denied, Failed, Succeeded};
use shell::PermissionMode::{AcceptEdits, Bypass, Default as DefaultMode};
use tools::{PermissionRule, RuleAction, RuleTool};

#[tokio::test]
async fn write_create_approval_never_overwrites_a_reappeared_version() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let path = cwd.join("target");
    std::fs::write(&path, "previously read").unwrap();
    let (handle, chat, permission, _) = permissioned_session(
        cwd,
        DefaultMode,
        &[],
        vec![
            response(vec![read_file("full", "target")]),
            response(vec![]),
            response(vec![write_file("create", "target", "wrong")]),
            response(vec![]),
        ],
    )
    .await;
    prompt(&handle, "read", "read the original file").await;
    assert_tool(&chat, "full", Succeeded, "previously read").await;
    std::fs::remove_file(&path).unwrap();
    // The permission handler recreates the same version before returning approval.
    *permission.before_approval.lock().unwrap() = Some((path.clone(), "previously read"));
    prompt(&handle, "create", "create the now-missing file").await;
    assert_eq!(permission.requested_tools(), ["write_file"]);
    assert_tool(&chat, "create", Failed, "file already exists").await;
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "previously read");
}

#[tokio::test]
async fn known_missing_edit_file_fails_before_permission() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let (handle, chat, permission, _) = permissioned_session(
        cwd,
        DefaultMode,
        &[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Read,
            pattern: Some("private".into()),
        }],
        vec![
            response(vec![
                replace_text("missing-edit", "missing", "original", "replacement"),
                replace_text("private-edit", "private", "protected old", "protected new"),
            ]),
            response(vec![]),
        ],
    )
    .await;
    prompt(&handle, "edit", "try editing two missing files").await;
    assert_tool(&chat, "missing-edit", Failed, "not found").await;
    let denied = assert_tool(&chat, "private-edit", Denied, "permission denied").await;
    assert!(!denied.content.contains("not found"));
    assert!(!denied.content.contains("protected old"));
    assert!(permission.requested_tools().is_empty());
    assert!(!cwd.join("missing").exists());
}

#[tokio::test]
async fn unread_and_changed_files_including_unread_lines_fail_before_permission() {
    for mode in [DefaultMode, AcceptEdits, Bypass] {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        for (path, text) in [
            ("unread", "unread"),
            ("stale", "before"),
            ("partial", "one\ntwo\n"),
        ] {
            std::fs::write(cwd.join(path), text).unwrap();
        }
        let (handle, chat, permission, _) = permissioned_session(
            cwd,
            mode,
            &[],
            vec![
                response(vec![
                    read_file("baseline", "stale"),
                    read_page("page", "partial", 1, 1),
                ]),
                response(vec![]),
                response(vec![
                    write_file("write-unread", "unread", "wrong"),
                    write_file("write-stale", "stale", "wrong"),
                    write_file("write-partial", "partial", "wrong"),
                ]),
                response(vec![]),
            ],
        )
        .await;
        prompt(&handle, "read", "read two files").await;
        assert_tool(&chat, "baseline", Succeeded, "before").await;
        let page = assert_tool(&chat, "page", Succeeded, "1|one").await;
        assert_eq!(
            page.content,
            "1|one\n[1 more line in file. Use offset=2 to continue.]"
        );
        std::fs::write(cwd.join("stale"), "AFTER!").unwrap();
        std::fs::write(cwd.join("partial"), "one\nTWO\n").unwrap();
        prompt(&handle, "edit", "try the three overwrites").await;
        assert_tool(
            &chat,
            "write-unread",
            Failed,
            "Read \"unread\" with read_file before overwriting it. grep and shell output do not count.",
        )
        .await;
        assert_tool(&chat, "write-stale", Failed, "changed since").await;
        assert_tool(&chat, "write-partial", Failed, "changed since").await;
        assert!(permission.requested_tools().is_empty(), "{mode:?}");
        for (path, text) in [
            ("unread", "unread"),
            ("stale", "AFTER!"),
            ("partial", "one\nTWO\n"),
        ] {
            assert_eq!(
                std::fs::read(cwd.join(path)).unwrap(),
                text.as_bytes(),
                "{mode:?}"
            );
        }
    }
}

#[tokio::test]
async fn edit_denied_env_is_rejected_before_read_validation() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::write(cwd.join(".env"), "SECRET_FIXTURE_ONLY").unwrap();
    let (handle, chat, permission, _) = permissioned_session(
        cwd,
        DefaultMode,
        &[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Edit,
            pattern: Some(".env".into()),
        }],
        vec![
            response(vec![write_file("env", ".env", "wrong")]),
            response(vec![]),
        ],
    )
    .await;
    prompt(&handle, "edit", "try editing .env").await;
    let result = assert_tool(&chat, "env", Denied, "permission denied").await;
    assert!(!result.content.contains("SECRET_FIXTURE_ONLY"));
    assert!(permission.requested_tools().is_empty());
    assert_eq!(
        std::fs::read(cwd.join(".env")).unwrap(),
        b"SECRET_FIXTURE_ONLY"
    );
}

#[tokio::test]
async fn read_denial_keeps_confidential_write_without_prior_existence() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::write(cwd.join("protected"), "SECRET_FIXTURE_ONLY").unwrap();
    let (handle, chat, permission, probe) = permissioned_session(
        cwd,
        DefaultMode,
        &[
            PermissionRule {
                action: RuleAction::Deny,
                tool: RuleTool::Read,
                pattern: Some("protected".into()),
            },
            PermissionRule {
                action: RuleAction::Allow,
                tool: RuleTool::Edit,
                pattern: Some("protected".into()),
            },
        ],
        vec![
            response(vec![
                replace_text("denied-replace", "protected", "original", "wrong"),
                write_file("confidential-write", "protected", "public replacement"),
            ]),
            response(vec![]),
        ],
    )
    .await;
    prompt(&handle, "edit", "update protected").await;
    assert_tool(&chat, "denied-replace", Denied, "permission denied").await;
    let result = assert_tool(&chat, "confidential-write", Succeeded, "wrote").await;
    assert_eq!(
        result.display.unwrap()["data"]["prior_existence_unknown"],
        true
    );
    assert!(!format!("{:?}", probe.captured_requests()).contains("SECRET_FIXTURE_ONLY"));
    assert!(permission.requested_tools().is_empty());
    assert_eq!(
        std::fs::read(cwd.join("protected")).unwrap(),
        b"public replacement"
    );
}

#[tokio::test]
async fn read_ask_only_authorizes_scoped_edit_file() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let path = cwd.join("approval.txt");
    std::fs::write(&path, "original").unwrap();
    let (handle, chat, permission, _) = permissioned_session(
        cwd,
        DefaultMode,
        &[PermissionRule {
            action: RuleAction::Ask,
            tool: RuleTool::Read,
            pattern: Some("approval.txt".into()),
        }],
        vec![
            response(vec![read_file("approved-read", "approval.txt")]),
            response(vec![]),
            response(vec![write_file("edit-only", "approval.txt", "wrong")]),
            response(vec![]),
            response(vec![replace_text(
                "scoped-replace",
                "approval.txt",
                "original",
                "approved",
            )]),
            response(vec![]),
            response(vec![replace_text(
                "raced-replace",
                "approval.txt",
                "approved",
                "wrong",
            )]),
            response(vec![]),
        ],
    )
    .await;
    prompt(&handle, "prepare", "read approval.txt").await;
    assert_tool(&chat, "approved-read", Succeeded, "original").await;
    assert_eq!(permission.requested_tools(), ["read_file"]);

    prompt(&handle, "write", "try overwriting approval.txt").await;
    assert_tool(&chat, "edit-only", Denied, "read denied").await;
    assert_eq!(permission.requested_tools(), ["read_file"]);
    assert_eq!(std::fs::read(&path).unwrap(), b"original");

    prompt(&handle, "approved", "replace the approved text").await;
    assert_tool(&chat, "scoped-replace", Succeeded, "approval.txt").await;
    assert_eq!(std::fs::read(&path).unwrap(), b"approved");

    *permission.before_approval.lock().unwrap() = Some((path.clone(), "external"));
    prompt(&handle, "raced", "replace after the approval is requested").await;
    assert_tool(&chat, "raced-replace", Failed, "changed since").await;
    assert_eq!(std::fs::read(&path).unwrap(), b"external");
    assert_eq!(
        permission.requested_tools(),
        ["read_file", "edit_file", "edit_file"]
    );
    // Explicit Read Ask applies to the read inside each edit, so approval is call-only.
    for (name, grant) in permission.requests.lock().unwrap().iter() {
        assert_eq!(grant, &None, "{name} must not offer a reusable grant");
    }
}

#[tokio::test]
async fn native_create_and_chained_edits_survive_touch_and_recover_after_bash() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let path = cwd.join("chain");
    let (handle, chat, permission, _) = permissioned_session(
        cwd,
        DefaultMode,
        &[],
        vec![
            response(vec![
                write_file("created", "chain", "one"),
                replace_text("chained-replace", "chain", "one", "two"),
                write_file("chained-write", "chain", "three"),
            ]),
            response(vec![]),
            response(vec![read_file("before-touch", "chain")]),
            response(vec![]),
            response(vec![write_file("after-touch", "chain", "FOUR!")]),
            response(vec![]),
            response(vec![call(
                "bash",
                "bash",
                serde_json::json!({"command":"printf 'other' > chain"}),
            )]),
            response(vec![write_file("after-bash", "chain", "wrong")]),
            response(vec![]),
            response(vec![read_file("re-read", "chain")]),
            response(vec![write_file("recovered", "chain", "final")]),
            response(vec![]),
        ],
    )
    .await;
    assert!(!path.exists());
    prompt(&handle, "create", "create and edit the new file twice").await;
    assert!(assert_tool(&chat, "created", Succeeded, "wrote")
        .await
        .display
        .is_some());
    assert_tool(&chat, "chained-replace", Succeeded, "chain").await;
    assert_tool(&chat, "chained-write", Succeeded, "wrote").await;
    assert_eq!(std::fs::read(&path).unwrap(), b"three");
    assert_eq!(
        permission.requested_tools(),
        ["write_file", "edit_file", "write_file"]
    );
    // Without an Ask rule, the ordinary edit still offers only the exact path.
    assert_eq!(
        permission.requests.lock().unwrap()[1].1,
        Some(tools::PermissionGrant::Path {
            tool: "edit_file".into(),
            path: path.canonicalize().unwrap().to_str().unwrap().to_owned(),
        })
    );

    prompt(&handle, "read", "read the current file").await;
    let file = std::fs::File::open(&path).unwrap();
    let before = file.metadata().unwrap().modified().unwrap();
    let after = before + std::time::Duration::from_secs(5);
    file.set_modified(after).unwrap();
    assert_eq!(
        file.metadata()
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(before)
            .unwrap()
            .as_secs(),
        5
    );
    prompt(&handle, "touch", "overwrite the touched file").await;
    assert_tool(&chat, "after-touch", Succeeded, "wrote").await;
    assert_eq!(std::fs::read(&path).unwrap(), b"FOUR!");
    assert_eq!(permission.requested_tools().len(), 4);

    prompt(&handle, "mutate", "mutate indirectly then try editing").await;
    assert_tool(&chat, "bash", Succeeded, "").await;
    assert_tool(&chat, "after-bash", Failed, "changed since").await;
    assert_eq!(std::fs::read(&path).unwrap(), b"other");
    assert_eq!(permission.requested_tools().len(), 5);

    prompt(&handle, "recover", "read again and edit").await;
    assert_tool(&chat, "re-read", Succeeded, "other").await;
    assert_tool(&chat, "recovered", Succeeded, "wrote").await;
    assert_eq!(std::fs::read(&path).unwrap(), b"final");
    assert_eq!(
        permission.requested_tools(),
        [
            "write_file",
            "edit_file",
            "write_file",
            "write_file",
            "bash",
            "write_file"
        ],
    );
}

#[tokio::test]
async fn range_and_full_attachments_and_a_delivered_default_page_allow_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let notes = cwd.join("notes");
    let full = cwd.join("full");
    let paged = cwd.join("paged");
    std::fs::write(&notes, "FIRST_ATTACHMENT_LINE\nLAST_ATTACHMENT_LINE\n").unwrap();
    std::fs::write(&full, "FULL_ATTACHMENT_LINE\n").unwrap();
    let pages = format!("{}LAST_PAGE\n", "line\n".repeat(1000));
    std::fs::write(&paged, &pages).unwrap();
    let (handle, chat, permission, probe) = permissioned_session(
        cwd,
        DefaultMode,
        &[],
        vec![
            response(vec![
                write_file("partial-attachment", "notes", "replaced via range"),
                read_file("default-page", "paged"),
                write_file("default-overwrite", "paged", "wrong"),
            ]),
            response(vec![]),
            response(vec![
                write_file("full-attachment", "full", "replaced attachment"),
                write_file("page-overwrite", "paged", "replaced after one page"),
            ]),
            response(vec![]),
        ],
    )
    .await;
    prompt(&handle, "partial", "see @notes:1 and the initial page").await;
    assert_tool(&chat, "partial-attachment", Succeeded, "wrote").await;
    let initial = assert_tool(&chat, "default-page", Succeeded, "1000|line").await;
    assert_eq!(initial.content.lines().count(), 1001);
    assert!(initial.content.contains("[Showing lines 1-1000 of "));
    assert!(initial.content.ends_with("Use offset=1001 to continue.]"));
    assert!(!initial.content.contains("LAST_PAGE"));
    assert_tool(&chat, "default-overwrite", Failed, "pending read_file").await;
    assert_eq!(std::fs::read(&notes).unwrap(), b"replaced via range");
    assert_eq!(std::fs::read(&paged).unwrap(), pages.as_bytes());
    assert_eq!(permission.requested_tools(), ["write_file"]);
    let requests = probe.captured_requests();
    let partial_request = format!("{:?}", requests[0].items);
    assert!(partial_request.contains("FIRST_ATTACHMENT_LINE"));
    assert!(!partial_request.contains("LAST_ATTACHMENT_LINE"));

    prompt(&handle, "full", "see @full and overwrite both files").await;
    assert_tool(&chat, "full-attachment", Succeeded, "wrote").await;
    assert_tool(&chat, "page-overwrite", Succeeded, "wrote").await;
    let requests = probe.captured_requests();
    assert!(format!("{:?}", requests[2].items).contains("FULL_ATTACHMENT_LINE"));
    assert_eq!(
        permission.requested_tools(),
        ["write_file", "write_file", "write_file"]
    );
    assert_eq!(std::fs::read(&full).unwrap(), b"replaced attachment");
    assert_eq!(std::fs::read(&paged).unwrap(), b"replaced after one page");
}

#[tokio::test]
async fn context_truncated_read_allows_overwrite_when_the_file_is_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    // The numbered page exceeds the context budget even though each line fits.
    let block = "0123456789abcdef\n".repeat(490);
    let text = format!("{block}HIDDEN_MIDDLE\n{block}");
    std::fs::write(cwd.join("large"), text).unwrap();
    let (handle, chat, permission, probe) = permissioned_session(
        cwd,
        DefaultMode,
        &[],
        vec![
            response(vec![read_file("truncated", "large")]),
            response(vec![write_file("truncated-overwrite", "large", "updated")]),
            response(vec![]),
        ],
    )
    .await;
    prompt(&handle, "edit", "read then overwrite the large file").await;
    let result = assert_tool(&chat, "truncated", Succeeded, "[Showing lines 1-").await;
    assert!(result.content.starts_with("1|0123456789abcdef"));
    assert!(result.content.len() <= tools::MAX_DISPLAY_BYTES);
    assert!(result.content.contains("of 981. Use offset="));
    assert!(!result.content.contains("981|0123456789abcdef"));
    assert!(probe.captured_requests()[1].items.iter().any(|item| matches!(
        item,
        ConversationItem::ToolResult(model_result)
            if model_result.tool_call_id == "truncated" && model_result.content == result.content
    )));
    assert_tool(&chat, "truncated-overwrite", Succeeded, "wrote").await;
    assert_eq!(permission.requested_tools(), ["write_file"]);
    assert_eq!(std::fs::read(cwd.join("large")).unwrap(), b"updated");
}

#[tokio::test]
async fn successful_compact_reconciles_file_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    for name in ["archived", "changed"] {
        std::fs::write(cwd.join(name), "before").unwrap();
    }
    std::fs::write(cwd.join("retained"), "before\nunread second line").unwrap();
    let mut scripts = vec![
        response(vec![read_file("old-read", "archived")]),
        response(vec![]),
    ];
    scripts.extend((0..5).map(|_| response(vec![])));
    scripts.extend([
        response(vec![
            read_page("retain-read", "retained", 1, 1),
            read_file("changed-read", "changed"),
        ]),
        response(vec![]),
        ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                format!(
                    "<summary>\nManual read history compact. Read archived before compaction.\n{}\n</summary>",
                    sampler::scripted::summary_body(500)
                ),
                vec![],
            ),
        }]),
        response(vec![
            write_file("write-archived", "archived", "wrong"),
            write_file("write-retained", "retained", "updated"),
            write_file("write-external", "changed", "wrong"),
        ]),
        response(vec![]),
    ]);

    let (handle, chat, permission, probe) =
        permissioned_session(cwd, DefaultMode, &[], scripts).await;
    prompt(&handle, "old", "read a file before the compact boundary").await;
    for index in 0..5 {
        prompt(&handle, &format!("filler-{index}"), "filler turn").await;
    }
    prompt(&handle, "recent", "read the two recent files").await;
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(10), rx)
            .await
            .unwrap()
            .unwrap(),
        Ok(true),
    );
    std::fs::write(cwd.join("changed"), "AFTER!").unwrap();

    prompt(&handle, "after-compact", "edit three files").await;
    assert_tool(&chat, "write-archived", Failed, "read_file").await;
    assert_tool(&chat, "write-retained", Succeeded, "wrote").await;
    assert_tool(&chat, "write-external", Failed, "changed since").await;
    let requests = probe.captured_requests();
    let after_compact = &requests.last().unwrap().items;
    assert!(after_compact.iter().any(|item| matches!(
        item,
        ConversationItem::SystemReminder(reminder) if reminder.content.contains("Read archived before compaction")
    )));
    assert!(after_compact.iter().any(|item| matches!(
        item,
        ConversationItem::ToolResult(result)
            if result.tool_call_id == "retain-read"
                && result.content
                    == "1|before\n[1 more line in file. Use offset=2 to continue.]"
    )));
    assert!(!after_compact.iter().any(|item| matches!(
        item,
        ConversationItem::ToolResult(result) if result.tool_call_id == "old-read"
    )));
    assert_eq!(permission.requested_tools(), ["write_file"]);
    for (name, text) in [
        ("archived", "before"),
        ("retained", "updated"),
        ("changed", "AFTER!"),
    ] {
        assert_eq!(std::fs::read(cwd.join(name)).unwrap(), text.as_bytes());
    }
}

#[tokio::test]
async fn edit_file_empty_old_string_fails_without_asking_permission() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::write(cwd.join("note.txt"), "hello\n").unwrap();
    let scripts = vec![
        response(vec![read_file("read-note", "note.txt")]),
        response(vec![]),
        response(vec![ToolCall {
            id: "empty-old".into(),
            name: "edit_file".into(),
            arguments: serde_json::json!({
                "file_path": "note.txt",
                "old_string": "",
                "new_string": "world"
            })
            .to_string(),
        }]),
        response(vec![]),
    ];

    let (handle, chat, permission, _probe) =
        permissioned_session(cwd, DefaultMode, &[], scripts).await;
    prompt(&handle, "read-first", "read note.txt").await;
    prompt(&handle, "bad-replace", "replace empty string").await;
    assert_tool(&chat, "empty-old", Failed, "old_string must not be empty").await;
    assert!(permission.requested_tools().is_empty());
    assert_eq!(std::fs::read(cwd.join("note.txt")).unwrap(), b"hello\n");
}

#[tokio::test]
async fn first_edit_records_version_without_authorizing_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("note");
    std::fs::write(&path, "old one one").unwrap();
    let (handle,chat,permission,_) = permissioned_session(dir.path(),DefaultMode,&[],vec![
        response(vec![replace_text("first","note","old","new")]),
        response(vec![replace_text("no-match","note","old","wrong"),replace_text("multiple","note","one","wrong")]),
        response(vec![call("all","edit_file",serde_json::json!({"file_path":"note","old_string":"one","new_string":"two","replace_all":true}))]),
        response(vec![write_file("overwrite","note","wrong")]),response(vec![]),
        response(vec![replace_text("stale","note","new","wrong")]),response(vec![]),
    ]).await;
    prompt(&handle, "first", "edit precisely").await;
    let first = assert_tool(&chat, "first", Succeeded, "note").await;
    assert_eq!(
        first.display.unwrap()["file_read_evidence"]["kind"],
        "replace"
    );
    assert_tool(&chat, "no-match", Failed, "not found").await;
    assert_tool(&chat, "multiple", Failed, "matched 2").await;
    assert_tool(&chat, "all", Succeeded, "note").await;
    assert_tool(&chat, "overwrite", Failed, "read_file").await;
    assert_eq!(std::fs::read(&path).unwrap(), b"new two two");
    std::fs::write(&path, "new two two external").unwrap();
    let before = permission.requested_tools();
    prompt(&handle, "after", "edit again").await;
    assert_tool(&chat, "stale", Failed, "changed since").await;
    assert_eq!(permission.requested_tools(), before);
    assert_eq!(std::fs::read(&path).unwrap(), b"new two two external");
}

#[tokio::test]
async fn same_batch_read_before_first_edit_never_proves_the_new_text() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let history = cwd.join("session.jsonl");
    std::fs::write(cwd.join("note"), "old").unwrap();
    let chat = ChatStateHandle::spawn(history.clone(), "sys".into())
        .await
        .unwrap();
    let h = scripted_session(
        cwd,
        chat.clone(),
        vec![
            response(vec![
                read_file("read", "note"),
                replace_text("edit", "note", "old", "new"),
            ]),
            response(vec![write_file("live", "note", "wrong")]),
            response(vec![]),
        ],
    );
    prompt(&h, "p", "read and edit").await;
    assert_tool(&chat, "read", Succeeded, "old").await;
    assert_tool(&chat, "edit", Succeeded, "note").await;
    assert_tool(&chat, "live", Failed, "read_file").await;
    h.shutdown().await.unwrap();
    chat.shutdown_history().await.unwrap();
    let chat = ChatStateHandle::load(history, "sys".into()).await.unwrap();
    let h = scripted_session(
        cwd,
        chat.clone(),
        vec![
            response(vec![write_file("cold", "note", "wrong")]),
            response(vec![]),
        ],
    );
    prompt(&h, "next", "overwrite on resume").await;
    assert_tool(&chat, "cold", Failed, "read_file").await;
    assert_eq!(std::fs::read(cwd.join("note")).unwrap(), b"new");
}

#[tokio::test]
async fn shell_generation_cat_and_grep_do_not_authorize_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let (h, chat, _, _) = permissioned_session(
        dir.path(),
        Bypass,
        &[],
        vec![
            response(vec![call(
                "generate",
                "bash",
                serde_json::json!({"command":"printf 'generated' > note && cat note"}),
            )]),
            response(vec![call(
                "search",
                "grep",
                serde_json::json!({"pattern":"generated","path":"note"}),
            )]),
            response(vec![write_file("blind", "note", "wrong")]),
            response(vec![replace_text("exact", "note", "generated", "edited")]),
            response(vec![]),
        ],
    )
    .await;
    prompt(&h, "p", "create, search and edit").await;
    assert_tool(&chat, "generate", Succeeded, "generated").await;
    assert_tool(&chat, "search", Succeeded, "generated").await;
    assert_tool(&chat, "blind", Failed, "grep and shell output do not count").await;
    assert_tool(&chat, "exact", Succeeded, "note").await;
    assert_eq!(std::fs::read(dir.path().join("note")).unwrap(), b"edited");
}

#[tokio::test]
async fn same_batch_read_cannot_refresh_stale_version() {
    for persisted in [false, true] {
        for edit in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("note");
            std::fs::write(&path, "old v1").unwrap();
            let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
                .await
                .unwrap();
            let attempt = if edit {
                replace_text("race", "note", "old", "bad")
            } else {
                write_file("race", "note", "bad")
            };
            let h = scripted_session_mode(
                dir.path(),
                chat.clone(),
                vec![
                    response(vec![read_file("r1", "note")]),
                    response(vec![]),
                    response(vec![read_file("r2", "note"), attempt]),
                    response(vec![]),
                    response(vec![write_file("retry", "note", "reviewed")]),
                    response(vec![]),
                ],
                persisted,
            );
            prompt(&h, "p1", "read").await;
            if persisted {
                h.send(SessionCommand::ReleaseTurn {
                    prompt_id: "p1".into(),
                });
            }
            std::fs::write(&path, "old v2").unwrap();
            prompt(&h, "p2", "edit").await;
            if persisted {
                h.send(SessionCommand::ReleaseTurn {
                    prompt_id: "p2".into(),
                });
            }
            assert_tool(&chat, "r2", Succeeded, "old v2").await;
            assert_tool(&chat, "race", Failed, "changed since").await;
            assert_eq!(std::fs::read(&path).unwrap(), b"old v2");
            prompt(&h, "p3", "retry").await;
            assert_tool(&chat, "retry", Succeeded, "wrote").await;
        }
    }
}

#[tokio::test]
async fn same_batch_read_does_not_complete_overwrite() {
    for mode in [
        DefaultMode,
        shell::PermissionMode::Auto,
        AcceptEdits,
        Bypass,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note");
        std::fs::write(&path, "previous").unwrap();
        let (h, chat, permission, probe) = permissioned_session(
            dir.path(),
            mode,
            &[],
            vec![
                response(vec![read_file("r", "note"), write_file("w", "note", "bad")]),
                response(vec![]),
            ],
        )
        .await;
        prompt(&h, "p", "read and overwrite").await;
        assert_tool(&chat, "w", Failed, "pending read_file").await;
        assert!(permission.requested_tools().is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), b"previous");
        let reqs = probe.captured_requests();
        assert_eq!(reqs.len(), 2);
        assert!(reqs[1].items.iter().any(|i|matches!(i,ConversationItem::ToolResult(r) if r.tool_call_id=="r" && r.content=="1|previous")));
    }
}

#[tokio::test]
async fn native_alias_survives_file_replacement() {
    for (name, alias) in [("Foo.rs", "foo.rs"), ("café.rs", "cafe\u{301}.rs")] {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let path = cwd.join(name);
        std::fs::write(&path, "v1").unwrap();
        let same = cwd.join(alias).exists();
        if !same {
            std::fs::write(cwd.join(alias), "distinct").unwrap();
        }
        let (h, chat, _, _) = permissioned_session(
            cwd,
            DefaultMode,
            &[],
            vec![
                response(vec![read_file("r", name)]),
                response(vec![write_file("w", alias, "v2")]),
                response(vec![]),
                response(vec![replace_text("e", alias, "v2", "bad")]),
                response(vec![]),
            ],
        )
        .await;
        prompt(&h, "p", "read then write").await;
        if !same {
            assert_tool(&chat, "w", Failed, "read_file").await;
            assert_eq!(std::fs::read(cwd.join(alias)).unwrap(), b"distinct");
            continue;
        }
        assert_tool(&chat, "w", Succeeded, "wrote").await;
        std::fs::write(cwd.join("save"), "v2 changed").unwrap();
        std::fs::rename(cwd.join("save"), &path).unwrap();
        prompt(&h, "p2", "edit").await;
        assert_tool(&chat, "e", Failed, "changed since").await;
        assert_eq!(std::fs::read(&path).unwrap(), b"v2 changed");
    }
}

#[tokio::test]
async fn resume_distinguishes_never_read_and_changed_versions() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let session = cwd.join("session.jsonl");
    for name in ["never", "read", "edited"] {
        std::fs::write(cwd.join(name), "start\nsecond").unwrap();
    }
    let chat = ChatStateHandle::spawn(session.clone(), "sys".into())
        .await
        .unwrap();
    let h = scripted_session(
        cwd,
        chat.clone(),
        vec![
            response(vec![
                read_page("partial", "read", 1, 1),
                replace_text("first", "edited", "second", "changed"),
            ]),
            response(vec![]),
        ],
    );
    prompt(&h, "p", "read and edit").await;
    assert_tool(&chat, "first", Succeeded, "edited").await;
    h.shutdown().await.unwrap();
    chat.shutdown_history().await.unwrap();
    for name in ["read", "edited"] {
        std::fs::write(cwd.join(name), "start\nexternal").unwrap();
    }
    let chat = ChatStateHandle::load(session, "sys".into()).await.unwrap();
    let h = scripted_session(
        cwd,
        chat.clone(),
        vec![
            response(
                ["never", "read", "edited"]
                    .into_iter()
                    .map(|path| replace_text(path, path, "start", "new"))
                    .collect(),
            ),
            response(vec![]),
        ],
    );
    prompt(&h, "next", "edit on resume").await;
    assert_tool(&chat, "never", Succeeded, "never").await;
    for name in ["read", "edited"] {
        assert_tool(&chat, name, Failed, "changed since").await;
        assert_eq!(std::fs::read(cwd.join(name)).unwrap(), b"start\nexternal");
    }
}

#[tokio::test]
async fn truncated_single_line_suggests_bash_and_allows_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let path = cwd.join("payload.json");
    let padding = "x".repeat(tools::MAX_DISPLAY_BYTES);
    std::fs::write(&path, format!("\"{padding}HIDDEN_MIDDLE{padding}\"")).unwrap();
    let (h, chat, permission, probe) = permissioned_session(
        cwd,
        DefaultMode,
        &[],
        vec![
            response(vec![read_page("line", "payload.json", 1, 1)]),
            response(vec![write_file("done", "payload.json", "{}")]),
            response(vec![]),
        ],
    )
    .await;
    prompt(&h, "replace", "read the long line and replace the file").await;
    let line = assert_tool(&chat, "line", Succeeded, "exceeds 16KB (16384 bytes) limit").await;
    assert!(line.content.starts_with("1|\"x"));
    assert!(line.content.len() <= tools::MAX_DISPLAY_BYTES);
    assert!(line
        .content
        .contains("Use bash: sed -n '1p' './payload.json' | tail -c +"));
    assert!(line
        .content
        .contains(&format!(" | head -c {}", tools::MAX_DISPLAY_BYTES)));
    assert!(line.content.contains("if bash is unavailable"));
    assert!(!line.content.contains("HIDDEN_MIDDLE"));
    let requests = probe.captured_requests();
    let spec = requests[0]
        .tools
        .iter()
        .find(|t| t.name == "read_file")
        .unwrap();
    let fields = spec.parameters["properties"].as_object().unwrap();
    assert_eq!(fields.len(), 3);
    for field in ["file_path", "offset", "limit"] {
        assert!(fields.contains_key(field), "missing {field}");
    }
    assert!(requests[1].items.iter().any(|item| matches!(
        item,
        ConversationItem::ToolResult(result)
            if result.tool_call_id == "line" && result.content == line.content
    )));
    assert_tool(&chat, "done", Succeeded, "wrote").await;
    assert_eq!(permission.requested_tools(), ["write_file"]);
    assert_eq!(std::fs::read(path).unwrap(), b"{}");
}

#[tokio::test]
async fn one_visible_line_allows_overwrite_and_confirmed_writes_can_be_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("note");
    std::fs::write(&path, "a\nb\nc\nd\ne").unwrap();
    let (h, chat, permission, _) = permissioned_session(
        dir.path(),
        DefaultMode,
        &[],
        vec![
            response(vec![read_page("middle", "note", 3, 1)]),
            response(vec![write_file("first", "note", "replacement")]),
            response(vec![]),
            response(vec![write_file("second", "note", "final")]),
            response(vec![]),
        ],
    )
    .await;
    prompt(&h, "p1", "read line three and replace the file").await;
    let read = assert_tool(&chat, "middle", Succeeded, "3|c").await;
    assert_eq!(
        read.content,
        "3|c\n[2 more lines in file. Use offset=4 to continue.]"
    );
    assert_tool(&chat, "first", Succeeded, "wrote").await;
    assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
    prompt(&h, "p2", "replace the file again").await;
    assert_tool(&chat, "second", Succeeded, "wrote").await;
    assert_eq!(permission.requested_tools(), ["write_file", "write_file"]);
    assert_eq!(std::fs::read(path).unwrap(), b"final");
}

#[tokio::test]
async fn renamed_native_alias_keeps_the_prior_version_live_and_on_resume() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let session = cwd.join("session.jsonl");
    std::fs::write(cwd.join("Note.rs"), "old").unwrap();
    if !cwd.join("note.rs").try_exists().unwrap() {
        return;
    }
    let chat = ChatStateHandle::spawn(session.clone(), "sys".into())
        .await
        .unwrap();
    let h = scripted_session(
        cwd,
        chat.clone(),
        vec![
            response(vec![read_file("read", "Note.rs")]),
            response(vec![]),
            response(vec![replace_text("live", "note.rs", "old", "bad")]),
            response(vec![]),
        ],
    );
    prompt(&h, "p", "read").await;
    std::fs::rename(cwd.join("Note.rs"), cwd.join("temp")).unwrap();
    std::fs::rename(cwd.join("temp"), cwd.join("note.rs")).unwrap();
    std::fs::write(cwd.join("note.rs"), "old plus external").unwrap();
    prompt(&h, "p2", "edit").await;
    assert_tool(&chat, "live", Failed, "read_file").await;
    h.shutdown().await.unwrap();
    chat.shutdown_history().await.unwrap();
    let chat = ChatStateHandle::load(session, "sys".into()).await.unwrap();
    let h = scripted_session(
        cwd,
        chat.clone(),
        vec![
            response(vec![replace_text("cold", "note.rs", "old", "bad")]),
            response(vec![]),
        ],
    );
    prompt(&h, "p3", "edit").await;
    assert_tool(&chat, "cold", Failed, "read_file").await;
    assert_eq!(
        std::fs::read(cwd.join("note.rs")).unwrap(),
        b"old plus external"
    );
}

#[tokio::test]
async fn first_exact_edit_rechecks_the_preview_after_approval() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("before");
    std::fs::write(&path, "old").unwrap();
    let (h, c, perm, _) = permissioned_session(
        dir.path(),
        DefaultMode,
        &[],
        vec![
            response(vec![replace_text("edit", "before", "old", "wrong")]),
            response(vec![]),
        ],
    )
    .await;
    *perm.before_approval.lock().unwrap() = Some((path.clone(), "old plus external"));
    prompt(&h, "p", "edit").await;
    assert_tool(&c, "edit", Failed, "changed since").await;
    assert_eq!(std::fs::read(path).unwrap(), b"old plus external");
}

#[tokio::test]
async fn attachment_version_outlives_its_overwrite_permission() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("note");
    std::fs::write(&path, "old").unwrap();
    let (h, c, perm, _) = permissioned_session(
        dir.path(),
        DefaultMode,
        &[],
        vec![
            response(vec![]),
            response(vec![write_file("w", "note", "wrong")]),
            response(vec![]),
            response(vec![replace_text("e", "note", "old", "wrong")]),
            response(vec![]),
        ],
    )
    .await;
    prompt(&h, "p", "review @note").await;
    prompt(&h, "p2", "overwrite").await;
    assert_tool(&c, "w", Failed, "read_file").await;
    std::fs::write(&path, "old plus external").unwrap();
    prompt(&h, "p3", "edit").await;
    assert_tool(&c, "e", Failed, "changed since").await;
    assert!(perm.requested_tools().is_empty());
    assert_eq!(std::fs::read(path).unwrap(), b"old plus external");
}

fn model_output<'a>(items: &'a [ConversationItem], id: &str) -> &'a str {
    items
        .iter()
        .find_map(|item| match item {
            ConversationItem::ToolResult(result) if result.tool_call_id == id => {
                Some(result.content.as_str())
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing model result {id}"))
}

#[tokio::test]
async fn repeated_read_keeps_the_source_and_allows_a_following_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::write(cwd.join("doc"), "preamble\nbody\n".repeat(100)).unwrap();
    let (handle, chat, _, probe) = permissioned_session(
        cwd,
        DefaultMode,
        &[],
        vec![
            response(vec![read_file("first", "doc")]),
            response(vec![read_file("repeat", "doc")]),
            response(vec![write_file("overwrite", "doc", "updated")]),
            response(vec![]),
        ],
    )
    .await;
    prompt(&handle, "read", "inspect twice and overwrite").await;
    let requests = probe.captured_requests();
    let sent = &requests[2].items;
    let full = assert_tool(&chat, "repeat", Succeeded, "200|body").await;
    assert_eq!(model_output(sent, "first"), full.content);
    assert!(model_output(sent, "repeat").contains("unchanged"));
    assert_eq!(
        model_output(&requests[3].items, "repeat"),
        model_output(sent, "repeat")
    );
    assert_tool(&chat, "overwrite", Succeeded, "wrote").await;
    assert_eq!(std::fs::read(cwd.join("doc")).unwrap(), b"updated");
}

#[tokio::test]
async fn repeated_read_requires_exact_page_and_unchanged_whole_file() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let path = cwd.join("doc");
    let page = "the same visible text ".repeat(40);
    std::fs::write(&path, format!("{page}\noriginal\n")).unwrap();
    let (handle, chat, _, probe) = permissioned_session(
        cwd,
        DefaultMode,
        &[],
        vec![
            response(vec![read_page("first", "doc", 1, 1)]),
            response(vec![read_page("repeat", "doc", 1, 1)]),
            response(vec![read_file("full", "doc")]),
            response(vec![]),
            response(vec![read_page("updated", "doc", 1, 1)]),
            response(vec![write_file("overwrite", "doc", "edited")]),
            response(vec![]),
        ],
    )
    .await;
    prompt(&handle, "read", "inspect a page twice then the whole file").await;
    std::fs::write(&path, format!("{page}\nmodified\n")).unwrap();
    prompt(&handle, "refresh", "read a page then overwrite").await;
    let requests = probe.captured_requests();
    let sent = &requests.last().unwrap().items;
    assert!(model_output(sent, "repeat").contains("unchanged"));
    assert!(model_output(sent, "full").contains("2|original"));
    assert!(model_output(sent, "updated").contains(&page));
    assert_tool(&chat, "overwrite", Succeeded, "wrote").await;
}

#[tokio::test]
async fn repeated_read_never_elides_clipped_text_or_an_implicit_partial_page() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::write(cwd.join("long"), "x".repeat(20_000)).unwrap();
    std::fs::write(cwd.join("paged"), "a\n".repeat(1001)).unwrap();
    let (handle, _, _, probe) = permissioned_session(
        cwd,
        DefaultMode,
        &[],
        vec![
            response(vec![
                read_file("long1", "long"),
                read_file("paged1", "paged"),
            ]),
            response(vec![
                read_file("long2", "long"),
                read_file("paged2", "paged"),
            ]),
            response(vec![]),
        ],
    )
    .await;
    prompt(&handle, "inspect", "read both twice").await;
    let requests = probe.captured_requests();
    let sent = &requests.last().unwrap().items;
    for (first, second) in [("long1", "long2"), ("paged1", "paged2")] {
        assert!(model_output(sent, first).len() > 1000);
        assert_eq!(model_output(sent, first), model_output(sent, second));
    }
}

#[tokio::test]
async fn repeated_read_restored_bytes_after_edits_need_a_fresh_source() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let content = "a long line ".repeat(60);
    std::fs::write(cwd.join("doc"), &content).unwrap();
    let (handle, chat, _, probe) = permissioned_session(
        cwd,
        DefaultMode,
        &[],
        vec![
            response(vec![read_file("initial", "doc")]),
            response(vec![write_file("change", "doc", "temp")]),
            response(vec![write_file("restore", "doc", &content)]),
            response(vec![read_file("fresh", "doc")]),
            response(vec![read_page("range", "doc", 1, 1)]),
            response(vec![read_page("different-limit", "doc", 1, 2)]),
            response(vec![read_file("again", "doc")]),
            response(vec![]),
        ],
    )
    .await;
    prompt(&handle, "inspect", "read and restore").await;
    assert_tool(&chat, "change", Succeeded, "wrote").await;
    assert_tool(&chat, "restore", Succeeded, "wrote").await;
    let requests = probe.captured_requests();
    let sent = &requests.last().unwrap().items;
    for id in ["initial", "fresh", "range", "different-limit"] {
        assert!(
            model_output(sent, id).contains(&content),
            "{id} was incorrectly shortened"
        );
    }
    assert!(model_output(sent, "again").contains("unchanged"));
}
