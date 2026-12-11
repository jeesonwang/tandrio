use std::collections::HashMap;
use std::io::{self, Write};

use shell::{
    FollowUpRoute, RestoredQueueItem, SessionCommand, SessionEvent, SessionHandle, TurnOutcome,
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tools::{AgentStatus, TreeCleanupReport};
use uuid::Uuid;

pub async fn run_headless(
    handle: SessionHandle,
    prompt: String,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
    interrupt: CancellationToken,
) -> i32 {
    run_headless_with_event_observer(handle, prompt, stdout, stderr, interrupt, |_| {}).await
}

pub async fn run_headless_with_event_observer(
    handle: SessionHandle,
    prompt: String,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
    interrupt: CancellationToken,
    mut on_event: impl FnMut(&SessionEvent),
) -> i32 {
    let mut events = handle.subscribe().expect("subscribe once");
    let (reply_tx, mut reply_rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: Uuid::now_v7().to_string(),
        text: prompt,
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        respond_to: reply_tx,
    });

    let mut outcome = None;
    let mut latest_todo_generation = 0u64;
    let mut images_omitted_noted = false;
    let mut last_subagent_status: HashMap<String, AgentStatus> = HashMap::new();
    let mut saw_turn_end = false;
    let mut cancel_ack = None::<oneshot::Receiver<Vec<RestoredQueueItem>>>;
    let mut sent_cancel = false;
    while outcome.is_none() || !saw_turn_end || cancel_ack.is_some() {
        tokio::select! {
            _ = interrupt.cancelled(), if !sent_cancel => {
                let (tx, rx) = oneshot::channel();
                handle.send(SessionCommand::Cancel {
                    drop_queue: true,
                    quiet_drop: false,
                    respond_to: tx,
                });
                cancel_ack = Some(rx);
                sent_cancel = true;
            }
            _ack = async {
                match cancel_ack.as_mut() {
                    Some(rx) => rx.await.ok(),
                    None => None,
                }
            }, if cancel_ack.is_some() => {
                cancel_ack = None;
            }
            reply = &mut reply_rx, if outcome.is_none() => {
                outcome = Some(reply.unwrap_or_else(|_| TurnOutcome::Error {
                    message: "session actor dropped prompt reply".into(),
                }));
            }
            event = events.recv(), if !saw_turn_end => match event {
                Some(event) => {
                    on_event(&event);
                    if write_headless_event(
                        stderr,
                        &event,
                        &mut latest_todo_generation,
                        &mut images_omitted_noted,
                        &mut last_subagent_status,
                    )
                    .unwrap_or(false)
                    {
                        saw_turn_end = true;
                    }
                    events.finish_write();
                }
                None => saw_turn_end = true,
            }
        }
    }

    let outcome = outcome.expect("loop exits only with outcome");
    let code = match outcome {
        TurnOutcome::Completed { final_text } => {
            let _ = writeln!(stdout, "{final_text}");
            0
        }
        TurnOutcome::Empty => 0,
        TurnOutcome::PermissionDenied => {
            let _ = writeln!(stderr, "permission denied");
            1
        }
        TurnOutcome::Cancelled => {
            let _ = writeln!(stderr, "cancelled");
            1
        }
        TurnOutcome::StationarityEnded => {
            let _ = writeln!(stderr, "stopped after repeated identical tool calls");
            1
        }
        TurnOutcome::MaxTurnsReached { limit } => {
            let _ = writeln!(stderr, "max turns reached ({limit})");
            1
        }
        TurnOutcome::Error { message } => {
            let _ = writeln!(stderr, "{message}");
            1
        }
        TurnOutcome::Steered { .. } => {
            let _ = writeln!(
                stderr,
                "internal protocol error: steered outcome on turn end"
            );
            1
        }
        TurnOutcome::WaitingUser { message, .. } => {
            let _ = writeln!(stdout, "{message}");
            let _ = writeln!(stderr, "waiting for your reply");
            0
        }
        TurnOutcome::RejectedInteraction { message, .. } => {
            let _ = writeln!(stderr, "{message}");
            1
        }
    };

    let tree_result = handle.retire().await;

    // Drain any buffered events (including child transitions emitted during shutdown)
    // and sync with final agent snapshots without duplicating already-emitted status lines.
    while let Ok(event) = events.try_recv() {
        on_event(&event);
        let _ = write_headless_event(
            stderr,
            &event,
            &mut latest_todo_generation,
            &mut images_omitted_noted,
            &mut last_subagent_status,
        );
        events.finish_write();
    }
    if let Ok(rows) = handle.agent_snapshots().await {
        for row in rows {
            let _ = write_subagent_status(
                stderr,
                &mut last_subagent_status,
                &row.canonical_path,
                row.status,
            );
        }
    }
    drop(events);
    let mut exit_code = code;
    match &tree_result {
        Ok(report) => {
            if !report.is_clean() {
                write_tree_cleanup_diagnostics(stderr, report);
                if exit_code == 0 {
                    exit_code = 1;
                }
            }
        }
        Err(err) => {
            let _ = writeln!(stderr, "session shutdown failed: {err}");
            if exit_code == 0 {
                exit_code = 1;
            }
        }
    }
    exit_code
}

