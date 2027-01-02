use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use chat::ChatStateHandle;
use clap::Parser;
use protocol::{ConversationResponse, ProviderScope, ToolCall};
use sampler::derive_provider_scope;
use sampler::{scripted_handle, SamplingError, SamplingEvent, ScriptedResponse};
use shell::{AgentHost, SamplerConfig, SessionEvent, SessionWiring};
use tandrio::{
    merge_stdin_prompt, run, run_headless, run_headless_with_event_observer, ApiBackend,
    AuthScheme, Cli, EnvSnapshot, HeadlessPermission,
};

fn test_wiring() -> SessionWiring {
    SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "gpt-5",
    ))
}
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

fn completed_text(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, vec![]),
    }])
}

fn completed_with_calls(content: &str, tool_calls: Vec<ToolCall>) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(content, tool_calls),
    }])
}

fn tool_call(id: &str, name: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: arguments.into(),
    }
}

async fn spawn_headless(
    scripts: Vec<ScriptedResponse>,
    permission: Arc<HeadlessPermission>,
) -> (shell::SessionHandle, tempfile::TempDir) {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(scripts);
    let handle = AgentHost::new_session_with_handles(cwd, sampler, chat, permission, test_wiring());
    (handle, workspace)
}

async fn run_captured(prompt: &str) -> (i32, String, String) {
    let (handle, _workspace) = spawn_headless(
        vec![ScriptedResponse::Events(vec![
            SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "Hel".into(),
            },
            SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "lo".into(),
            },
            SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("Hello world", vec![]),
            },
        ])],
        Arc::new(HeadlessPermission::new(false)),
    )
    .await;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_headless(
        handle,
        prompt.into(),
        &mut stdout,
        &mut stderr,
        CancellationToken::new(),
    )
    .await;
    (
        code,
        String::from_utf8_lossy(&stdout).into_owned(),
        String::from_utf8_lossy(&stderr).into_owned(),
    )
}

#[tokio::test]
async fn stdout_is_exactly_final_text_not_concatenated_deltas() {
    // 脚本 TextDelta("Hel"), TextDelta("lo"), Completed("Hello world")  ← 注意 final 不是 delta 拼接
    let (code, stdout, stderr) = run_captured("hi").await;
    assert_eq!(code, 0);
    assert_eq!(stdout, "Hello world\n");
    assert!(!stdout.contains("Helo")); // 没有把 delta 拼进 stdout
    let _ = stderr;
}

#[tokio::test]
async fn empty_is_exit_0() {
    // 空 items（无 reasoning / text / tools）→ Empty，stdout 为空。
    let (handle, _workspace) = spawn_headless(
        vec![ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::with_items(vec![]),
        }])],
        Arc::new(HeadlessPermission::new(false)),
    )
    .await;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_headless(
        handle,
        "hi".into(),
        &mut stdout,
        &mut stderr,
        CancellationToken::new(),
    )
    .await;
    assert_eq!(code, 0);
    assert!(String::from_utf8_lossy(&stdout).is_empty());
}

#[tokio::test]
async fn provider_failures_show_only_safe_user_guidance_without_extra_requests() {
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    let home = tempfile::tempdir().unwrap();
    for (status, provider, expected) in [
        (401, "default", "TANDRIO_API_KEY"),
        (403, "default", "TANDRIO_API_KEY"),
        (401, "relay", "api_key_env"),
        (401, "key-canary", "[redacted]"),
        (403, "header-canary", "[redacted]"),
        (400, "relay", "model ID"),
        (404, "relay", "base_url"),
    ] {
        server.reset().await;
        Mock::given(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(status).set_body_json(serde_json::json!({
                    "error": {"message":"Authorization: Bearer body-canary"}
                })),
            )
            .mount(&server)
            .await;
        let config = if provider == "default" {
            format!("api_key='key-canary'\nbase_url='{}'\nmodel_discovery=false\nheaders={{'X-Example'='$TEST_HEADER'}}\nmodel='m'\n", server.uri())
        } else {
            format!("[[providers]]\nid='{provider}'\napi_key='key-canary'\nbase_url='{}'\nmodel_discovery=false\nheaders={{'X-Api-Key'='header-canary'}}\n[[providers.models]]\nid='m'\n", server.uri())
        };
        std::fs::write(home.path().join("config.toml"), config).unwrap();
        let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_tandrio"))
            .env_clear()
            .env("HOME", home.path())
            .env("TANDRIO_HOME", home.path())
            .env("TEST_HEADER", "header-canary")
            .env("PATH", std::env::var_os("PATH").unwrap())
            .current_dir(home.path())
            .args(["-p", "hi"])
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty());
        let message = String::from_utf8(output.stderr).unwrap();
        assert!(
            message.contains(expected) && message.contains("config.toml"),
            "{message}"
        );
        assert!(message.contains(&status.to_string()), "{message}");
        if provider == "relay" {
            assert!(message.contains("'relay'"), "{message}");
        }
        if provider == "default" {
            assert!(
                message.contains("'default'") && message.contains("top-level api_key"),
                "{message}"
            );
            assert!(
                !message.contains("[[providers]]") && !message.contains("api_key_env"),
                "{message}"
            );
        } else if matches!(status, 401 | 403) {
            assert!(
                message.contains("[[providers]]") && !message.contains("TANDRIO_API_KEY"),
                "{message}"
            );
        }
        for secret in [
            "key-canary",
            "header-canary",
            "body-canary",
            "Authorization",
        ] {
            assert!(!message.contains(secret), "{message}");
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn error_is_exit_1() {
    // SamplingError::Auth
    let (handle, _workspace) = spawn_headless(
        vec![ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: SamplingError::Auth {
                status: 401,
                message: "bad key".into(),
            },
        }])],
        Arc::new(HeadlessPermission::new(false)),
    )
    .await;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_headless(
        handle,
        "hi".into(),
        &mut stdout,
        &mut stderr,
        CancellationToken::new(),
    )
    .await;
    assert_eq!(code, 1);
    assert!(String::from_utf8_lossy(&stdout).is_empty());
    let diagnostic = String::from_utf8_lossy(&stderr);
    assert!(
        diagnostic.contains("Authentication rejected by provider") && diagnostic.contains("401")
    );
    assert!(diagnostic.contains("config.toml") && diagnostic.contains("api_key"));
    assert!(!diagnostic.contains("bad key"));
}

