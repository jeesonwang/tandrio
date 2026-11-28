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
