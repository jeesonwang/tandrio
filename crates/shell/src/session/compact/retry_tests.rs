//! Exercise actual compaction requests, including mixed failures and cache keys.
use super::*;
use crate::{AgentHost, SessionCommand, SessionWiring};
use protocol::{
    ApiBackend, AssistantPhase, ConversationResponse, RequestPayload, StopReason, TokenUsage,
    UsageCompleteness,
};
use sampler::{SamplingError, SamplingEvent, ScriptedResponse};
use ApiBackend::{ChatCompletions, Messages, Responses};

fn reply(response: ConversationResponse) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response,
    }])
}
fn fail(error: SamplingError) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Error {
        request_id: String::new(),
        error,
    }])
}
fn overflow() -> ScriptedResponse {
    fail(SamplingError::ContextWindowExceeded)
}
fn short() -> ScriptedResponse {
    reply(ConversationResponse::assistant("continue reading", vec![]))
}
fn valid() -> ScriptedResponse {
    reply(ConversationResponse::assistant(
        sampler::scripted::summary_body(1300),
        vec![],
    ))
}

async fn run(
    api: ApiBackend,
    window: u64,
    scripts: Vec<ScriptedResponse>,
    success: bool,
) -> Vec<RequestPayload> {
    run_with_policy(api, window, scripts, success, true).await
}

async fn run_with_policy(
    api: ApiBackend,
    window: u64,
    scripts: Vec<ScriptedResponse>,
    success: bool,
    allow_omission: bool,
) -> Vec<RequestPayload> {
    run_with_reasoning(api, window, scripts, success, allow_omission, None).await
}

