use std::time::{Duration, Instant};

use nanobuild_sampler::{SamplerConfig, SamplerHandle, SamplingError, SamplingEvent};
use nanobuild_types::{ApiBackend, AuthScheme, ConversationRequest};
use tokio::time::timeout;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn cfg(server: &MockServer) -> SamplerConfig {
    SamplerConfig {
        base_url: server.uri(),
        api_key: "test-key".into(),
        model: "grok-4".into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::Bearer,
    }
}

fn req() -> ConversationRequest {
    ConversationRequest {
        model: "grok-4".into(),
        tools: vec![],
        items: vec![nanobuild_types::ConversationItem::user("hi")],
    }
}

fn sse_body(chunks: &[&str]) -> String {
    let mut out = String::new();
    for c in chunks {
        out.push_str("data: ");
        out.push_str(c);
        out.push_str("\n\n");
    }
    out.push_str("data: [DONE]\n\n");
    out
}

async fn collect_until_terminal(
    rx: &mut tokio::sync::broadcast::Receiver<SamplingEvent>,
) -> Vec<SamplingEvent> {
    let mut out = Vec::new();
    loop {
        let ev = timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let done = matches!(
            ev,
            SamplingEvent::Completed { .. } | SamplingEvent::Error { .. }
        );
        out.push(ev);
        if done {
            break;
        }
    }
    out
}