fn write_subagent_status(
    stderr: &mut impl Write,
    last_status: &mut HashMap<String, AgentStatus>,
    canonical_path: &str,
    status: AgentStatus,
) -> io::Result<()> {
    if canonical_path == "/root" {
        return Ok(());
    }
    if last_status.get(canonical_path) == Some(&status) {
        return Ok(());
    }
    last_status.insert(canonical_path.to_string(), status);
    writeln!(stderr, "subagent {canonical_path} {status:?}")
}

fn write_tree_cleanup_diagnostics(stderr: &mut impl Write, report: &TreeCleanupReport) {
    if !report.unconfirmed_agent_paths.is_empty() {
        let _ = writeln!(
            stderr,
            "subagent cleanup failed (unconfirmed): {}",
            report.unconfirmed_agent_paths.join(", ")
        );
    }
    if !report.cleanup_unconfirmed_task_ids.is_empty() {
        let _ = writeln!(
            stderr,
            "background task cleanup unconfirmed: {}",
            report.cleanup_unconfirmed_task_ids.join(", ")
        );
    }
    if !report.errors.is_empty() {
        if report.unconfirmed_agent_paths.is_empty() {
            let detail = report
                .errors
                .iter()
                .map(|(path, err)| format!("{path}: {err}"))
                .collect::<Vec<_>>()
                .join("; ");
            let _ = writeln!(stderr, "session shutdown failed: {detail}");
        } else {
            for (path, err) in &report.errors {
                let _ = writeln!(stderr, "subagent cleanup error ({path}): {err}");
            }
        }
    }
    if report.timed_out {
        let _ = writeln!(stderr, "session shutdown timed out");
    }
}

fn write_headless_event(
    stderr: &mut impl Write,
    event: &SessionEvent,
    latest_todo_generation: &mut u64,
    images_omitted_noted: &mut bool,
    last_subagent_status: &mut HashMap<String, AgentStatus>,
) -> io::Result<bool> {
    match event {
        SessionEvent::ToolStarted { name, summary, .. } => {
            writeln!(stderr, "{name}: {summary}")?;
        }
        SessionEvent::ToolFinished {
            name, ok, preview, ..
        } => {
            writeln!(stderr, "{name} {}", if *ok { "ok" } else { "failed" })?;
            if name == "todo_write" && !*ok {
                write_line(stderr, preview)?;
            }
        }
        SessionEvent::TodosUpdated {
            prompt_text,
            generation,
            ..
        } => {
            if *generation > *latest_todo_generation {
                *latest_todo_generation = *generation;
                write_line(stderr, prompt_text)?;
            }
        }
        SessionEvent::ToolOutputDelta { text, .. } | SessionEvent::ToolOutputBytes { text, .. } => {
            write!(stderr, "{text}")?;
            stderr.flush()?;
        }
        SessionEvent::Error { message } => {
            writeln!(stderr, "{message}")?;
        }
        SessionEvent::CommandsChanged { .. } => {}
        SessionEvent::Notice { text } => {
            writeln!(stderr, "{text}")?;
        }
        SessionEvent::PromptStarted { .. } => {
            *images_omitted_noted = false;
        }
        SessionEvent::ImagesOmitted => {
            if !*images_omitted_noted {
                *images_omitted_noted = true;
                writeln!(stderr, "images omitted for this model")?;
            }
        }
        SessionEvent::TurnEnded { .. } => return Ok(true),
        SessionEvent::SubagentUpdated { snapshot } => {
            write_subagent_status(
                stderr,
                last_subagent_status,
                &snapshot.canonical_path,
                snapshot.status,
            )?;
        }
        SessionEvent::TaskStarted { .. }
        | SessionEvent::TaskCompleted { .. }
        | SessionEvent::BackgroundWakeStarted { .. } => {}
        // SubagentTranscript stays in this arm. Do not print the inner text or agent id.
        _ => {}
    }
    Ok(false)
}