async fn run_with_reasoning(
    api: ApiBackend,
    window: u64,
    scripts: Vec<ScriptedResponse>,
    success: bool,
    allow_omission: bool,
    reasoning: Option<ConversationItem>,
) -> Vec<RequestPayload> {
    let dir = tempfile::tempdir().unwrap();
    let chat = chat::ChatStateHandle::spawn(dir.path().join("sample.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = sampler::scripted_handle_with_limits(scripts, window, 8192);
    let scope = ProviderScope::new(api, "test", "model");
    let mut ep = sampler.current_endpoint();
    ep.api_backend = api;
    ep.model = "model".into();
    ep.prompt_cache.enabled = true;
    ep.prompt_cache.allow_compaction_tool_omission = allow_omission;
    ep.prompt_cache.supports_prompt_cache_key = true;
    sampler.update_endpoint_scoped(ep, scope.clone()).unwrap();
    let handle = AgentHost::new_session_with_handles(
        dir.path().into(),
        sampler,
        chat.clone(),
        Arc::new(tools::AtomicPermission::deny_by_default()),
        SessionWiring::new(scope),
    );
    chat.push_user_message("original question".into())
        .await
        .unwrap();
    if let Some(reasoning) = reasoning {
        chat.push_item(reasoning).await.unwrap();
    }
    chat.push_item(ConversationItem::assistant(
        "",
        vec![protocol::ToolCall {
            id: "k".into(),
            name: "read_file".into(),
            arguments: r#"{"file_path":"a"}"#.into(),
        }],
    ))
    .await
    .unwrap();
    let body = format!(
        "HEAD {}MID-EVIDENCE{} LAST-TAG",
        "a".repeat(5994),
        "a".repeat(5994)
    );
    chat.push_item(ConversationItem::tool_result("k", body))
        .await
        .unwrap();
    chat.push_user_message("followup?".into()).await.unwrap();
    let before = chat.items().await.unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    let res = tokio::time::timeout(std::time::Duration::from_secs(5), rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(res == Ok(true), success, "{res:?}");
    let stored = chat.items().await.unwrap();
    if success {
        assert!(chat::retained_compaction_summary(&stored).is_some_and(|s| s.contains("Step 12")));
    } else {
        assert_eq!(before, stored);
    }
    handle.shutdown().await.unwrap();
    let requests = probe.captured_requests();
    assert!(requests.iter().all(RequestPayload::preserves_pause_turn));
    requests
}

#[test]
fn short_plain_history_ignores_bootstrap_but_preserves_rich_inputs() {
    let env = ConversationItem::user(format!(
        "<environment_context>{}</environment_context>",
        "x".repeat(800)
    ));
    let mut rows = vec![
        ConversationItem::system("large system".repeat(100)),
        env.clone(),
        ConversationItem::user("hello"),
        ConversationItem::assistant("hi", vec![]),
    ];
    assert!(short_plain_history(&rows));
    let ConversationItem::User(mut image) = env else {
        unreachable!()
    };
    image.images.push(protocol::ImageRef::path("photo.png"));
    for item in [
        ConversationItem::User(image),
        ConversationItem::tool_result("id", "ok"),
        ConversationItem::system_reminder("prior summary"),
        ConversationItem::interjection_user("wait"),
    ] {
        rows.push(item);
        assert!(!short_plain_history(&rows));
        rows.pop();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn marker_only_fit_never_samples_or_replaces_history() {
    let r = run(Responses, 1000, vec![valid()], false).await;
    assert!(r.is_empty());
    for row in [
        ConversationItem::system("prompt"),
        ConversationItem::user("/compact"),
        ConversationItem::user("<environment_context>cwd=/tmp</environment_context>"),
        ConversationItem::user("[Tool result (read):\n\n[... truncated 32000 bytes ...]\n]"),
        ConversationItem::assistant("\n[... truncated 10 bytes ...]", vec![]),
    ] {
        assert!(!has_summary_source(&row));
    }
    assert!(has_summary_source(&ConversationItem::user(
        "[Tool result (read):\nfile.rs\n[... truncated 32000 bytes ...]\n]"
    )));
}

fn verbatim_source(
    rows: &mut Vec<ConversationItem>,
    retained: &BTreeSet<u64>,
    scope: &ProviderScope,
) {
    let mut request = protocol::RequestBuilder::adopt(
        ConversationRequest::new(scope.clone(), std::mem::take(rows), vec![]),
        None,
    )
    .unwrap();
    prepare_verbatim_source(&mut request, retained, scope);
    *rows = request.items.clone();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compact_rejected_fitted_reduces_previews_even_with_existing_input_cap() {
    for api in [Responses, ChatCompletions, Messages] {
        let requests = run(
            api,
            56_000,
            vec![overflow(), overflow(), overflow(), valid()],
            true,
        )
        .await;
        assert_eq!(requests.len(), 4);
        let mut last = u64::MAX;
        for r in &requests {
            let size = estimate_request_token_budget(r).input_tokens();
            assert!(size < last);
            last = size;
            let text = source(r);
            assert!(
                text.contains("HEAD") && text.contains("LAST-TAG") && text.contains("followup?")
            );
            assert_eq!(r.prompt_cache_key, requests[0].prompt_cache_key);
        }
    }
}

#[test]
fn compact_late_cache_admission_releases_request_and_bounds_quota_refits() {
    let budget = protocol::ContentBudget::new(64, 8192);
    let mut stage = CompactInputStage::Verbatim;
    let mut preview = 4096;
    for expected in [4096, 2048, 1024, 512, 256, 128, 0] {
        let mut request = protocol::RequestBuilder::adopt(
            ConversationRequest::new(
                ProviderScope::new(Responses, "test", "model"),
                vec![ConversationItem::user("evidence")],
                vec![],
            ),
            Some(&budget),
        )
        .unwrap();
        let used = budget.snapshot().bytes;
        let hold = budget.try_reserve(0, 8192 - used).unwrap();
        assert!(request
            .set_prompt_cache(
                Some("key"),
                None,
                protocol::PromptCacheWireOptions {
                    enabled: true,
                    send_prompt_cache_key: true,
                    apply_messages_cache_control: false,
                    openai_breakpoints: None
                }
            )
            .is_err());
        assert!(request.set_reasoning_effort("high", false).is_err());
        let action = refit_after_quota(&mut stage, &mut preview, true);
        if expected == 0 {
            assert!(action.is_err());
        } else {
            assert!(action.is_ok() && stage == CompactInputStage::Fitted);
            assert_eq!(preview, expected);
        }
        drop(hold);
        drop(request);
        assert_eq!(budget.snapshot().bytes, 0);
    }
}

#[test]
fn compact_retry_diagnostics_distinguish_refit_and_repeated_transport() {
    let mut a = SummaryAttempts::default();
    use CompactInputStage::{Fitted, Verbatim};
    assert_eq!(a.submitted(Verbatim, "one"), (None, "initial"));
    for (stage, reason, prev, id, n) in [
        (Verbatim, "quality", "one", "two", 2),
        (Verbatim, "transport", "two", "three", 3),
        (Fitted, "input_overflow", "three", "four", 1),
        (Fitted, "output_length", "four", "five", 2),
    ] {
        a.reason = Some(reason);
        assert_eq!(a.submitted(stage, id), (Some(prev.into()), reason));
        assert_eq!(a.stage_attempt, n);
    }
}

#[test]
fn compact_borrowed_results_survive_repair_reused_ids_and_quota_release() {
    let call = |id: &str| {
        ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: id.into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
        )
    };
    let inputs = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("question"),
        call("missing"),
        ConversationItem::user("continue"),
        call("a"),
        ConversationItem::tool_result("a", format!("HEAD{}TAIL", "a".repeat(64 * 1024))),
        call("a"),
        ConversationItem::tool_result("a", "second"),
        call("empty"),
        ConversationItem::tool_result("empty", ""),
    ];
    let budget = protocol::ContentBudget::new(128, 48 * 1024);
    let source = SummarySource::prepare(
        &inputs,
        &BTreeSet::new(),
        &BTreeSet::new(),
        true,
        &sampler::ImageBudget::default(),
        Some(&budget),
    )
    .unwrap();
    let ConversationItem::ToolResult(t) = &inputs[5] else {
        panic!()
    };
    assert_eq!(source.bodies[0].as_ptr(), t.content.as_ptr());
    let prompt = ConversationItem::user("summarize");
    let stage = CompactInputStage::Fitted;
    assert!(source.scratch(stage, 4096, true, &prompt).is_err());
    let claim = source.scratch(stage, 1024, false, &prompt).unwrap();
    let (rows, _) = compact_stage_history(
        stage,
        &source.rows,
        &prompt,
        Some(56_000),
        8192,
        0,
        &[],
        true,
        false,
        None,
        1024,
        &source.bodies,
    );
    let text = rows
        .iter()
        .filter_map(|r| match r {
            ConversationItem::User(u) => Some(&u.content),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(text
        .iter()
        .any(|s| s.contains(protocol::INTERRUPTED_TOOL_RESULT)));
    assert!(text
        .iter()
        .any(|s| s.contains("HEAD") && s.contains("TAIL") && !s.contains("second")));
    assert!(text.iter().any(|s| s.contains("second")));
    drop(rows);
    drop(claim);
    drop(source);
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}

#[test]
fn compact_seven_dense_files_keep_early_and_late_tags_in_small_window() {
    let mut rows = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("start"),
    ];
    for n in 1..=7 {
        rows.push(ConversationItem::assistant("read file", vec![]));
        rows.push(ConversationItem::tool_result(
            format!("id{n}"),
            format!("start{n}{}end{n}", "12345678 ".repeat(1400)),
        ));
    }
    let (preview, _) = compact_stage_items(
        CompactInputStage::Fitted,
        &rows,
        &ConversationItem::user("summary"),
        8192,
        0,
        &[],
    );
    for n in 1..=7 {
        assert!(preview.iter().any(|r|matches!(r,ConversationItem::User(u) if u.content.contains(&format!("start{n}")) && u.content.contains(&format!("end{n}")))));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compact_dense_successive_commits_bound_next_main_and_keep_native_pairs() {
    for api in [Responses, ChatCompletions, Messages] {
        let dir = tempfile::tempdir().unwrap();
        let chat = chat::ChatStateHandle::spawn(dir.path().join("continuous.jsonl"), "sys".into())
            .await
            .unwrap();
        let handoff = "Write approval revoked. Keep config/repro.toml and /tmp/outside/repro.log. Observed R-92CA, R-06DB, R-E741.";
        let first = reply(ConversationResponse::assistant(
            format!("{handoff}\n{}", sampler::scripted::summary_body(1300)),
            vec![],
        ));
        let (sampler, probe) =
            sampler::scripted_handle_with_limits(vec![first, valid()], 56_000, 8192);
        let scope = ProviderScope::new(api, "test", "model");
        let mut ep = sampler.current_endpoint();
        ep.api_backend = api;
        ep.model = "model".into();
        sampler.update_endpoint_scoped(ep, scope.clone()).unwrap();
        let handle = AgentHost::new_session_with_handles(
            dir.path().into(),
            sampler,
            chat.clone(),
            Arc::new(tools::AtomicPermission::deny_by_default()),
            SessionWiring::new(scope.clone()),
        );
        let prior = [
            "Allow writing a report. Keep config/repro.toml and /tmp/outside/repro.log.",
            "Revoke write access. Wait for approval.",
        ];
        for message in prior {
            chat.push_user_message(message.into()).await.unwrap();
            chat.push_item(ConversationItem::assistant("Acknowledged", vec![]))
                .await
                .unwrap();
        }
        let codes = ["R-92CA", "R-06DB", "R-E741", "R-4185"];
        chat.push_user_message("Read seven files, read-only approved".into())
            .await
            .unwrap();
        for i in 1..=4 {
            let id = format!("call_{i}");
            let mut thought = native_reasoning(&scope);
            if let ConversationItem::Reasoning(r) = &mut thought {
                r.id = Some(format!("rs_{i}"));
            }
            chat.push_item(thought).await.unwrap();
            chat.push_item(ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: id.clone(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                }],
            ))
            .await
            .unwrap();
            chat.push_item(ConversationItem::tool_result(
                id,
                format!("{}验收代码 {}", "12345678 ".repeat(1400), codes[i - 1]),
            ))
            .await
            .unwrap();
            if i < 3 {
                continue;
            }
            let (tx, rx) = tokio::sync::oneshot::channel();
            handle.send(SessionCommand::Compact {
                focus: None,
                respond_to: tx,
            });
            assert_eq!(rx.await.unwrap(), Ok(true));
            let main = chat
                .build_request(vec![], scope.clone())
                .await
                .unwrap()
                .request;
            let results = main
                .items
                .iter()
                .filter(|r| matches!(r, ConversationItem::ToolResult(_)))
                .count();
            assert_eq!(results, 1);
            assert!(main.items.iter().any(
                |r| matches!(r,ConversationItem::ToolResult(t) if t.content.ends_with(codes[i - 1]))
            ));
            let body = match api {
                Responses => protocol::responses::encode_responses(&main),
                ChatCompletions => protocol::chat_completions::encode_chat_completions(&main),
                Messages => protocol::messages::encode_messages(&main),
            }
            .unwrap();
            let wire = body.to_string();
            let marker = match api {
                Responses => "reasoning",
                ChatCompletions => "reasoning_content",
                Messages => "signature",
            };
            assert!(wire.contains(marker) && wire.contains("read_file"));
            let estimate = estimate_candidate_request_tokens(
                main.items.clone(),
                &[],
                "",
                &scope,
                true,
                &sampler::ImageBudget::default(),
            );
            assert!((12_600..24_080).contains(&estimate), "{estimate}");
        }
        let sent = probe.captured_requests();
        assert_eq!(sent.len(), 2);
        let original = source(&sent[0]);
        assert!(original.find(prior[0]).unwrap() < original.find(prior[1]).unwrap());
        assert!(codes[..3].iter().all(|code| original.contains(code)));
        assert!(!original.contains(codes[3]));
        let next = sent[1].items.iter().filter(|item| {
            matches!(item, ConversationItem::SystemReminder(r) if r.compaction_summary && r.content.contains(handoff))
        }).count();
        assert_eq!(next, 1);
        assert!(source(&sent[1]).contains(codes[3]));
        for (i, request) in sent.iter().enumerate() {
            let ConversationItem::User(last) = request.items.last().unwrap() else {
                panic!()
            };
            assert!(last.content.contains(INITIAL_SUMMARY_PROMPT));
            assert_eq!(last.content.contains(SUMMARY_UPDATE_RULE), i == 1);
        }
        handle.shutdown().await.unwrap();
    }
}

fn native_reasoning(scope: &ProviderScope) -> ConversationItem {
    ConversationItem::Reasoning(protocol::ReasoningItem {
        scope: scope.clone(),
        text: Some("native reasoning".into()),
        encrypted: Some("signature".into()),
        id: Some("rs_1".into()),
        raw: None,
        duration_ms: None,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verbatim_reuses_main_wire_history_until_overflow_on_each_backend() {
    for api in [Responses, ChatCompletions, Messages] {
        let dir = tempfile::tempdir().unwrap();
        let chat = chat::ChatStateHandle::spawn(dir.path().join("prefix.jsonl"), "sys".into())
            .await
            .unwrap();
        let scope = ProviderScope::new(api, "test", "model");
        let (sampler, probe) =
            sampler::scripted_handle_with_limits(vec![short(), overflow(), valid()], 56_000, 8192);
        let mut ep = sampler.current_endpoint();
        ep.api_backend = api;
        ep.model = "model".into();
        sampler.update_endpoint_scoped(ep, scope.clone()).unwrap();
        let handle = AgentHost::new_session_with_handles(
            dir.path().into(),
            sampler,
            chat.clone(),
            Arc::new(tools::AtomicPermission::deny_by_default()),
            SessionWiring::new(scope.clone()),
        );
        chat.push_item(ConversationItem::user(
            "<environment_context>cwd=/demo</environment_context>",
        ))
        .await
        .unwrap();
        chat.push_user_message("question".into()).await.unwrap();
        chat.push_item(native_reasoning(&scope)).await.unwrap();
        let id = protocol::pack_responses_tool_id("call_1", Some("fc_1"));
        chat.push_item(ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: id.clone(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
        ))
        .await
        .unwrap();
        chat.push_item(ConversationItem::tool_result(id, "evidence ".repeat(1100)))
            .await
            .unwrap();
        let main = chat.build_request(vec![], scope).await.unwrap().request;
        let (tx, rx) = tokio::sync::oneshot::channel();
        handle.send(SessionCommand::Compact {
            focus: None,
            respond_to: tx,
        });
        assert_eq!(rx.await.unwrap(), Ok(true));
        handle.shutdown().await.unwrap();
        let reqs = probe.captured_requests();
        assert_eq!(reqs.len(), 3);
        let encode = |r: &ConversationRequest| {
            match api {
                Responses => protocol::responses::encode_responses(r),
                // The Messages encoder moves its last cache_control marker to the
                // appended instruction. Compare content and negotiated marks separately.
                Messages => protocol::messages::encode_messages_with_cache_control(r, None, false),
                ChatCompletions => protocol::chat_completions::encode_chat_completions(r),
            }
            .unwrap()
        };
        let initial = encode(&main);
        let field = if api == Responses {
            "input"
        } else {
            "messages"
        };
        let prefix = initial[field].as_array().unwrap();
        assert!(initial.to_string().contains("environment_context"));
        if api == Responses {
            assert!(prefix.iter().any(|item| item["id"] == "fc_1"));
        }
        for req in &reqs[..2] {
            assert_eq!(req.tool_choice, ToolChoice::None);
            let body = encode(req);
            let rows = body[field].as_array().unwrap();
            assert_eq!(rows.len(), prefix.len() + 1);
            assert!(rows.starts_with(prefix), "{api:?}");
            if api == Messages {
                let mut expected = (*main).clone();
                expected.tools.clone_from(&req.tools);
                expected.prompt_cache_options = req.prompt_cache_options;
                expected.items.push(req.items.last().unwrap().clone());
                let marked = protocol::messages::encode_messages(req).unwrap();
                assert_eq!(
                    marked["messages"],
                    protocol::messages::encode_messages(&expected).unwrap()["messages"]
                );
            }
        }
        assert!(!reqs[2]
            .items
            .iter()
            .any(|r| r.is_environment_context() || matches!(r, ConversationItem::Reasoning(_))));
        assert!(source(&reqs[2]).contains("evidence"));
    }
}

#[test]
fn verbatim_drops_dangling_native_pairs_and_preserves_foreign_boundaries() {
    let scope = ProviderScope::new(Responses, "test", "model");
    let other = ProviderScope::new(Responses, "other", "model");
    let question = ConversationItem::user("keep");
    let mut rows = vec![
        native_reasoning(&other),
        question.clone(),
        native_reasoning(&scope),
        ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "dangling".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
        ),
    ];
    verbatim_source(&mut rows, &BTreeSet::new(), &scope);
    assert_eq!(rows, vec![native_reasoning(&other), question]);
}

#[test]
fn verbatim_preserves_responses_pairing_across_foreign_reasoning() {
    let scope = ProviderScope::new(Responses, "a", "model");
    let other = ProviderScope::new(Responses, "b", "model");
    for paired in [None, Some(false), Some(true)] {
        let mut assistant = ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "call_1|fc_1".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
        );
        if let ConversationItem::Assistant(a) = &mut assistant {
            a.responses_tool_ids_paired = paired;
        }
        let mut rows = vec![
            ConversationItem::user("q"),
            native_reasoning(&scope),
            native_reasoning(&other),
            assistant,
            ConversationItem::tool_result("call_1|fc_1", "ok"),
        ];
        let encode = |rows| {
            protocol::responses::encode_responses(&ConversationRequest::new(
                scope.clone(),
                rows,
                vec![],
            ))
            .unwrap()
        };
        let main = encode(rows.clone());
        verbatim_source(&mut rows, &BTreeSet::new(), &scope);
        let body = encode(rows);
        assert_eq!(main["input"], body["input"]);
        let calls = body["input"].as_array().unwrap();
        let call = calls.iter().find(|r| r["type"] == "function_call").unwrap();
        assert_eq!(call["call_id"], "call_1");
        assert!(call.get("id").is_none());
        assert_eq!(calls.iter().filter(|r| r["type"] == "reasoning").count(), 1);
    }
}

#[test]
fn verbatim_messages_keeps_signed_and_redacted_blocks_without_unsigned_drafts() {
    let scope = ProviderScope::new(Messages, "a", "model");
    let ConversationItem::Reasoning(mut unsigned) = native_reasoning(&scope) else {
        unreachable!()
    };
    unsigned.encrypted = None;
    unsigned.text = Some("unsigned draft".into());
    let mut redacted = unsigned.clone();
    redacted.raw = Some(
        protocol::ProviderRawItem::new(
            r#"{"type":"redacted_thinking","data":"opaque"}"#.to_owned(),
        )
        .unwrap(),
    );
    let mut rows = vec![
        ConversationItem::user("q"),
        ConversationItem::Reasoning(unsigned),
        native_reasoning(&scope),
        ConversationItem::Reasoning(redacted),
        ConversationItem::assistant("confirmed", vec![]),
    ];
    verbatim_source(&mut rows, &BTreeSet::new(), &scope);
    let body = protocol::messages::encode_messages(&ConversationRequest::new(scope, rows, vec![]))
        .unwrap();
    let wire = body.to_string();
    assert!(!wire.contains("unsigned draft"));
    assert!(wire.contains("signature") && wire.contains("opaque") && wire.contains("confirmed"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compact_oversize_reasoning_fits_text_without_unpaired_native_tools() {
    for api in [Responses, ChatCompletions, Messages] {
        let scope = ProviderScope::new(api, "test", "model");
        let mut reasoning = native_reasoning(&scope);
        let ConversationItem::Reasoning(r) = &mut reasoning else {
            unreachable!()
        };
        r.text = Some("1234".repeat(28_000));
        let requests = run_with_reasoning(
            api,
            56_000,
            vec![short(), valid()],
            true,
            false,
            Some(reasoning),
        )
        .await;
        assert_eq!(requests.len(), 2);
        for req in &requests {
            assert!(req
                .items
                .iter()
                .all(|r| !matches!(r, ConversationItem::Reasoning(_))));
            assert!(req.tools.is_empty());
            assert!(req
                .items
                .iter()
                .all(|r| !matches!(r, ConversationItem::ToolResult(_))));
            assert!(source(req).contains("MID-EVIDENCE"));
            let encoded = match api {
                Responses => protocol::responses::encode_responses(req),
                ChatCompletions => protocol::chat_completions::encode_chat_completions(req),
                Messages => protocol::messages::encode_messages(req),
            }
            .unwrap();
            assert!(encoded.get("tools").is_none());
            assert!(!encoded.to_string().contains("\"tool_calls\""));
            assert!(summary_output_fits(
                estimate_request_token_budget(req),
                Some(56_000),
                8192
            ));
        }
        let end = requests[0].items.len() - 1;
        assert_eq!(requests[0].items[..end], requests[1].items[..end]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compact_shared_retry_falls_back_under_content_quota() {
    let dir = tempfile::tempdir().unwrap();
    let chat = chat::ChatStateHandle::spawn(dir.path().join("quota.jsonl"), "sys".into())
        .await
        .unwrap();
    let budget = protocol::ContentBudget::new(4096, 8 * 1024 * 1024);
    let gate = |text: String| {
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        (
            ScriptedResponse::Gated {
                started: started.clone(),
                release: release.clone(),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant(text, vec![]),
                }],
            },
            started,
            release,
        )
    };
    let (first, sent, proceed) = gate("continue reading".into());
    let (second, retried, finish) = gate(sampler::scripted::summary_body(1300));
    let (sampler, probe) = sampler::scripted_handle_with_limits(vec![first, second], 128_000, 8192);
    let handle = AgentHost::new_session_with_handles(
        dir.path().into(),
        sampler,
        chat.clone(),
        Arc::new(tools::AtomicPermission::deny_by_default()),
        SessionWiring::new(ProviderScope::new(Responses, "test", "model"))
            .with_delivery_policy(crate::EventDeliveryPolicy::Reliable(budget.clone())),
    );
    chat.push_user_message("start".into()).await.unwrap();
    for i in 0..3 {
        let id = format!("k{i}");
        chat.push_item(ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: id.clone(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
        ))
        .await
        .unwrap();
        chat.push_item(ConversationItem::tool_result(
            id,
            format!("head{i}{}tail{i}", "1".repeat(32 * 1024)),
        ))
        .await
        .unwrap();
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    let timeout = std::time::Duration::from_secs(10);
    tokio::time::timeout(timeout, sent.notified())
        .await
        .unwrap();
    // Simulate pressure from a second user of the connection after admission.
    // Leave room for previews but not a second copy of the native history.
    let before = budget.snapshot();
    let pressure = budget
        .try_reserve(0, before.max_bytes - before.bytes - 48 * 1024)
        .unwrap();
    let held = probe.captured_requests();
    assert!(held[0].belongs_to(&budget));
    assert!(held[0].try_to_builder().is_err());
    proceed.notify_one();
    let mut rx = rx;
    tokio::select! {
        _ = retried.notified() => {},
        result = &mut rx => panic!("no retry: {result:?}, budget {:?}", budget.snapshot()),
        _ = tokio::time::sleep(timeout) => panic!("retry timed out"),
    }
    drop(pressure);
    finish.notify_one();
    assert_eq!(
        tokio::time::timeout(timeout, rx).await.unwrap().unwrap(),
        Ok(true)
    );
    handle.shutdown().await.unwrap();
    let reqs = probe.captured_requests();
    assert_eq!(reqs.len(), 2);
    assert!(!reqs[0].tools.is_empty());
    assert!(reqs[1].tools.is_empty());
    let text = source(&reqs[1]);
    for i in 0..3 {
        assert!(text.contains(&format!("head{i}")));
        assert!(text.contains(&format!("tail{i}")));
    }
    assert!(text.len() < 48 * 1024);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compact_dense_fitted_previews_survive_conservative_preflight() {
    let dir = tempfile::tempdir().unwrap();
    let chat = chat::ChatStateHandle::spawn(dir.path().join("dense.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = sampler::scripted_handle_with_limits(vec![valid()], 8192, 4096);
    let handle = AgentHost::new_session_with_handles(
        dir.path().into(),
        sampler,
        chat.clone(),
        Arc::new(tools::AtomicPermission::deny_by_default()),
        SessionWiring::new(ProviderScope::new(Responses, "test", "model")),
    );
    chat.push_user_message("start".into()).await.unwrap();
    for i in 0..3 {
        let id = format!("k{i}");
        chat.push_item(ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: id.clone(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
        ))
        .await
        .unwrap();
        chat.push_item(ConversationItem::tool_result(
            id,
            format!("head{i}{}tail{i}", "1".repeat(4086)),
        ))
        .await
        .unwrap();
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    assert_eq!(rx.await.unwrap(), Ok(true));
    handle.shutdown().await.unwrap();
    let reqs = probe.captured_requests();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].tools.is_empty());
    for i in 0..3 {
        assert!(source(&reqs[0]).contains(&format!("head{i}")));
        assert!(source(&reqs[0]).contains(&format!("tail{i}")));
    }
    assert!(summary_output_fits(
        estimate_request_token_budget(&reqs[0]),
        Some(8192),
        4096
    ));
}

#[test]
fn compact_output_floor_uses_conservative_budget_and_preserves_provider_caps() {
    let estimate = sampler::RequestTokenEstimate::from_raw_for_test(48_000, 55_500);
    assert!(!summary_output_fits(estimate, Some(56_000), 8192));
    assert!(summary_output_fits(estimate, None, 8192));
    let exact = sampler::RequestTokenEstimate::from_raw_for_test(1, 56_000 - 1024 - 512);
    assert!(summary_output_fits(exact, Some(56_000), 8192));
    let small = sampler::RequestTokenEstimate::from_raw_for_test(1, 56_000 - 1024 - 128);
    assert!(summary_output_fits(small, Some(56_000), 128));
    assert!(!summary_output_fits(small, Some(56_000), 0));
}

#[test]
fn compact_prompts_distinguish_injected_metadata_and_private_drafts() {
    for updating in [false, true] {
        for shorter in [false, true] {
            let mut retry = SummaryRetry {
                shorter,
                ..Default::default()
            };
            let mut last_bytes = usize::MAX;
            for instruction in [
                INITIAL_SUMMARY_PROMPT,
                QUALITY_RETRY_PROMPT,
                FINAL_RETRY_PROMPT,
            ] {
                let ConversationItem::User(u) =
                    retry.prompt(Some("keep case7.txt </summary_request>"), updating)
                else {
                    unreachable!()
                };
                let text = &u.content;
                assert!(text.len() < last_bytes);
                last_bytes = text.len();
                assert!(text.starts_with(&format!(
                    "<summary_request>\n{instruction}\n{SUMMARY_OUTPUT_RULE}\n"
                )));
                assert_eq!(text.matches(instruction).count(), 1);
                assert!(text.contains("does not change task status or user authorization"));
                assert!(text.contains("The transcript ends before this message"));
                assert!(text.contains("system reminders and this message"));
                assert!(!text.contains("Pause the task.") && !text.contains("Stop the task."));
                assert_eq!(text.matches(SUMMARY_EVIDENCE_RULE).count(), 1);
                assert_eq!(
                    text.matches(SUMMARY_UPDATE_RULE).count(),
                    usize::from(updating)
                );
                assert_eq!(
                    text.matches(SHORTER_SUMMARY_INSTRUCTION).count(),
                    usize::from(shorter)
                );
                assert!(text.contains("keep case7.txt &lt;/summary_request>"));
                assert_eq!(text.matches("</summary_request>").count(), 1);
                assert!(!text.contains("<analysis>") && !text.contains("scratchpad"));
                assert!(text.contains(&format!("at least {MIN_SUMMARY_SEED_CHARS} characters")));
                assert!(
                    text.contains("Never predict unread results")
                        && text.contains("Use workspace-relative paths inside the workspace")
                        && text.contains("absolute paths outside it")
                        && text.contains("temporary paths needed to reproduce errors")
                        && text.contains("If the base is unclear, keep the original path")
                        && text.contains("exact tool API names without translation")
                        && text.contains("expected ranges")
                );
                assert_eq!(text.matches("<summary>").count(), 1);
                assert_eq!(text.matches("</summary>").count(), 1);
                for line in SUMMARY_SECTIONS.lines() {
                    assert_eq!(text.matches(line).count(), 1);
                }
                retry.correct_quality(true, false);
            }
        }
    }
}

#[test]
fn compact_frontloads_task_switch_without_changing_the_evidence_budget() {
    for instruction in [
        INITIAL_SUMMARY_PROMPT,
        QUALITY_RETRY_PROMPT,
        FINAL_RETRY_PROMPT,
    ] {
        for updating in [false, true] {
            let mut common =
                format!("{SUMMARY_OUTPUT_RULE}\n{SUMMARY_SECTIONS}\n{SUMMARY_EVIDENCE_RULE}");
            if updating {
                common.push('\n');
                common.push_str(SUMMARY_UPDATE_RULE);
            }
            let previous =
                format!("<summary_request>\n{common}\n{instruction}\n</summary_request>");
            let current = build_summarizer_prompt(instruction, None, updating);
            assert_eq!(
                current,
                format!("<summary_request>\n{instruction}\n{common}\n</summary_request>")
            );
            assert_eq!(current.len(), previous.len());
            let estimate = |text| estimate_items_tokens(&[ConversationItem::user(text)]);
            assert_eq!(estimate(current), estimate(previous));
        }
    }
}

fn task_report() -> String {
    let mut report =
        String::from("## Verification complete\n\n| File | Code | Result |\n|---|---|---|\n");
    for i in 1..=12 {
        report.push_str(&format!(
            "| case{i}.txt | R-{:04} | read_file returned row {} |\n",
            i * 713,
            i * 23
        ));
    }
    report
}

#[test]
fn handoff_structure_distinguishes_reports_from_plain_and_markdown_summaries() {
    let report = task_report();
    assert!(has_summary_content(&report));
    let empty = SUMMARY_SECTIONS
        .lines()
        .map(|s| format!("{}: None\n", s.split_once(": ").unwrap().0))
        .collect::<String>();
    assert!(is_degenerate_summary(&format!("{report}\n{empty}")));
    assert!(is_degenerate_summary(&format!("{empty}\n{report}")));
    for text in [
        report.clone(),
        format!("<summary>{report}</summary>"),
        format!("<summary>{report}"),
    ] {
        assert!(is_degenerate_summary(&text));
        assert!(usable_truncated_summary(&ConversationResponse::assistant(text, vec![])).is_none());
    }
    let body = sampler::scripted::summary_body(800);
    for valid in [
        body.clone(),
        body.replace("\n1. ", "\n### **1.** ").replace(": ", "："),
        body.replace("2. Files and Code", "## Files and Code"),
    ] {
        assert!(!is_degenerate_summary(&valid));
        assert!(!is_degenerate_summary(&format!(
            "<summary>{valid}</summary>"
        )));
    }
    for invalid in [
        body.replace("4. All User Messages", "4. More details"),
        body.replace(
            "5. Current Work and Next Step",
            "5. Current Work and Next Steps",
        ),
        body.replace("3. Errors and Fixes", "4. All User Messages")
            .replace(
                "4. All User Messages: review",
                "3. Errors and Fixes: review",
            ),
    ] {
        assert!(is_degenerate_summary(&invalid));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_task_reports_retry_without_replacing_history_or_changing_the_prefix() {
    for api in [Responses, ChatCompletions, Messages] {
        let report = || reply(ConversationResponse::assistant(task_report(), vec![]));
        for (last, success) in [(valid(), true), (report(), false)] {
            let sent =
                run_with_policy(api, 56_000, vec![report(), report(), last], success, false).await;
            assert_eq!(sent.len(), 3);
            let (prefix, _) = split_wire_instruction(api, &sent[0]);
            for request in &sent[1..] {
                assert_eq!(split_wire_instruction(api, request).0, prefix);
                assert_eq!(request.prompt_cache_key, sent[0].prompt_cache_key);
            }
        }
    }
}

#[test]
fn handoff_sections_keep_user_revisions_and_authority_in_order() {
    let focus = "Keep /tmp/other/repro.log and config/repro.toml";
    let text = build_summarizer_prompt(INITIAL_SUMMARY_PROMPT, Some(focus), true);
    assert!(text.contains(focus));
    assert!(text.contains("scope changes"));
    assert!(text.contains("confirmed causes"));
    assert!(text.contains("each real user message in chronological order"));
    assert!(text.contains("corrections, approvals and cancellations"));
    assert!(text.contains("Exclude tool results, injected metadata, system reminders"));
    assert!(text.contains("next action authorized by the latest user request"));
    assert!(!text.contains("Strip temporary working directories"));
    assert_eq!(text.matches(SUMMARY_SECTIONS).count(), 1);
}

#[test]
fn reflowed_handoff_rules_alone_never_count_as_evidence() {
    let echo = format!("{INITIAL_SUMMARY_PROMPT}\n{SUMMARY_EVIDENCE_RULE}").replace(". ", ".\n");
    assert!(echo.len() >= MIN_SUMMARY_SEED_CHARS);
    assert!(!has_summary_content(&echo));
    let body = sampler::scripted::summary_body(720);
    let mixed = format!("{echo}\n{body}");
    assert_eq!(summary_evidence(&mixed), summary_evidence(&body));
    assert!(has_summary_content(&mixed));
}

#[test]
fn compact_instruction_echoes_are_not_handoff_evidence() {
    for instruction in [
        INITIAL_SUMMARY_PROMPT,
        QUALITY_RETRY_PROMPT,
        FINAL_RETRY_PROMPT,
    ] {
        let empty = format!(
            "{instruction}\n{SUMMARY_EVIDENCE_RULE}\n{SUMMARY_UPDATE_RULE}\n{SUMMARY_SECTIONS}"
        );
        assert!(empty.chars().count() > MIN_SUMMARY_SEED_CHARS);
        assert!(!has_summary_content(&empty));
        for template in [SUMMARY_SECTIONS, LEGACY_SUMMARY_SECTIONS] {
            let reflowed =
                format!("{instruction}\n{SUMMARY_EVIDENCE_RULE}\n{template}").replace(". ", ".\n");
            assert!(!has_summary_content(&reflowed));
            assert!(usable_truncated_summary(&ConversationResponse::assistant(
                format!("<summary>{reflowed}"),
                vec![]
            ))
            .is_none());
        }
        assert!(has_summary_content(&sampler::scripted::summary_body(720)));
    }
}

fn source(r: &RequestPayload) -> String {
    r.items
        .iter()
        .filter_map(|row| match row {
            ConversationItem::User(u) => Some(u.content.as_str()),
            ConversationItem::Assistant(a) => Some(a.content.as_str()),
            ConversationItem::ToolResult(t) => Some(t.content.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
        .split("<summary_request>")
        .next()
        .unwrap()
        .trim_end()
        .to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fitted_retries_freeze_source_across_instruction_changes() {
    for (window, reason) in [(36_200, None), (36_350, Some(StopReason::MaxTokens))] {
        let mut answer = ConversationResponse::assistant("short", vec![]);
        answer.stop_reason = reason;
        let requests = run(
            ChatCompletions,
            window,
            vec![overflow(), reply(answer), valid()],
            true,
        )
        .await;
        assert_eq!(requests.len(), 3);
        let first = source(&requests[1]);
        assert!(first.contains("LAST-TAG") && first.contains("truncated"));
        assert!(
            first == source(&requests[2]),
            "retry changed fitted source at {window}"
        );
        assert_ne!(requests[1].items.last(), requests[2].items.last());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn small_windows_retain_real_history_and_overflow_bounds_tool_expansion() {
    for w in [8192, 16_384, 32_000, 56_000, 0] {
        let r = run(Responses, w, vec![overflow(), valid()], true).await;
        let first = source(&r[1]);
        assert!(
            first.contains("original question") && first.contains("followup?"),
            "window {w}"
        );
        assert!(
            first.contains("HEAD") && first.contains("LAST-TAG") && !first.contains("MID-EVIDENCE"),
            "window {w}"
        );
        assert!(
            estimate_request_token_budget(&r[1]).input_tokens()
                < estimate_request_token_budget(&r[0]).input_tokens()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_proven_input_exhaustion_demotes_even_on_length_stop() {
    for stop in [StopReason::Stop, StopReason::MaxTokens] {
        let response = ConversationResponse {
            stop_reason: Some(stop),
            usage: Some(TokenUsage {
                input_tokens: Some(56001),
                output_tokens: Some(0),
                total_tokens: Some(56001),
                completeness: UsageCompleteness::Complete,
                ..Default::default()
            }),
            ..Default::default()
        };
        let r = run(Responses, 56_000, vec![reply(response), valid()], true).await;
        assert!(source(&r[1]).contains("truncated") && source(&r[1]).contains("LAST-TAG"));
        assert!(!r[1]
            .items
            .iter()
            .any(|row| matches!(row, ConversationItem::ToolResult(_))));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nonempty_and_partial_usage_do_not_discard_evidence() {
    for (content, completeness) in [
        ("progress", UsageCompleteness::Complete),
        ("", UsageCompleteness::Partial),
    ] {
        let mut response = ConversationResponse::default();
        if !content.is_empty() {
            response = ConversationResponse::assistant(content, vec![]);
        }
        response.usage = Some(TokenUsage {
            input_tokens: Some(60_000),
            output_tokens: Some(1),
            completeness,
            ..Default::default()
        });
        let r = run(Responses, 56_000, vec![reply(response), valid()], true).await;
        assert_eq!(r.len(), 2);
        assert!(source(&r[1]).contains("MID-EVIDENCE"));
        assert_eq!(r[1].tools.is_empty(), content.is_empty());
    }
}

fn split_wire_instruction(api: ApiBackend, req: &RequestPayload) -> (Vec<u8>, String) {
    let mut body = match api {
        Responses => protocol::responses::encode_responses(req),
        ChatCompletions => protocol::chat_completions::encode_chat_completions(req),
        Messages => protocol::messages::encode_messages(req),
    }
    .unwrap();
    let field = if api == Responses {
        "input"
    } else {
        "messages"
    };
    let last = body[field].as_array_mut().unwrap().pop().unwrap();
    assert_eq!(last["role"], "user");
    (serde_json::to_vec(&body).unwrap(), last.to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_failures_leave_both_quality_corrections_and_freeze_transport_retries() {
    for api in [Responses, ChatCompletions, Messages] {
        let transient = || {
            fail(SamplingError::Api {
                status: 503,
                message: "unavailable".into(),
                error_code: None,
                should_retry: None,
            })
        };
        let mut limited = ConversationResponse::assistant("truncated", vec![]);
        limited.stop_reason = Some(StopReason::MaxTokens);
        let requests = run_with_policy(
            api,
            56_000,
            vec![
                reply(limited),
                transient(),
                short(),
                transient(),
                short(),
                valid(),
            ],
            true,
            false,
        )
        .await;
        assert_eq!(requests.len(), 6);
        for (from, to) in [(1, 2), (3, 4)] {
            assert!(std::ptr::eq(
                requests[from].items.as_ptr(),
                requests[to].items.as_ptr()
            ));
        }
        let first = &requests[0];
        let (prefix, _) = split_wire_instruction(api, first);
        for (i, r) in requests.iter().enumerate() {
            let instruction = match i {
                0..=2 => INITIAL_SUMMARY_PROMPT,
                3..=4 => QUALITY_RETRY_PROMPT,
                _ => FINAL_RETRY_PROMPT,
            };
            let (wire, last) = split_wire_instruction(api, r);
            assert!(
                wire == prefix,
                "changed {api:?} prefix at attempt {}",
                i + 1
            );
            assert!(last.contains(&format!(
                r"<summary_request>\n{instruction}\n{SUMMARY_OUTPUT_RULE}"
            )));
            assert_eq!(last.contains(SHORTER_SUMMARY_INSTRUCTION), i > 0);
            assert_eq!(r.prompt_cache_key, first.prompt_cache_key);
        }
        let exhausted = run_with_policy(
            api,
            56_000,
            vec![transient(), short(), transient(), transient(), valid()],
            false,
            false,
        )
        .await;
        assert_eq!(exhausted.len(), 4);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_length_and_quality_retries_preserve_verbatim_input() {
    let mut limited = ConversationResponse::assistant("unfinished", vec![]);
    limited.stop_reason = Some(StopReason::MaxTokens);
    let filler = reply(ConversationResponse::assistant("x".repeat(2_000), vec![]));
    let r = run(
        Responses,
        56_000,
        vec![reply(limited), filler, short(), valid()],
        true,
    )
    .await;
    assert_eq!(r.len(), 4);
    for request in &r[1..] {
        assert_eq!(r[0].prompt_cache_key, request.prompt_cache_key);
        assert!(source(request) == source(&r[0]));
        assert!(
            matches!(request.items.last(), Some(ConversationItem::User(u))
            if u.content.contains(SHORTER_SUMMARY_INSTRUCTION))
        );
    }
    assert!(matches!(r[2].items.last(), Some(ConversationItem::User(u))
        if u.content.contains(QUALITY_RETRY_PROMPT)));
    assert!(matches!(r[3].items.last(), Some(ConversationItem::User(u))
        if u.content.contains(FINAL_RETRY_PROMPT)));
    assert!(r[..3].iter().all(|req| req.tools == r[0].tools));
    assert!(
        r[3].tools.is_empty(),
        "the opt-in Responses policy still applies"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incomplete_refused_or_only_commentary_never_becomes_a_summary() {
    for (stop, phase) in [
        (StopReason::ProviderRefusal, None),
        (StopReason::PauseTurn, None),
        (StopReason::Stop, Some(AssistantPhase::Commentary)),
        (StopReason::Stop, Some(AssistantPhase::PartialAnswer)),
        (
            StopReason::Stop,
            Some(AssistantPhase::Other("draft".into())),
        ),
    ] {
        let scripts = (0..3)
            .map(|_| {
                reply(ConversationResponse {
                    stop_reason: Some(stop),
                    items: vec![ConversationItem::assistant_with_phase(
                        sampler::scripted::summary_body(1300),
                        vec![],
                        phase.clone(),
                    )],
                    ..Default::default()
                })
            })
            .collect();
        let r = run(Responses, 56_000, scripts, false).await;
        assert_eq!(
            r.len(),
            if stop == StopReason::ProviderRefusal {
                1
            } else {
                3
            }
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_final_content_counts_for_normal_and_truncated_summaries() {
    for phase in [
        Some(AssistantPhase::PartialAnswer),
        Some(AssistantPhase::Other("draft".into())),
        None,
    ] {
        let draft = ConversationItem::assistant_with_phase(
            sampler::scripted::summary_body(1300),
            vec![],
            phase,
        );
        let mut response = ConversationResponse::with_items(vec![
            draft,
            ConversationItem::assistant_with_phase(
                "brief",
                vec![],
                Some(AssistantPhase::FinalAnswer),
            ),
        ]);
        response.stop_reason = Some(StopReason::Stop);
        let r = run(
            Responses,
            56_000,
            vec![reply(response.clone()), valid()],
            true,
        )
        .await;
        assert_eq!(r.len(), 2, "the short final answer needs a retry");
        response.stop_reason = Some(StopReason::MaxTokens);
        assert!(usable_truncated_summary(&response).is_none());
        response.items[1] = ConversationItem::assistant_with_phase(
            format!("<summary>kept {}", sampler::scripted::summary_body(800)),
            vec![],
            Some(AssistantPhase::FinalAnswer),
        );
        let partial = usable_truncated_summary(&response).unwrap();
        assert!(partial.starts_with(&format!("{TRUNCATED_SUMMARY_MARKER}\nkept ")));
        assert!(!partial.contains("Step 12"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permanent_failures_are_terminal_even_on_a_quality_retry() {
    for error in [
        SamplingError::Api {
            status: 400,
            message: "bad request".into(),
            error_code: None,
            should_retry: None,
        },
        SamplingError::Api {
            status: 503,
            message: "busy".into(),
            error_code: None,
            should_retry: Some(false),
        },
        SamplingError::Stream {
            message: "bad".into(),
            error_code: Some("invalid_request_error".into()),
            should_retry: None,
        },
        SamplingError::Stream {
            message: "unavailable".into(),
            error_code: None,
            should_retry: Some(false),
        },
        SamplingError::Api {
            status: 429,
            message: "insufficient_quota".into(),
            error_code: Some("insufficient_quota".into()),
            should_retry: None,
        },
        SamplingError::Auth {
            status: 401,
            message: "auth".into(),
        },
        SamplingError::Protocol {
            kind: "body",
            bytes: 10,
            limit: 1,
        },
        SamplingError::Config {
            message: "config".into(),
        },
        SamplingError::ProviderRefusal {
            message: "refused".into(),
        },
    ] {
        let r = run(
            Responses,
            56_000,
            vec![short(), fail(error), valid()],
            false,
        )
        .await;
        assert_eq!(r.len(), 2);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn responses_empty_or_tool_attempts_retry_without_declarations() {
    let call = protocol::ToolCall {
        id: "attempt".into(),
        name: "read_file".into(),
        arguments: "{}".into(),
    };
    for first in [
        ConversationResponse::assistant("\n\n", vec![]),
        ConversationResponse::assistant("", vec![call]),
    ] {
        let r = run(Responses, 56_000, vec![reply(first), valid()], true).await;
        assert_eq!(r.len(), 2);
        assert!(!r[0].tools.is_empty() && r[1].tools.is_empty());
        assert_eq!(r[0].prompt_cache_key, r[1].prompt_cache_key);
        assert!(r[1].prompt_cache_key.is_some());
        let wire = protocol::responses::encode_responses(&r[1]).unwrap();
        assert!(wire.get("tools").is_none() && wire.get("tool_choice").is_none());
        assert_eq!(
            wire["instructions"],
            protocol::responses::encode_responses(&r[0]).unwrap()["instructions"]
        );
        assert!(source(&r[0]) == source(&r[1]));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blank_retries_keep_evidence_when_responses_opts_into_omission() {
    for api in [Responses, Messages, ChatCompletions] {
        let blank = || reply(ConversationResponse::assistant("\n\n", vec![]));
        let r = run(api, 56_000, vec![blank(), blank(), valid()], true).await;
        assert_eq!(r.len(), 3);
        let last = r[0].items.len() - 1;
        for req in &r[1..] {
            assert_eq!(&r[0].items[1..last], &req.items[1..last]);
            assert_eq!(r[0].prompt_cache_key, req.prompt_cache_key);
            assert_eq!(req.tools.is_empty(), api == Responses);
        }
        if api == Responses {
            assert!(r[0].prompt_cache_key.is_some());
            assert_eq!(r[0].items[0], r[1].items[0]);
            let first = protocol::responses::encode_responses(&r[1]).unwrap();
            let last = protocol::responses::encode_responses(&r[2]).unwrap();
            assert_eq!(last["instructions"], COMPACT_SYSTEM_PROMPT);
            assert_ne!(first["instructions"], last["instructions"]);
            let (first_prompt, first_history) =
                first["input"].as_array().unwrap().split_last().unwrap();
            let (final_prompt, final_history) =
                last["input"].as_array().unwrap().split_last().unwrap();
            assert_eq!(first_history, final_history);
            assert_ne!(first_prompt, final_prompt);
            assert!(final_prompt.to_string().contains(FINAL_RETRY_PROMPT));
        } else {
            assert_eq!(r[0].items[0], r[2].items[0]);
            assert_ne!(r[1].items.last(), r[2].items.last());
        }
    }
}

#[test]
fn distinguish_progress_from_a_short_formatted_handoff_after_tools() {
    let tools = [ConversationItem::tool_result("id", "next file")];
    for progress in ["继续读下一个文件。", "Opening src/main.rs", "  "] {
        assert!(continues_summary_task(progress, &tools));
    }
    for brief in [
        "<summary>done</summary>",
        "## 1. Goals",
        "Summary\nfiles: a.rs",
    ] {
        assert!(!continues_summary_task(brief, &tools));
    }
    assert!(!continues_summary_task(
        "short answer",
        &[ConversationItem::user("question")]
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compact_default_quality_rounds_change_only_final_wire_instruction() {
    for api in [Responses, ChatCompletions, Messages] {
        let reqs = run_with_policy(
            api,
            56_000,
            vec![
                short(),
                reply(ConversationResponse::assistant("\n\n", vec![])),
                valid(),
            ],
            true,
            false,
        )
        .await;
        assert_eq!(reqs.len(), 3);
        let mut prefix = None;
        for (req, instruction) in reqs.iter().zip([
            INITIAL_SUMMARY_PROMPT,
            QUALITY_RETRY_PROMPT,
            FINAL_RETRY_PROMPT,
        ]) {
            let (body, last) = split_wire_instruction(api, req);
            assert!(last.contains(&format!(
                r"<summary_request>\n{instruction}\n{SUMMARY_OUTPUT_RULE}"
            )));
            assert!(last.contains(SUMMARY_EVIDENCE_RULE));
            for section in SUMMARY_SECTIONS.lines() {
                assert!(last.contains(section));
            }
            assert!(!req.tools.is_empty());
            assert_eq!(req.prompt_cache_key, reqs[0].prompt_cache_key);
            if let Some(previous) = &prefix {
                assert_eq!(previous, &body)
            } else {
                prefix = Some(body)
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_responses_retries_keep_declarations_and_only_change_the_last_instruction() {
    assert!(!protocol::PromptCachePolicy::default().allow_compaction_tool_omission);
    let blank = || reply(ConversationResponse::assistant("\n", vec![]));
    let r = run_with_policy(
        Responses,
        56_000,
        vec![blank(), blank(), valid()],
        true,
        false,
    )
    .await;
    assert_eq!(r.len(), 3);
    let end = r[0].items.len() - 1;
    for pair in r.windows(2) {
        assert_eq!(pair[0].prompt_cache_key, pair[1].prompt_cache_key);
        assert_eq!(&pair[0].items[..end], &pair[1].items[..end]);
        assert_ne!(pair[0].items.last(), pair[1].items.last());
        assert!(!pair[0].tools.is_empty());
        assert_eq!(pair[0].tools, pair[1].tools);
        assert_eq!(
            protocol::responses::encode_responses(&pair[1]).unwrap()["tool_choice"],
            "none"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn degraded_quality_retries_keep_the_same_source_but_change_the_wire_prompt() {
    for api in [ChatCompletions, Messages, Responses] {
        let r = run(
            api,
            56_000,
            vec![overflow(), short(), short(), valid()],
            true,
        )
        .await;
        assert_eq!(r.len(), 4);
        for pair in r[1..].windows(2) {
            assert!(pair[1].tools.is_empty());
            assert_eq!(source(&pair[0]), source(&pair[1]));
            assert_ne!(pair[0].items.last(), pair[1].items.last());
        }
    }
}

#[test]
fn quality_retry_uses_the_current_binding_after_a_policy_change() {
    let focus = Some("keep the timeout");
    let mut retry = SummaryRetry::default();
    let original = retry.prompt(focus, false);
    retry.correct_quality(false, false);
    let first = retry.prompt(focus, false);
    assert!(!retry.omit_tools(true));
    assert_ne!(first, original);
    retry.correct_quality(false, false);
    assert!(retry.omit_tools(true));
    let last = retry.prompt(focus, false);
    assert_ne!(last, original);
    assert_ne!(last, first);
    // Policy changes may affect tools, never the chosen quality instruction.
    assert!(!retry.omit_tools(false));
    assert!(matches!(last, ConversationItem::User(ref u) if
        u.content.contains("keep the timeout") && u.content.contains(FINAL_RETRY_PROMPT)));
    retry.correct_quality(true, false);
    assert_eq!(retry.prompt(focus, false), last);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn formatted_short_summary_keeps_prefix_on_first_correction() {
    for api in [Responses, Messages, ChatCompletions] {
        let brief = reply(ConversationResponse::assistant(
            "<summary>1. Primary Request and Intent: inspect a.rs</summary>",
            vec![],
        ));
        let r = run(api, 56_000, vec![brief, valid()], true).await;
        assert_eq!(r[0].tools, r[1].tools);
        assert_eq!(r[0].prompt_cache_key, r[1].prompt_cache_key);
        assert_eq!(
            r[0].items[..r[0].items.len() - 1],
            r[1].items[..r[1].items.len() - 1]
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preserve_tool_prefix_and_cache_key_until_responses_final_quality_retry() {
    for api in [ChatCompletions, Messages, Responses] {
        let r = run(api, 56_000, vec![short(), short(), valid()], true).await;
        assert_eq!(r.len(), 3);
        assert!(!r[0].tools.is_empty());
        for (i, req) in r.iter().enumerate() {
            assert_eq!(req.tools.is_empty(), api == Responses && i == 2);
            assert_eq!(req.prompt_cache_key, r[0].prompt_cache_key);
            assert_eq!(req.prompt_cache_key.is_some(), api != Messages);
            assert!(source(&r[0]) == source(req));
            let wire = match api {
                Responses => protocol::responses::encode_responses(req),
                Messages => protocol::messages::encode_messages(req),
                ChatCompletions => protocol::encode_chat_completions(req),
            }
            .unwrap();
            assert!(wire.to_string().contains("MID-EVIDENCE"));
            if api == Messages {
                assert!(wire.to_string().contains("cache_control"));
                assert_eq!(wire["tool_choice"]["type"], "none");
            } else if !req.tools.is_empty() {
                assert_eq!(wire["tool_choice"], "none");
            }
        }
    }
}