#[tokio::test]
async fn session_creation_error_is_exit_2_without_sending_prompt() {
    // resume_path 不存在或 ChatState failing opener；断言 stderr 有原因、sampler submits == 0。
    let (_sampler, probe) = scripted_handle(vec![completed_text("should not sample")]);
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    let missing = cwd.join("missing.jsonl");
    let started = AgentHost::new_session(
        cwd,
        SamplerConfig {
            base_url: "https://example.invalid/v1".into(),
            api_key: Some("k".into()),
            model: "gpt-5".into(),
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::Bearer,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            context_window: 256_000,
            context_window_overridden: true,
            max_completion_tokens: 8_192,
            max_completion_tokens_overridden: true,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            auto_compact_threshold_percent: 85,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: true,
            accepts_images: true,
            generation: 0,
            provider_scope: derive_provider_scope(
                ApiBackend::ChatCompletions,
                None,
                "gpt-5",
                "https://example.invalid/v1",
            )
            .unwrap(),
        },
        Arc::new(HeadlessPermission::new(false)),
        Some(missing),
        test_wiring(),
    )
    .await;

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = match started {
        Ok(handle) => {
            run_headless(
                handle,
                "hi".into(),
                &mut stdout,
                &mut stderr,
                CancellationToken::new(),
            )
            .await
        }
        Err(err) => {
            let _ = writeln!(&mut stderr, "{err}");
            2
        }
    };

    assert_eq!(code, 2);
    let err = String::from_utf8_lossy(&stderr);
    assert!(
        !err.is_empty(),
        "stderr should explain why session init failed"
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 0);

    let home = tempfile::tempdir().unwrap();
    let cli = Cli::try_parse_from(["tandrio", "--resume", "-p", "hi"]).unwrap();
    let env = EnvSnapshot {
        api_key: Some("k".into()),
        ..Default::default()
    };
    assert_eq!(run(cli, env, Some(home.path().to_path_buf())).await, 2);
}

#[tokio::test]
async fn interrupt_sends_cancel_and_exits_1() {
    let (sampler, probe) = scripted_handle(vec![ScriptedResponse::HangUntilCancel]);
    let workspace = tempfile::tempdir().unwrap();
    let history = tempfile::tempdir().unwrap();
    let handle = AgentHost::new_session_with_handles(
        workspace.path().to_path_buf(),
        sampler,
        ChatStateHandle::spawn(history.path().join("session.jsonl"), "sys".into())
            .await
            .unwrap(),
        Arc::new(HeadlessPermission::new(false)),
        test_wiring(),
    );
    let interrupt = CancellationToken::new();
    let cancel_flag = interrupt.clone();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = {
        let run = run_headless(handle, "hi".into(), &mut stdout, &mut stderr, interrupt);
        tokio::pin!(run);
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel_flag.cancel();
        timeout(Duration::from_secs(2), run).await.unwrap()
    };
    assert_eq!(code, 1);
    assert_eq!(probe.active_requests.load(Ordering::SeqCst), 0);
    assert!(String::from_utf8_lossy(&stdout).is_empty());
}