fn write_line(out: &mut impl Write, text: &str) -> io::Result<()> {
    write!(out, "{text}")?;
    if !text.ends_with('\n') {
        writeln!(out)?;
    }
    Ok(())
}

pub fn merge_stdin_prompt(
    cli_prompt: Option<String>,
    stdin_is_tty: bool,
    stdin: &str,
) -> Result<String, String> {
    if stdin_is_tty {
        return Ok(cli_prompt.unwrap_or_default());
    }
    if stdin.contains('\0') {
        return Err("refusing to merge binary stdin".into());
    }
    let cli = cli_prompt.unwrap_or_default();
    if stdin.is_empty() {
        Ok(cli)
    } else if cli.is_empty() {
        Ok(stdin.to_string())
    } else {
        Ok(format!("{cli}\n{stdin}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_prints_text_from_byte_output() {
        let mut out = Vec::new();
        let mut generation = 0;
        let mut images_omitted = false;
        let event = SessionEvent::ToolOutputBytes {
            call_id: "call".into(),
            name: "bash".into(),
            text: "hello�".into(),
            bytes: vec![b'h', b'e', b'l', b'l', b'o', 0xff],
        };
        let mut subagent_status = HashMap::new();
        write_headless_event(
            &mut out,
            &event,
            &mut generation,
            &mut images_omitted,
            &mut subagent_status,
        )
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "hello�");
    }

    #[test]
    fn todo_write_headless_prints_prompt_and_failure_body() {
        let mut out = Vec::new();
        let mut generation = 0;
        let mut noted = false;
        let mut subagent_status = HashMap::new();
        write_headless_event(
            &mut out,
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "todo_write".into(),
                summary: "todos".into(),
                display: None,
            },
            &mut generation,
            &mut noted,
            &mut subagent_status,
        )
        .unwrap();
        write_headless_event(
            &mut out,
            &SessionEvent::TodosUpdated {
                items: Vec::new(),
                prompt_text: "No tasks currently tracked.".into(),
                generation: 1,
            },
            &mut generation,
            &mut noted,
            &mut subagent_status,
        )
        .unwrap();
        write_headless_event(
            &mut out,
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "todo_write".into(),
                ok: true,
                outcome: protocol::InvocationOutcome::Succeeded,
                summary: "todos".into(),
                preview: "No tasks currently tracked.".into(),
                preview_truncated: false,
                display: None,
            },
            &mut generation,
            &mut noted,
            &mut subagent_status,
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "todo_write: todos\nNo tasks currently tracked.\ntodo_write ok\n"
        );

        let mut failed = Vec::new();
        let mut failed_generation = 0;
        write_headless_event(
            &mut failed,
            &SessionEvent::ToolFinished {
                call_id: "c2".into(),
                name: "todo_write".into(),
                ok: false,
                outcome: protocol::InvocationOutcome::Failed,
                summary: "bad".into(),
                preview:
                    "Duplicate todo ID in request: \"b\". Each todo item must have a unique ID."
                        .into(),
                preview_truncated: false,
                display: None,
            },
            &mut failed_generation,
            &mut noted,
            &mut subagent_status,
        )
        .unwrap();
        let text = String::from_utf8(failed).unwrap();
        assert!(text.starts_with("todo_write failed\nDuplicate todo ID"));
        assert!(text.ends_with('\n'));
    }

    #[test]
    fn headless_skips_an_older_todo_snapshot() {
        let mut out = Vec::new();
        let mut generation = 0;
        let mut noted = false;
        let mut subagent_status = HashMap::new();
        write_headless_event(
            &mut out,
            &SessionEvent::TodosUpdated {
                items: Vec::new(),
                prompt_text: "- [pending] b: new\n".into(),
                generation: 2,
            },
            &mut generation,
            &mut noted,
            &mut subagent_status,
        )
        .unwrap();
        write_headless_event(
            &mut out,
            &SessionEvent::TodosUpdated {
                items: Vec::new(),
                prompt_text: "- [pending] a: old\n".into(),
                generation: 1,
            },
            &mut generation,
            &mut noted,
            &mut subagent_status,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("- [pending] b: new\n"));
        assert!(!text.contains("old"));
    }

    #[test]
    fn headless_subagent_updated_deduplicates_identical_status_and_skips_root() {
        let mut out = Vec::new();
        let mut generation = 0;
        let mut noted = false;
        let mut last_status = HashMap::new();

        let make_snap = |path: &str, status: AgentStatus| tools::AgentSnapshot {
            root_session_id: "root-1".into(),
            session_id: format!("sid-{path}"),
            parent_session_id: "root-1".into(),
            canonical_path: path.to_string(),
            task_name: path.rsplit('/').next().unwrap_or("root").to_string(),
            role_name: "default".into(),
            status,
            resident: true,
            resumable: true,
            last_turn_id: None,
            active_turn_id: None,
            message: None,
            result_truncated: false,
            session_path: None,
            reload_failure: None,
            task_line: None,
            activity_name: None,
            activity_summary: None,
            segment_started_at: None,
        };

        for snap in [
            make_snap("/root", AgentStatus::Running),
            make_snap("/root/build", AgentStatus::Running),
            make_snap("/root/build", AgentStatus::Running),
            make_snap("/root/build", AgentStatus::Completed),
        ] {
            write_headless_event(
                &mut out,
                &SessionEvent::SubagentUpdated { snapshot: snap },
                &mut generation,
                &mut noted,
                &mut last_status,
            )
            .unwrap();
        }
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "subagent /root/build Running\nsubagent /root/build Completed\n"
        );
    }

    #[test]
    fn write_tree_cleanup_diagnostics_prints_paths_tasks_errors_and_timeout() {
        let mut stderr = Vec::new();
        let report = TreeCleanupReport {
            unconfirmed_agent_paths: vec!["/root/build/recovery".into(), "/root".into()],
            cleanup_unconfirmed_task_ids: vec!["bg-9".into()],
            timed_out: true,
            errors: vec![("/root/build/recovery".into(), "stop failed".into())],
        };
        write_tree_cleanup_diagnostics(&mut stderr, &report);
        let text = String::from_utf8(stderr).unwrap();
        assert!(text.contains("/root/build/recovery"), "{text}");
        assert!(text.contains("/root"), "{text}");
        assert!(text.contains("bg-9"), "{text}");
        assert!(text.contains("stop failed"), "{text}");
        assert!(text.contains("timed out"), "{text}");
    }

    fn assert_no_rail(label: &str, text: &str) {
        assert!(
            !text.contains("Changes "),
            "{label} must not print rail text: {text}"
        );
        assert!(
            !text.contains("Subagents"),
            "{label} must not print rail text: {text}"
        );
        for line in text.lines() {
            assert_ne!(line, "Running", "{label} must not print rail text: {text}");
            assert!(
                !line.starts_with("Run "),
                "{label} must not print rail text: {text}"
            );
        }
    }

    fn scripted_call(id: &str, name: &str, arguments: &str) -> sampler::ScriptedResponse {
        sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant(
                "",
                vec![protocol::ToolCall {
                    id: id.into(),
                    name: name.into(),
                    arguments: arguments.into(),
                }],
            ),
        }])
    }

    fn scripted_text(text: &str) -> sampler::ScriptedResponse {
        sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant(
                text,
                Vec::<protocol::ToolCall>::new(),
            ),
        }])
    }

    fn test_wiring() -> shell::SessionWiring {
        shell::SessionWiring::new(protocol::ProviderScope::new(
            protocol::ApiBackend::ChatCompletions,
            "test",
            "test",
        ))
    }

    fn test_sampler_config() -> sampler::SamplerConfig {
        sampler::SamplerConfig {
            base_url: "https://example.invalid/v1".into(),
            api_key: None,
            model: "test".into(),
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: Vec::new(),
            header_values: Default::default(),
            query_params: Vec::new(),
            context_window: 8_192,
            context_window_overridden: true,
            max_completion_tokens: 128,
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
            accepts_images: false,
            generation: 0,
            provider_scope: protocol::ProviderScope::new(
                protocol::ApiBackend::ChatCompletions,
                "test",
                "test",
            ),
        }
    }

    fn write_and_background_scripts() -> Vec<sampler::ScriptedResponse> {
        let write = serde_json::json!({
            "path": "note.txt",
            "content": "one\ntwo\n",
        })
        .to_string();
        let bash = serde_json::json!({
            "command": "sleep 30",
            "block_until_ms": 0,
        })
        .to_string();
        vec![
            scripted_call("c1", "write_file", &write),
            scripted_call("c2", "bash", &bash),
            scripted_text("wrote"),
        ]
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn headless_retries_root_shutdown_failure_and_timeout_before_releasing_history() {
        use std::sync::Arc;
        use std::time::Duration;
        use tokio::sync::Notify;

        for timed_out in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("headless.jsonl");
            let chat = chat::ChatStateHandle::spawn(path.clone(), "sys".into())
                .await
                .unwrap();
            let (sampler, _) = sampler::scripted_handle(vec![scripted_text("done")]);
            let handle = shell::AgentHost::new_session_with_handles(
                dir.path().to_path_buf(),
                sampler,
                chat,
                Arc::new(crate::HeadlessPermission::new(true)),
                test_wiring().with_subagents(false),
            );
            handle.set_receipt_timeout_for_test(Duration::from_millis(80));
            let _retained_history = handle.fork_handle().unwrap();
            let clear_failure = handle.shutdown_test_hold_clearer();
            let release = Arc::new(Notify::new());
            if !timed_out {
                release.notify_one();
            }
            handle.set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
                started: Arc::new(Notify::new()),
                release: release.clone(),
                fail_with: (!timed_out).then(|| "injected headless shutdown failure".into()),
            }));
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();

            let code = tokio::time::timeout(
                Duration::from_secs(2),
                run_headless(
                    handle,
                    "go".into(),
                    &mut stdout,
                    &mut stderr,
                    CancellationToken::new(),
                ),
            )
            .await
            .expect("headless cleanup must have a bounded wait");
            assert_eq!(code, 1);
            assert!(!stderr.is_empty());
            assert!(matches!(
                chat::SessionWriteLease::acquire(&path),
                Err(chat::ChatError::WriterActive)
            ));
            if timed_out {
                release.notify_one();
            } else {
                clear_failure();
            }
            tokio::time::timeout(Duration::from_secs(3), async {
                while chat::SessionWriteLease::acquire(&path).is_err() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("headless cleanup must release the writer after root confirmation");
            assert!(std::fs::read_to_string(path).unwrap().contains("done"));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn headless_retries_history_close_failure() {
        use std::sync::Arc;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("headless-close.jsonl");
        let chat = chat::ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let (sampler, _) = sampler::scripted_handle(vec![scripted_text("done")]);
        let handle = shell::AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            sampler,
            chat,
            Arc::new(crate::HeadlessPermission::new(true)),
            test_wiring(),
        );
        let _retained_history = handle.fork_handle().unwrap();
        chat::persist_fault::fail_history_close_with_message_for(
            path.clone(),
            "injected close failure",
        );
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = run_headless(
            handle,
            "go".into(),
            &mut stdout,
            &mut stderr,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(code, 1);
        assert!(String::from_utf8(stderr)
            .unwrap()
            .contains("injected close failure"));
        tokio::time::timeout(Duration::from_secs(3), async {
            while chat::SessionWriteLease::acquire(&path).is_err() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("history flush and close should be retried after headless returns");
    }

    async fn ready_confirmed_write(handle: &shell::SessionHandle) {
        let start = tokio::time::Instant::now();
        loop {
            let snap = handle.changes();
            let confirmed = snap.availability == tools::ChangesAvailability::Ready
                && snap.durable
                && snap.files.len() == 1
                && snap.files.iter().any(|file| {
                    file.path == "note.txt"
                        && file.status == tools::FileChangeStatus::Added
                        && file.additions == Some(2)
                });
            if confirmed {
                assert_eq!(snap.parent_session_id, "parent");
                return;
            }
            if start.elapsed() > std::time::Duration::from_secs(5) {
                panic!("resumed parent ledger is missing the confirmed write: {snap:?}");
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn headless_write_and_background_omits_rail_text() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let session_path = cwd.join("parent.jsonl");
        let chat = chat::ChatStateHandle::spawn(session_path.clone(), "sys".into())
            .await
            .unwrap();
        let (sampler, _) = sampler::scripted_handle(write_and_background_scripts());
        let handle = shell::AgentHost::new_session_with_handles(
            cwd.clone(),
            sampler,
            chat,
            std::sync::Arc::new(crate::HeadlessPermission::new(true)),
            test_wiring(),
        );
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let started = tokio::time::Instant::now();
        let code = run_headless(
            handle,
            "go".into(),
            &mut stdout,
            &mut stderr,
            tokio_util::sync::CancellationToken::new(),
        )
        .await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "headless waited on the background command"
        );
        assert_eq!(code, 0);
        let out = String::from_utf8(stdout).unwrap();
        let err = String::from_utf8(stderr).unwrap();
        assert_eq!(out, "wrote\n");
        assert_no_rail("stdout", &out);
        assert_no_rail("stderr", &err);
        assert!(cwd.join("note.txt").is_file());

        let resumed = shell::AgentHost::new_session_with_max_turns(
            cwd,
            test_sampler_config(),
            std::sync::Arc::new(crate::HeadlessPermission::new(true)),
            Some(session_path),
            None,
            test_wiring(),
        )
        .await
        .expect("resume same parent");
        ready_confirmed_write(&resumed).await;
        resumed.shutdown().await.unwrap();
    }

    struct IdlePollView {
        inner: crate::tui::NullView,
        ticks: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        poll_checks: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        poll_requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        saw_running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl crate::session_ui::TerminalEvents for IdlePollView {}

    impl crate::tui::SessionView for IdlePollView {
        fn echo_user(&mut self, text: &str) {
            self.inner.echo_user(text);
        }

        fn begin_turn(&mut self) {
            self.inner.begin_turn();
        }

        fn apply_event(&mut self, event: &SessionEvent) {
            let rendered = format!("{event:?}");
            assert!(
                !rendered.contains("Changes "),
                "headless view must not carry rail text: {rendered}"
            );
            self.inner.apply_event(event);
        }

        fn system(&mut self, text: &str, kind: crate::tui::SystemKind) {
            self.inner.system(text, kind);
        }

        fn set_permission_ask(&mut self, ask: Option<(&str, &str)>) {
            self.inner.set_permission_ask(ask);
        }

        fn set_permission_preview(&mut self, name: &str, preview: &tools::PermissionPreview) {
            self.inner.set_permission_preview(name, preview);
        }

        fn set_permission_card(&mut self, card: Option<&crate::ui::PermissionCardSnapshot>) {
            self.inner.set_permission_card(card);
        }

        fn set_permission_guidance(&mut self, prompt_id: uuid::Uuid, active: bool) {
            self.inner.set_permission_guidance(prompt_id, active);
        }

        fn permission_resolved(&mut self, allowed: bool) {
            self.inner.permission_resolved(allowed);
        }

        fn set_permission_mode(&mut self, bypass: bool, accept_edits: bool, auto_approve: bool) {
            self.inner
                .set_permission_mode(bypass, accept_edits, auto_approve);
        }

        fn bind_permission_session(
            &mut self,
            session_id: &str,
            workspace: Option<&protocol::WorkspaceIdentity>,
        ) {
            self.inner.bind_permission_session(session_id, workspace);
        }

        fn permission_view_session_id(&self) -> Option<String> {
            self.inner.permission_view_session_id()
        }

        fn set_cancelling(&mut self) {
            self.inner.set_cancelling();
        }

        fn clear_cancelling(&mut self) {
            self.inner.clear_cancelling();
        }

        fn set_queue(&mut self, queue: &crate::ui::PromptQueueView) {
            self.inner.set_queue(queue);
        }

        fn set_model(&mut self, model: &str) {
            self.inner.set_model(model);
        }

        fn set_header(&mut self, branch: Option<&str>, cwd: &std::path::Path) {
            self.inner.set_header(branch, cwd);
        }

        fn set_context_window(&mut self, window: u64) {
            self.inner.set_context_window(window);
        }

        fn replace_items(&mut self, items: &[protocol::ConversationItem]) {
            self.inner.replace_items(items);
        }

        fn set_running_tasks(&mut self, tasks: &[tools::RunningTaskSnapshot]) {
            if !tasks.is_empty() {
                self.saw_running
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            self.inner.set_running_tasks(tasks);
        }

        fn needs_running_task_poll(&self) -> bool {
            let needed = self.inner.needs_running_task_poll();
            if self.saw_running.load(std::sync::atomic::Ordering::SeqCst) {
                self.poll_checks
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if needed {
                    self.poll_requests
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }
            needed
        }

        fn needs_frame(&self) -> bool {
            self.inner.needs_frame()
        }

        fn frame_interval(&self) -> std::time::Duration {
            std::time::Duration::from_millis(20)
        }

        fn reset_usage(&mut self) {
            self.inner.reset_usage();
        }

        fn tick(&mut self, now: std::time::Instant) {
            self.ticks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.tick(now);
        }

        fn input_is_empty(&self) -> bool {
            self.inner.input_is_empty()
        }

        fn clear_input(&mut self) {
            self.inner.clear_input();
        }

        fn set_input(&mut self, text: &str) {
            self.inner.set_input(text);
        }

        fn set_ui_operation(&mut self, operation: Option<crate::ui::UiOperation>) {
            self.inner.set_ui_operation(operation);
        }

        fn set_session_replace_pending(&mut self, pending: bool) {
            self.inner.set_session_replace_pending(pending);
        }

        fn toast(
            &mut self,
            text: &str,
            duration: std::time::Duration,
            kind: crate::tui::ToastKind,
        ) {
            self.inner.toast(text, duration, kind);
        }
    }

    fn hanging_factory() -> crate::session_ui::SessionFactory {
        std::sync::Arc::new(|_| Box::pin(async { std::future::pending().await }))
    }

    #[tokio::test]
    async fn headless_background_does_not_start_running_task_poll() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let chat = chat::ChatStateHandle::spawn(cwd.join("parent.jsonl"), "sys".into())
            .await
            .unwrap();
        let (sampler, _) = sampler::scripted_handle(write_and_background_scripts());
        let handle = shell::AgentHost::new_session_with_handles(
            cwd.clone(),
            sampler,
            chat,
            std::sync::Arc::new(crate::HeadlessPermission::new(true)),
            test_wiring(),
        );
        let events = handle.subscribe().unwrap();
        let (permission, asks_rx) = crate::permission_ui::InteractivePermission::pair();
        permission.set_bypass(true);
        let (input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel();
        let ticks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let poll_checks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let poll_requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let saw_running = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut view = IdlePollView {
            inner: crate::tui::NullView::default(),
            ticks: ticks.clone(),
            poll_checks: poll_checks.clone(),
            poll_requests: poll_requests.clone(),
            saw_running: saw_running.clone(),
        };
        let factory = hanging_factory();
        let ui = tokio::spawn(async move {
            crate::session_ui::run_session_loop_with_factory(
                handle,
                events,
                permission,
                asks_rx,
                input_rx,
                None,
                Some("go".into()),
                test_sampler_config(),
                test_wiring(),
                factory,
                &mut view,
            )
            .await
        });

        let started = tokio::time::Instant::now();
        while !saw_running.load(std::sync::atomic::Ordering::SeqCst) {
            if started.elapsed() > std::time::Duration::from_secs(5) {
                panic!("background command was not published to the headless view");
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        assert!(
            poll_checks.load(std::sync::atomic::Ordering::SeqCst) > 0,
            "the session loop never asked whether to poll running tasks"
        );
        assert_eq!(
            poll_requests.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "headless needs_running_task_poll became true"
        );
        assert_eq!(
            ticks.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "headless started a running-task poll"
        );
        assert!(cwd.join("note.txt").is_file());

        input_tx
            .send(crate::ui::InputEvent::Line("/exit".into()))
            .unwrap();
        let code = tokio::time::timeout(std::time::Duration::from_secs(5), ui)
            .await
            .expect("headless loop should exit")
            .expect("headless loop task");
        assert_eq!(code, 0);
        assert_eq!(poll_requests.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(ticks.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}