#[tokio::test]
async fn streams_text_deltas_then_completed() {
    let server = MockServer::start().await;
    let body = sse_body(&[
        r#"{"choices":[{"delta":{"content":"Hel"}}]}"#,
        r#"{"choices":[{"delta":{"content":"lo"}}]}"#,
    ]);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer test-key"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;

    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r1".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    let texts: Vec<_> = evs
        .iter()
        .filter_map(|e| match e {
            SamplingEvent::TextDelta { request_id, text } => {
                Some((request_id.as_str(), text.as_str()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(texts, vec![("r1", "Hel"), ("r1", "lo")]);
    match evs.last() {
        Some(SamplingEvent::Completed {
            request_id,
            response,
        }) => {
            assert_eq!(request_id, "r1");
            assert_eq!(response.content, "Hello");
            assert!(response.tool_calls.is_empty());
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn reasoning_content_emits_reasoning_and_is_excluded_from_content() {
    let server = MockServer::start().await;
    let body = sse_body(&[
        r#"{"choices":[{"delta":{"reasoning_content":"secret-thought"}}]}"#,
        r#"{"choices":[{"delta":{"content":"Hi"}}]}"#,
    ]);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer test-key"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;

    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r-think".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    let thoughts: Vec<_> = evs
        .iter()
        .filter_map(|e| match e {
            SamplingEvent::ReasoningDelta { request_id, text } => {
                Some((request_id.as_str(), text.as_str()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(thoughts, vec![("r-think", "secret-thought")]);
    match evs.last() {
        Some(SamplingEvent::Completed { response, .. }) => {
            assert_eq!(response.content, "Hi");
            assert!(!response.content.contains("secret-thought"));
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn accumulates_tool_arguments_by_index() {
    let server = MockServer::start().await;
    let body = sse_body(&[
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read_file","arguments":""}}]}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"t"}}]}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"arget\":\"a.rs\"}"}}]}}]}"#,
    ]);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r2".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    match evs.last() {
        Some(SamplingEvent::Completed { response, .. }) => {
            assert_eq!(response.tool_calls.len(), 1);
            assert_eq!(response.tool_calls[0].id, "c1");
            assert_eq!(response.tool_calls[0].name, "read_file");
            assert_eq!(response.tool_calls[0].arguments, r#"{"target":"a.rs"}"#);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn does_not_retry_401() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(401).set_body_string(r#"{"error":"no"}"#))
        .expect(1)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r3".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    assert!(evs
        .iter()
        .all(|e| !matches!(e, SamplingEvent::Retrying { .. })));
    match evs.last() {
        Some(SamplingEvent::Error {
            error: SamplingError::Auth { status: 401, .. },
            ..
        }) => {}
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn retries_429_before_output_then_succeeds() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body(&[r#"{"choices":[{"delta":{"content":"ok"}}]}"#])),
        )
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r4".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    assert!(evs
        .iter()
        .any(|e| matches!(e, SamplingEvent::Retrying { attempt: 1, .. })));
    match evs.last() {
        Some(SamplingEvent::Completed { response, .. }) => assert_eq!(response.content, "ok"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn disconnect_before_output_retries_with_fresh_accumulator() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(""),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body(&[r#"{"choices":[{"delta":{"content":"ok"}}]}"#])),
        )
        .mount(&server)
        .await;

    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r-disc".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    assert!(evs
        .iter()
        .any(|e| matches!(e, SamplingEvent::Retrying { attempt: 1, .. })));
    match evs.last() {
        Some(SamplingEvent::Completed { response, .. }) => assert_eq!(response.content, "ok"),
        other => panic!("{other:?}"),
    }
    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 2);
}

#[tokio::test]
async fn five_xx_before_output_retries_with_fresh_accumulator() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(503).set_body_string("unavailable"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body(&[r#"{"choices":[{"delta":{"content":"ok"}}]}"#])),
        )
        .mount(&server)
        .await;

    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r-503".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    assert!(evs
        .iter()
        .any(|e| matches!(e, SamplingEvent::Retrying { attempt: 1, .. })));
    match evs.last() {
        Some(SamplingEvent::Completed { response, .. }) => assert_eq!(response.content, "ok"),
        other => panic!("{other:?}"),
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn does_not_retry_403() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(403).set_body_string(r#"{"error":"forbidden"}"#))
        .expect(1)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r-403".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    assert!(evs
        .iter()
        .all(|e| !matches!(e, SamplingEvent::Retrying { .. })));
    match evs.last() {
        Some(SamplingEvent::Error {
            error: SamplingError::Auth { status: 403, .. },
            ..
        }) => {}
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn cancel_interrupts_retry_after_sleep() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "30"))
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("retry-cancel".into(), req());
    loop {
        if matches!(rx.recv().await.unwrap(), SamplingEvent::Retrying { .. }) {
            break;
        }
    }
    let started = Instant::now();
    handle.cancel("retry-cancel");
    let evs = collect_until_terminal(&mut rx).await;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(matches!(
        evs.last(),
        Some(SamplingEvent::Error {
            error: SamplingError::Cancelled,
            ..
        })
    ));
}

#[tokio::test]
async fn does_not_retry_disconnect_after_text_delta() {
    let server = MockServer::start().await;
    // One chunk then close without [DONE] — parser treats as mid-stream disconnect.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string("data: {\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\n\n"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r5".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    assert!(evs
        .iter()
        .any(|e| matches!(e, SamplingEvent::TextDelta { text, .. } if text == "Hi")));
    assert!(evs
        .iter()
        .all(|e| !matches!(e, SamplingEvent::Retrying { .. })));
    assert!(matches!(
        evs.last(),
        Some(SamplingEvent::Error {
            error: SamplingError::Transport { .. },
            ..
        })
    ));
}

#[tokio::test]
async fn cancel_aborts_hanging_request() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r6".into(), req());
    tokio::time::sleep(Duration::from_millis(50)).await;
    handle.cancel("r6");
    let evs = collect_until_terminal(&mut rx).await;
    assert!(matches!(
        evs.last(),
        Some(SamplingEvent::Error { request_id, error: SamplingError::Cancelled })
            if request_id == "r6"
    ));
}

#[test]
fn join_url_does_not_duplicate_v1() {
    assert_eq!(
        nanobuild_sampler::join_url("https://api.x.ai/v1", "/chat/completions"),
        "https://api.x.ai/v1/chat/completions"
    );
    assert_eq!(
        nanobuild_sampler::join_url("https://api.x.ai/v1/", "/chat/completions"),
        "https://api.x.ai/v1/chat/completions"
    );
}