#[tokio::test]
async fn default_cancels_write_and_bash_without_yes() {
    let (handle, workspace) = spawn_headless(
        vec![
            completed_with_calls(
                "",
                vec![
                    tool_call(
                        "c1",
                        "write_file",
                        r#"{"file_path":"created.txt","content":"secret"}"#,
                    ),
                    tool_call("c2", "bash", r#"{"command":"touch created.txt"}"#),
                ],
            ),
            completed_text("should-not-run"),
        ],
        Arc::new(HeadlessPermission::new(false)),
    )
    .await;
    let cwd = workspace.path();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_headless(
        handle,
        "do stuff".into(),
        &mut stdout,
        &mut stderr,
        CancellationToken::new(),
    )
    .await;
    assert_eq!(code, 1);
    assert!(String::from_utf8_lossy(&stdout).is_empty());
    assert!(!cwd.join("created.txt").exists());
    assert!(String::from_utf8_lossy(&stderr).contains("permission denied"));
}

#[tokio::test]
async fn default_allows_readonly_without_yes() {
    let (handle, _workspace) = spawn_headless(
        vec![
            completed_with_calls(
                "",
                vec![tool_call("c1", "list_dir", r#"{"file_path":"."}"#)],
            ),
            completed_text("listed"),
        ],
        Arc::new(HeadlessPermission::new(false)),
    )
    .await;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_headless(
        handle,
        "look".into(),
        &mut stdout,
        &mut stderr,
        CancellationToken::new(),
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(String::from_utf8_lossy(&stdout), "listed\n");
    assert!(String::from_utf8_lossy(&stderr).contains("list_dir"));
}

#[test]
fn stdin_tty_is_not_read() {
    assert_eq!(
        merge_stdin_prompt(Some("p".into()), true, "FROMSTDIN").unwrap(),
        "p"
    );
}

#[test]
fn stdin_pipe_appended() {
    assert_eq!(
        merge_stdin_prompt(Some("p".into()), false, "BODY").unwrap(),
        "p\nBODY"
    );
}

#[test]
fn stdin_binary_rejected() {
    assert!(merge_stdin_prompt(None, false, "a\0b").is_err());
}

#[test]
fn without_p_print_is_false() {
    let c = Cli::try_parse_from(["tandrio"]).unwrap();
    assert!(!c.print);
}

#[tokio::test]
async fn headless_prints_attach_skip_notice_to_stderr() {
    let (handle, workspace) = spawn_headless(
        vec![completed_text("ok")],
        Arc::new(HeadlessPermission::new(false)),
    )
    .await;
    let cwd = workspace.path();
    std::fs::write(cwd.join("bin.dat"), b"ok\0no").unwrap();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_headless(
        handle,
        "@bin.dat".into(),
        &mut stdout,
        &mut stderr,
        CancellationToken::new(),
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(String::from_utf8_lossy(&stdout), "ok\n");
    let err = String::from_utf8_lossy(&stderr);
    assert!(
        err.contains("skipped binary: bin.dat"),
        "headless must print attach skip notices to stderr, got {err}"
    );
}

#[tokio::test]
async fn bash_output_delta_goes_to_stderr_not_stdout() {
    let (handle, _workspace) = spawn_headless(
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "c1",
                    "bash",
                    r#"{"command":"printf 'hello\nworld\n'"}"#,
                )],
            ),
            completed_text("done"),
        ],
        Arc::new(HeadlessPermission::new(true)),
    )
    .await;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_headless(
        handle,
        "run".into(),
        &mut stdout,
        &mut stderr,
        CancellationToken::new(),
    )
    .await;
    assert_eq!(code, 0);
    let out = String::from_utf8_lossy(&stdout);
    let err = String::from_utf8_lossy(&stderr);
    assert_eq!(out, "done\n");
    assert!(
        err.lines().any(|line| line == "hello"),
        "stderr must contain streamed bash line, got {err}"
    );
    assert!(!out.contains("hello"));
}

#[tokio::test]
async fn headless_waits_for_session_shutdown_and_sets_exit_code_1_on_cleanup_unconfirmed() {
    let (handle, _workspace) = spawn_headless(
        vec![completed_text("all done")],
        Arc::new(HeadlessPermission::new(true)),
    )
    .await;
    let tasks = handle.tasks().expect("tasks registry");
    // Isolate shutdown failure from the turn's terminal-delivery gate.
    // A cleanup failure known before completion would reject the answer.
    let mut task_id = None;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_headless_with_event_observer(
        handle,
        "run".into(),
        &mut stdout,
        &mut stderr,
        CancellationToken::new(),
        |event| {
            if matches!(event, SessionEvent::TurnEnded { .. }) && task_id.is_none() {
                let id = tasks.insert_test_task(
                    "sleep 100",
                    Arc::new(std::sync::Mutex::new(String::new())),
                    tools::TaskStatus::Running,
                );
                tasks.mark_cleanup_unconfirmed(&id);
                task_id = Some(id);
            }
        },
    )
    .await;
    let task_id = task_id.expect("shutdown fault injected after turn completion");
    assert_eq!(
        code, 1,
        "exit code 0 must map to 1 when cleanup_unconfirmed is non-empty"
    );
    assert_eq!(String::from_utf8_lossy(&stdout), "all done\n");
    let err = String::from_utf8_lossy(&stderr);
    assert!(
        err.contains(&task_id),
        "stderr must include unconfirmed task id {task_id}, got: {err}"
    );

    let (handle2, _workspace2) = spawn_headless(
        vec![completed_text("cancelled turn")],
        Arc::new(HeadlessPermission::new(true)),
    )
    .await;
    let tasks2 = handle2.tasks().expect("tasks registry");
    let task_id2 = tasks2.insert_test_task(
        "sleep 200",
        Arc::new(std::sync::Mutex::new(String::new())),
        tools::TaskStatus::Running,
    );
    tasks2.mark_cleanup_unconfirmed(&task_id2);

    let cancel = CancellationToken::new();
    cancel.cancel();
    let mut stdout2 = Vec::new();
    let mut stderr2 = Vec::new();
    let code2 = run_headless(handle2, "run".into(), &mut stdout2, &mut stderr2, cancel).await;
    assert_eq!(code2, 1, "non-zero exit code stays non-zero");
    let err2 = String::from_utf8_lossy(&stderr2);
    assert!(
        err2.contains(&task_id2),
        "stderr must include unconfirmed task id {task_id2}, got: {err2}"
    );
}

#[tokio::test]
async fn headless_e2e_background_bash_with_auto_wake_disabled_and_clean_stdout() {
    headless_verification(false, "已修复").await;
}

#[tokio::test]
async fn bg_contract_e2e_headless() {
    headless_verification(true, "已修复").await;
}

#[tokio::test]
async fn bg_p1_headless_cannot_self_authorize_a_service() {
    headless_verification(false, "I retained the server and handed it to my parent").await;
}
async fn headless_verification(missing: bool, premature: &str) {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let (send, events) = tokio::sync::oneshot::channel();
    let (sampler, probe) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "bash",
                r#"{"command":"touch ready; while [ ! -f release ]; do sleep 0.02; done; exit 7","block_until_ms":0}"#,
            )],
        ),
        completed_text(premature),
        ScriptedResponse::DeferredEvents {
            started: started.clone(),
            events,
        },
        completed_text(if missing {
            ""
        } else {
            "verification failed, exit 7"
        }),
    ]);
    let handle = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler,
        chat,
        Arc::new(HeadlessPermission::new(true)),
        tandrio::headless_session_wiring(test_wiring().with_background_task_auto_wake(true)),
    );

    if missing {
        let release = Arc::new(tokio::sync::Notify::new());
        release.notify_one();
        handle.set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
            started: Arc::new(tokio::sync::Notify::new()),
            release,
            fail_with: Some("cleanup failed too".into()),
        }));
    }
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let tasks = handle.tasks().unwrap();
    let release = async {
        started.notified().await;
        while !cwd.join("ready").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let id = tasks.running_snapshots()[0].id.clone();
        std::fs::write(cwd.join("release"), "").unwrap();
        send.send(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                "",
                vec![tool_call(
                    "wait",
                    "get_task_output",
                    &serde_json::json!({"task_id":id,"timeout":5000}).to_string(),
                )],
            ),
        }])
        .unwrap();
    };
    let run = run_headless(
        handle,
        "launch background".into(),
        &mut stdout,
        &mut stderr,
        CancellationToken::new(),
    );
    let (code, ()) = timeout(Duration::from_secs(10), async {
        tokio::join!(run, release)
    })
    .await
    .unwrap();
    if missing {
        assert_eq!(code, 1);
        assert!(stdout.is_empty());
        let err = String::from_utf8_lossy(&stderr);
        assert!(
            err.contains("Background task verification incomplete. No new report was provided after reassessment.") && err.contains("cleanup failed too"),
            "{err}"
        );
        assert!(!err.contains(premature));
    } else {
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&stderr));
        assert_eq!(
            String::from_utf8_lossy(&stdout),
            "verification failed, exit 7\n"
        );
    }
    assert_eq!(probe.captured_requests().len(), 4);
    let requests = probe.captured_requests();
    assert!(requests.last().unwrap().items.iter().any(|item|matches!(item,protocol::ConversationItem::ToolResult(r) if r.content.contains("exited (7)"))));
    assert_eq!(requests.iter().filter(|r|r.items.iter().any(|item|matches!(item,protocol::ConversationItem::SystemReminder(r) if r.content.contains("Reminder 1.")))).count(),1);
}

#[tokio::test]
async fn headless_root_task_events_carry_correlation_and_root_cleanup_failure_exits_1() {
    let started = Arc::new(tokio::sync::Notify::new());
    let (reply, verification) = tokio::sync::oneshot::channel();
    let (handle, _workspace) = spawn_headless(
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "c-bg-1",
                    "bash",
                    r#"{"command":"printf 'bg-corr-ok\n'","block_until_ms":0}"#,
                )],
            ),
            ScriptedResponse::DeferredEvents {
                started: started.clone(),
                events: verification,
            },
            completed_text("root clean text"),
        ],
        Arc::new(HeadlessPermission::new(true)),
    )
    .await;
    let root_session_id = handle.session_id();
    let release = Arc::new(tokio::sync::Notify::new());
    release.notify_one();
    handle.set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
        started: Arc::new(tokio::sync::Notify::new()),
        release,
        fail_with: Some("root local teardown failed".into()),
    }));

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut events = Vec::new();
    let tasks = handle.tasks().unwrap();
    let verify = async {
        started.notified().await;
        let records = tasks.record_snapshots();
        let [task] = records.as_slice() else {
            panic!("{records:?}")
        };
        assert_eq!(task.tool_call_id.as_deref(), Some("c-bg-1"));
        let args = serde_json::json!({"task_id":task.id,"timeout":5000});
        reply
            .send(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant(
                    "",
                    vec![tool_call("verify-bg", "get_task_output", &args.to_string())],
                ),
            }])
            .unwrap();
    };
    let run = run_headless_with_event_observer(
        handle,
        "run bg".into(),
        &mut stdout,
        &mut stderr,
        CancellationToken::new(),
        |ev| events.push(ev.clone()),
    );
    let (code, ()) = timeout(Duration::from_secs(10), async { tokio::join!(run, verify) })
        .await
        .expect("headless terminal delivery and teardown");
    assert!(tasks.record_snapshots()[0].delivery.is_some());

    let out = String::from_utf8_lossy(&stdout);
    let err = String::from_utf8_lossy(&stderr);
    assert_eq!(code, 1, "root cleanup failure must exit 1; stderr:\n{err}");
    assert_eq!(out, "root clean text\n");
    assert!(
        err.contains("root local teardown failed"),
        "stderr must report root cleanup error:\n{err}"
    );

    let started_corr = events
        .iter()
        .find_map(|ev| match ev {
            SessionEvent::TaskStarted {
                tool_call_id,
                correlation,
                ..
            } if tool_call_id.as_deref() == Some("c-bg-1") => correlation.clone(),
            _ => None,
        })
        .expect("expected TaskStarted with AgentEventCorrelation");
    assert_eq!(started_corr.root_session_id, root_session_id);
    assert_eq!(started_corr.parent_session_id, None);
    assert_eq!(started_corr.session_id, root_session_id);
    assert_eq!(started_corr.agent_path, "/root");
    assert!(started_corr
        .turn_id
        .as_deref()
        .is_some_and(|id| !id.is_empty()));
    assert_eq!(started_corr.tool_call_id.as_deref(), Some("c-bg-1"));
}

#[tokio::test]
async fn headless_mode_omits_ask_user_and_instructs_non_interactive() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    let (sampler, probe) = scripted_handle(vec![completed_text("headless-ok")]);
    // Intentionally leave ToolScope::All on wiring to verify defensive stripping in AgentHost.
    let provider_scope = derive_provider_scope(
        ApiBackend::ChatCompletions,
        None,
        "gpt-5",
        "https://example.invalid/v1",
    )
    .unwrap();
    let sampler_cfg = SamplerConfig {
        base_url: "https://example.invalid/v1".into(),
        api_key: Some("k".into()),
        model: "gpt-5".into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::Bearer,
        headers: Vec::new(),
        header_values: Default::default(),
        command_cwd: None,
        query_params: Vec::new(),
        context_window: 256_000,
        context_window_overridden: true,
        max_completion_tokens: 8_192,
        max_completion_tokens_overridden: true,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: false,
        auto_compact_threshold_percent: 85,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: true,
        accepts_images: true,
        generation: 0,
        provider_scope: provider_scope.clone(),
    };
    let wiring = SessionWiring::new(provider_scope)
        .with_storage(chat::SessionStorageLayout {
            root: cwd.join("sessions"),
        })
        .with_interaction_mode(agent::InteractionMode::Headless)
        .with_sampler_override(sampler)
        .with_background_task_auto_wake(false);
    let handle = AgentHost::new_session_with_max_turns(
        cwd,
        sampler_cfg,
        Arc::new(HeadlessPermission::new(true)),
        None,
        None,
        wiring,
    )
    .await
    .unwrap();

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_headless(
        handle,
        "run non-interactively".into(),
        &mut stdout,
        &mut stderr,
        CancellationToken::new(),
    )
    .await;
    assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&stderr));

    let reqs = probe.captured_requests();
    let tools: std::collections::BTreeSet<String> =
        reqs[0].tools.iter().map(|t| t.name.clone()).collect();
    assert!(
        !tools.contains("ask_user"),
        "headless mode must strip ask_user: {tools:?}"
    );
    let sys = match reqs[0].items.first() {
        Some(protocol::ConversationItem::System(s)) => s.content.as_str(),
        other => panic!("missing system: {other:?}"),
    };
    assert!(
        sys.contains("Non-interactive headless run: no user reply can follow this turn."),
        "{sys}"
    );
    assert!(
        sys.contains("Never ask questions or wait for user confirmation"),
        "{sys}"
    );
}

#[tokio::test]
async fn pc_observe_headless() {
    let mut response = ConversationResponse::assistant("final", vec![]);
    response.usage = Some(protocol::TokenUsage {
        input_tokens: Some(100),
        cached_input_tokens: Some(25),
        completeness: protocol::UsageCompleteness::Partial,
        ..Default::default()
    });
    let (handle, _workspace) = spawn_headless(
        vec![ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response,
        }])],
        Arc::new(HeadlessPermission::new(false)),
    )
    .await;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut usage = Vec::new();
    let code = run_headless_with_event_observer(
        handle,
        "hi".into(),
        &mut stdout,
        &mut stderr,
        CancellationToken::new(),
        |event| {
            if let Some((_, cache)) = event.usage() {
                usage.push(cache);
            }
        },
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(stdout, b"final\n");
    assert!(
        usage.contains(&shell::CacheUsageSnapshot {
            last_input_tokens: Some(100),
            last_cached_input_tokens: Some(25),
            total_input_tokens: 100,
            total_cached_input_tokens: 25,
            ..Default::default()
        }),
        "{usage:?}"
    );
}

#[tokio::test]
async fn pc_observe_trace_and_missing_usage_after_hit() {
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let config_dir = home.path().join(".tandrio");
    std::fs::create_dir(&config_dir).unwrap();
    let secret = "endpoint credential with spaces";
    let mut ids = std::collections::BTreeSet::new();
    let mut session_id: Option<String> = None;
    for (i, (log, pinned, reading, expect_key, mode)) in [
        (false, "ordinary", Some(25), true, "implicit"),
        (true, "ordinary", Some(25), true, "implicit"),
        (true, "ordinary", None, false, "implicit"),
        (true, "ordinary", Some(0), true, "explicit"),
        (true, secret, Some(25), true, "implicit"),
    ]
    .into_iter()
    .enumerate()
    {
        server.reset().await;
        // Every UUIDv7 contains a 7. A short header must not erase the request ID.
        let extra = if log {
            ""
        } else {
            "[headers]\nX-Version='7'\n"
        };
        std::fs::write(config_dir.join("config.toml"), format!(
            "api='chat_completions'\nmodel='m'\nbase_url='{}'\napi_key='{secret}'\nmodel_discovery=false\nsupports_prompt_cache_key={expect_key}\nprompt_cache_key='{pinned}'\nsupports_prompt_cache_breakpoints=true\nprompt_cache_mode='{mode}'\n{extra}", server.uri())).unwrap();
        let mut chunk = serde_json::json!({"choices":[{"index":0,"delta":{"content":"final"},"finish_reason":"stop"}]});
        if let Some(cached) = reading {
            chunk["usage"] = serde_json::json!({"prompt_tokens":100,"completion_tokens":1,
                "total_tokens":101,"prompt_tokens_details":{"cached_tokens":cached}});
        }
        Mock::given(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                format!("data: {chunk}\n\ndata: [DONE]\n\n"),
                "text/event-stream",
            ))
            .mount(&server)
            .await;
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_tandrio"));
        cmd.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", home.path())
            .env("TANDRIO_HOME", &config_dir)
            .current_dir(workspace.path())
            .stdin(std::process::Stdio::null());
        if log {
            cmd.env("RUST_LOG", "tandrio::prompt_cache=info");
        }
        if i > 0 {
            cmd.args(["--resume", session_id.as_deref().unwrap()]);
        }
        let out = timeout(Duration::from_secs(30), cmd.args(["-p", "hi"]).output())
            .await
            .unwrap()
            .unwrap();
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(out.status.success(), "{err}");
        assert_eq!(out.stdout, b"final\n");
        if i == 0 {
            let mut found = Vec::new();
            for ws_entry in std::fs::read_dir(config_dir.join("sessions")).unwrap() {
                let ws_path = ws_entry.unwrap().path();
                if ws_path.is_dir() {
                    for file_entry in std::fs::read_dir(&ws_path).unwrap() {
                        let path = file_entry.unwrap().path();
                        if path.extension().and_then(|s| s.to_str()) == Some("jsonl") {
                            found.push(path);
                        }
                    }
                }
            }
            assert_eq!(found.len(), 1, "expected 1 session jsonl, got {found:?}");
            session_id = Some(
                found[0]
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap()
                    .to_string(),
            );
        }
        assert!(!err.contains(secret));
        let records: Vec<_> = err
            .lines()
            .filter(|line| line.contains("tandrio::prompt_cache"))
            .collect();
        assert_eq!(records.len(), 2 * usize::from(log), "{err}");
        if !log {
            let mut logs = std::fs::read_dir(config_dir.join("logs")).unwrap();
            let path = logs.next().unwrap().unwrap().path();
            assert!(logs.next().is_none());
            let text = std::fs::read_to_string(path).unwrap();
            assert!(!text.contains(secret));
            assert!(!text.contains(pinned));
            let rows = text
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .collect::<Vec<_>>();
            let policy = rows
                .iter()
                .find(|row| row["event"] == "request_policy")
                .unwrap();
            let usage = rows.iter().find(|row| row["event"] == "main").unwrap();
            assert_eq!(policy["cache_key_expected"], expect_key);
            assert_eq!(policy["cache_mode"], mode);
            assert!(uuid::Uuid::parse_str(policy["request_id"].as_str().unwrap()).is_ok());
            assert_eq!(policy["request_id"], usage["request_id"]);
            let completed = rows
                .iter()
                .find(|row| {
                    row["event"] == "request_completed" && row["request_id"] == policy["request_id"]
                })
                .expect("completion for the cache policy request");
            assert_eq!(completed["target"], "sampler::request");
            assert_eq!(completed["request_kind"], "main");
            let stops: Vec<_> = rows
                .iter()
                .filter(|row| row["event"] == "TURN_STOP")
                .collect();
            assert_eq!(stops.len(), 1, "{text}");
            let stop = stops[0];
            assert_eq!(stop["reason"], "normal");
            assert_eq!(stop["needs_investigation"], false);
            assert!(stop["elapsed_ms"].is_u64());
            for key in ["session_id", "turn_id", "request_id"] {
                assert_eq!(stop[key], completed[key], "{key}");
            }
            assert_eq!(completed["session_id"], usage["session_id"]);
            assert!(completed["session_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty()));
            assert!(completed["turn_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty()));
            assert_eq!(completed["attempt"], 1);
            assert_eq!(completed["status"], 200);
            assert_eq!(completed["cached_input_tokens"], 25);
            assert!(
                completed["first_token_ms"].as_u64().unwrap()
                    <= completed["first_text_ms"].as_u64().unwrap()
            );
            assert!(
                completed["first_text_ms"].as_u64().unwrap()
                    <= completed["total_ms"].as_u64().unwrap()
            );
            assert_eq!(usage["input_tokens"], 100);
            assert_eq!(usage["cached_input_tokens"], 25);
            assert_eq!(usage["uncached_input_tokens"], 75);
            assert_eq!(usage["cache_hit_percent"], 25.0);
            continue;
        }
        let policy = records[0];
        let record = records[1];
        assert!(policy.starts_with("tandrio_trace INFO tandrio::prompt_cache "));
        assert!(record.starts_with("tandrio_trace INFO tandrio::prompt_cache "));
        let id = record
            .split_whitespace()
            .find_map(|f| f.strip_prefix("request_id="))
            .unwrap();
        assert!(uuid::Uuid::parse_str(id).is_ok() && ids.insert(id.to_owned()));
        for field in [
            "kind=request_policy".to_string(),
            format!("request_id={id}"),
            format!("cache_mode={mode}"),
            format!("cache_key_expected={expect_key}"),
        ] {
            assert!(policy.split_whitespace().any(|s| s == field), "{policy}");
        }
        for field in [
            "kind=main",
            "model=m",
            "backend=chat_completions",
            "session_id=",
        ] {
            assert!(record.contains(field), "{record}");
        }
        let body = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .find(|request| request.url.path() == "/chat/completions")
            .unwrap()
            .body_json::<serde_json::Value>()
            .unwrap();
        assert_eq!(body["prompt_cache_options"]["mode"], mode);
        let wire_key = body["prompt_cache_key"].as_str();
        if !expect_key {
            assert!(wire_key.is_none());
            assert!(!record.contains("prompt_cache_key="));
        } else if pinned == secret {
            let wire_key = wire_key.unwrap();
            assert_eq!(
                Some(wire_key),
                protocol::normalize_prompt_cache_key(secret).as_deref()
            );
            assert!(record.contains("prompt_cache_key=<redacted>") && !record.contains(wire_key));
        } else {
            assert_eq!(wire_key, Some(pinned));
            assert!(record.contains("prompt_cache_key=ordinary"));
        }
        if let Some(cached) = reading {
            assert!(
                record.contains("input_tokens=100")
                    && record.contains(&format!("cached_input_tokens={cached}"))
                    && record.contains(&format!("cache_hit_percent={cached}")),
                "{record}"
            );
        } else {
            for absent in ["input_tokens=", "cache_hit_percent="] {
                assert!(!record.contains(absent), "{record}");
            }
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn headless_broken_pipe_terminates_via_sigpipe_after_cleanup() {
    use std::os::unix::process::ExitStatusExt;
    use std::process::Stdio;
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn collect_jsonl_files(root: &std::path::Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(root) else {
            return;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                collect_jsonl_files(&p, out);
            } else if p.extension().and_then(|s| s.to_str()) == Some("jsonl") {
                out.push(p);
            }
        }
    }

    let server = MockServer::start().await;
    let chunk = serde_json::json!({
        "choices": [{
            "index": 0,
            "delta": { "content": "final broken-pipe reply" },
            "finish_reason": "stop"
        }]
    });
    Mock::given(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            "text/event-stream",
        ))
        .mount(&server)
        .await;

    let write_cfg = |home: &std::path::Path| {
        let config_dir = home.join(".tandrio");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("config.toml"),
            format!(
                "api='chat_completions'\nmodel='m'\nbase_url='{}'\napi_key='test-key'\nmodel_discovery=false\n",
                server.uri()
            ),
        )
        .unwrap();
        config_dir
    };

    // 1. Direct binary spawn with closed stdout pipe -> signal(SIGPIPE) after session JSONL commit.
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let config_dir = write_cfg(home.path());
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_tandrio"));
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", home.path())
        .env("TANDRIO_HOME", &config_dir)
        .current_dir(workspace.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args(["-p", "hi"]);
    let mut child = cmd.spawn().expect("spawn tandrio");
    drop(child.stdout.take());
    let output = timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .expect("tandrio timed out")
        .expect("wait_with_output");
    assert_eq!(
        output.status.signal(),
        Some(libc::SIGPIPE),
        "expected SIGPIPE termination, status={:?}, stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), None);

    let mut jsonl_files = Vec::new();
    collect_jsonl_files(home.path(), &mut jsonl_files);
    assert!(
        !jsonl_files.is_empty(),
        "expected persisted session JSONL under {}",
        home.path().display()
    );
    let committed = jsonl_files.iter().any(|p| {
        std::fs::read_to_string(p)
            .map(|text| text.contains("final broken-pipe reply"))
            .unwrap_or(false)
    });
    assert!(
        committed,
        "session JSONL must contain committed assistant reply before SIGPIPE exit"
    );

    // 2. Shell wrapper (`sh -c`) observes exit status 141 when stdout pipe closes.
    let home_sh = tempfile::tempdir().unwrap();
    let workspace_sh = tempfile::tempdir().unwrap();
    let config_dir_sh = write_cfg(home_sh.path());
    let mut sh_cmd = tokio::process::Command::new("sh");
    sh_cmd
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", home_sh.path())
        .env("TANDRIO_HOME", &config_dir_sh)
        .current_dir(workspace_sh.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args([
            "-c",
            r#""$1" -p hi; exit $?"#,
            "sh",
            env!("CARGO_BIN_EXE_tandrio"),
        ]);
    let mut sh_child = sh_cmd.spawn().expect("spawn sh wrapper");
    drop(sh_child.stdout.take());
    let sh_output = timeout(Duration::from_secs(30), sh_child.wait_with_output())
        .await
        .expect("sh wrapper timed out")
        .expect("sh wait_with_output");
    assert_eq!(
        sh_output.status.code(),
        Some(141),
        "sh wrapper must observe exit code 141, status={:?}, stderr={}",
        sh_output.status,
        String::from_utf8_lossy(&sh_output.stderr)
    );

    // 3. A broken diagnostic pipe must leave stdout and the rolling log intact.
    let home = tempfile::tempdir().unwrap();
    let config_dir = write_cfg(home.path());
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let output = timeout(
        Duration::from_secs(30),
        tokio::process::Command::new(env!("CARGO_BIN_EXE_tandrio"))
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", home.path())
            .env("TANDRIO_HOME", &config_dir)
            .env("RUST_LOG", "tandrio::turn=info")
            .current_dir(workspace.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(writer)
            .args(["-p", "hi"])
            .spawn()
            .unwrap()
            .wait_with_output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"final broken-pipe reply\n");
    let stops = std::fs::read_dir(config_dir.join("logs"))
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .map(|log| log.matches(r#""event":"TURN_STOP""#).count())
        .sum::<usize>();
    assert_eq!(stops, 1);
}

#[test]
fn headless_empty_prompt_exits_2_and_bounded_stdin_rejects_oversized() {
    use std::process::{Command, Stdio};

    assert!(merge_stdin_prompt(None, true, "").is_err());
    assert!(merge_stdin_prompt(Some("  ".into()), false, "\n").is_err());

    let huge = [b'a'; 129];
    let err = tandrio::read_bounded_stdin(&huge[..], 128).unwrap_err();
    assert!(err.contains("exceeds maximum prompt size"), "{err}");

    let home = tempfile::tempdir().unwrap();
    let config_dir = home.path().join(".tandrio");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "api='chat_completions'\nmodel='m'\nbase_url='http://127.0.0.1:9/v1'\nauth='none'\nmodel_discovery=false\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_tandrio"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("TANDRIO_HOME", &config_dir)
        .stdin(Stdio::null())
        .arg("-p")
        .output()
        .expect("spawn tandrio -p");
    assert_eq!(
        out.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
async fn headless_turn_stop_distinguishes_missing_reason_from_transport_failure() {
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    for (terminal, reason, exit) in [
        ("data: [DONE]\n\n", Some("unknown"), 0),
        ("", Some("failure"), 1),
        ("data: [DONE]\n\n", None, 0),
    ] {
        server.reset().await;
        let chunk = serde_json::json!({"choices":[{"delta":{"content":"private-output"}}]});
        Mock::given(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(format!("data: {chunk}\n\n{terminal}"), "text/event-stream"),
            )
            .mount(&server)
            .await;
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".tandrio");
        std::fs::create_dir(&config).unwrap();
        if reason.is_none() {
            // Make the rolling log directory unavailable even as a privileged user.
            std::fs::write(config.join("logs"), b"blocked").unwrap();
        }
        std::fs::write(config.join("config.toml"), format!(
            "api='chat_completions'\nmodel='m'\nbase_url='{}'\napi_key='private-credential'\nmodel_discovery=false\n",
            server.uri()
        )).unwrap();
        let out = timeout(
            Duration::from_secs(30),
            tokio::process::Command::new(env!("CARGO_BIN_EXE_tandrio"))
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("HOME", home.path())
                .env("TANDRIO_HOME", &config)
                .current_dir(home.path())
                .stdin(std::process::Stdio::null())
                .args(["-p", "private-prompt"])
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(out.status.code(), Some(exit), "{out:?}");
        if exit == 0 {
            assert_eq!(out.stdout, b"private-output\n");
        }
        let Some(reason) = reason else {
            assert_eq!(std::fs::read(config.join("logs")).unwrap(), b"blocked");
            continue;
        };
        let path = std::fs::read_dir(config.join("logs"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let logs = std::fs::read_to_string(path).unwrap();
        let stops = logs
            .lines()
            .filter(|line| line.contains("TURN_STOP"))
            .collect::<Vec<_>>();
        assert_eq!(stops.len(), 1, "{logs}");
        assert!(!stops[0].contains("private-"));
        let stop: serde_json::Value = serde_json::from_str(stops[0]).unwrap();
        assert_eq!(stop["reason"], reason);
        assert_eq!(stop["needs_investigation"], true);
        assert_eq!(stop["level"], "WARN");
    }
}

#[tokio::test]
async fn headless_log_file_writes_redacted_traces_with_debug_level() {
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let chunk = serde_json::json!({
        "choices": [{
            "index": 0,
            "delta": { "content": "logged-ok" },
            "finish_reason": "stop"
        }]
    });
    Mock::given(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            "text/event-stream",
        ))
        .mount(&server)
        .await;

    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let config_dir = home.path().join(".tandrio");
    std::fs::create_dir_all(&config_dir).unwrap();
    let secret = "sk-secret-log-sentinel-444";
    std::fs::write(
        config_dir.join("config.toml"),
        format!(
            "api='chat_completions'\nmodel='m'\nbase_url='{}'\napi_key='{secret}'\nmodel_discovery=false\nbackground_task_auto_wake=true\nsupports_prompt_cache_key=true\nprompt_cache_key='{secret}'\n",
            server.uri()
        ),
    )
    .unwrap();

    let log_path = workspace.path().join("tandrio.log");
    let out = timeout(
        Duration::from_secs(30),
        tokio::process::Command::new(env!("CARGO_BIN_EXE_tandrio"))
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", home.path())
            .env("TANDRIO_HOME", &config_dir)
            .env("RUST_LOG", "tandrio::prompt_cache=debug")
            .current_dir(workspace.path())
            .stdin(std::process::Stdio::null())
            .args(["-p", "hi", "--log-file"])
            .arg(&log_path)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(out.stdout, b"logged-ok\n");
    // Check the actual -p assembly, including its override of explicit config.
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let request: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert!(request["messages"]
        .to_string()
        .contains("Completion will not wake this session"));
    assert!(!request["tools"].to_string().contains("detach"));
    assert!(!stderr.contains("tandrio::prompt_cache"), "{stderr}");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&log_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    assert!(!config_dir.join("logs").exists());
    let log_text = std::fs::read_to_string(&log_path).unwrap();
    assert!(log_text.lines().any(|line| {
        line.contains(" tandrio_trace INFO tandrio::prompt_cache ")
            && line.contains("kind=request_policy")
    }));
    let stops: Vec<_> = log_text
        .lines()
        .filter(|line| line.contains("TURN_STOP"))
        .collect();
    assert_eq!(stops.len(), 1);
    assert!(stops[0].contains("reason=normal"));
    assert!(stops[0].contains("needs_investigation=false"));
    assert!(!stops[0].contains("logged-ok"));
    assert!(!log_text.contains(secret), "{log_text}");
}

#[tokio::test]
async fn bg_contract_headless() {
    check_bound(Some(5), 5).await;
}
#[tokio::test]
async fn bg_p0_headless_bound() {
    check_bound(None, 100).await;
    check_bound(Some(6), 6).await;
    check_bound(Some(1), 1).await;
}
async fn check_bound(limit: Option<u32>, samples: usize) {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let mut scripts = vec![completed_with_calls(
        "",
        ["c", "d"]
            .map(|id| tool_call(id, "bash", r#"{"command":"sleep 60","block_until_ms":0}"#))
            .to_vec(),
    )];
    scripts.extend((1..samples).map(|_| completed_text("已修复")));
    let (sampler, probe) = scripted_handle(scripts);
    let handle = AgentHost::new_session_with_handles_and_max_turns(
        cwd,
        sampler,
        chat,
        Arc::new(HeadlessPermission::new(true)),
        tandrio::headless_session_wiring(test_wiring()),
        limit,
    );
    let tasks = handle.tasks().unwrap();
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let code = run_headless(
        handle,
        "test".into(),
        &mut stdout,
        &mut stderr,
        CancellationToken::new(),
    )
    .await;
    assert_eq!(code, 1);
    assert!(
        stdout.is_empty()
            && String::from_utf8_lossy(&stderr)
                .contains("Background task verification incomplete.")
    );
    let err = String::from_utf8_lossy(&stderr);
    assert!(
        err.contains("sleep 60") && err.contains("max_turns"),
        "{err}"
    );
    assert_eq!(probe.captured_requests().len(), samples);
    let records = tasks.record_snapshots();
    assert_eq!(records.len(), 2);
    for task in records {
        assert_eq!(
            err.lines()
                .filter(|line| line.contains("Unresolved")
                    && line.contains(&task.id)
                    && line.contains("Running"))
                .count(),
            1,
            "{err}"
        );
    }
}

#[tokio::test]
async fn bg_contract_headless_detached_running_and_finished() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (sampler, probe) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![
                tool_call(
                    "a",
                    "bash",
                    r#"{"command":"echo $$ > leader; touch ready; exec sleep 60","block_until_ms":0}"#,
                ),
                tool_call(
                    "b",
                    "bash",
                    r#"{"command":"while [ ! -f release ]; do sleep 0.02; done; exit 7","block_until_ms":0}"#,
                ),
            ],
        ),
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("answer", vec![]),
            }],
        },
    ]);
    let handle = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler,
        chat,
        Arc::new(HeadlessPermission::new(true)),
        tandrio::headless_session_wiring(test_wiring()),
    );
    let tasks = handle.tasks().unwrap();
    let finish = async {
        started.notified().await;
        tasks.restore_legacy_services_for_test(2);
        while !cwd.join("ready").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        std::fs::write(cwd.join("release"), "").unwrap();
        while !tasks
            .record_snapshots()
            .iter()
            .any(|t| t.termination == Some(tools::TerminationReason::Exited(7)))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        release.notify_one();
    };
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let run = run_headless(
        handle,
        "test".into(),
        &mut stdout,
        &mut stderr,
        CancellationToken::new(),
    );
    let (code, ()) = timeout(Duration::from_secs(10), async { tokio::join!(run, finish) })
        .await
        .unwrap();
    let err = String::from_utf8_lossy(&stderr);
    assert_eq!(code, 0, "{err}");
    assert_eq!(stdout, b"answer\n");
    assert!(
        err.contains("will stop when this session closes")
            && err.contains("finished but not yet observed")
            && err.contains("exit 7"),
        "{err}"
    );
    assert_eq!(probe.captured_requests().len(), 2);
    assert!(tasks.running_snapshots().is_empty());
    #[cfg(unix)]
    {
        let leader: i32 = std::fs::read_to_string(cwd.join("leader"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(leader > 1);
        // SAFETY: signal zero probes the recorded process group without sending a signal.
        let found = unsafe { libc::kill(-leader, 0) };
        let error = std::io::Error::last_os_error();
        assert_eq!(found, -1);
        assert_eq!(error.raw_os_error(), Some(libc::ESRCH));
    }
}
