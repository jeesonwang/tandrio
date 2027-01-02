use std::collections::HashMap;
use std::io::{self, Read, Write};

use shell::{
    FollowUpRoute, RestoredQueueItem, SessionCommand, SessionEvent, SessionHandle, TurnOutcome,
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tools::{AgentStatus, TreeCleanupReport};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadlessExit {
    Code(i32),
    BrokenPipe,
}

impl HeadlessExit {
    pub fn into_exit_code(self) -> i32 {
        match self {
            Self::Code(code) => code,
            Self::BrokenPipe => 1,
        }
    }
}

pub async fn run_headless(
    handle: SessionHandle,
    prompt: String,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
    interrupt: CancellationToken,
) -> i32 {
    run_headless_exit(handle, prompt, stdout, stderr, interrupt)
        .await
        .into_exit_code()
}

pub async fn run_headless_exit(
    handle: SessionHandle,
    prompt: String,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
    interrupt: CancellationToken,
) -> HeadlessExit {
    run_headless_with_event_observer_exit(handle, prompt, stdout, stderr, interrupt, |_| {}).await
}

pub async fn run_headless_with_event_observer(
    handle: SessionHandle,
    prompt: String,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
    interrupt: CancellationToken,
    on_event: impl FnMut(&SessionEvent),
) -> i32 {
    run_headless_with_event_observer_exit(handle, prompt, stdout, stderr, interrupt, on_event)
        .await
        .into_exit_code()
}

pub async fn run_headless_with_event_observer_exit(
    handle: SessionHandle,
    prompt: String,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
    interrupt: CancellationToken,
    mut on_event: impl FnMut(&SessionEvent),
) -> HeadlessExit {
    let Ok(mut events) = handle.subscribe() else {
        let _ = writeln!(stderr, "session event stream unavailable");
        if let Err(error) = handle.retire().await {
            let _ = writeln!(stderr, "session shutdown failed: {error}");
        }
        return HeadlessExit::Code(1);
    };
    let prompt_id = Uuid::now_v7().to_string();
    let receipt = handle.subscribe_turn_report(&prompt_id);
    let mut terminal_error = None;
    let (reply_tx, mut reply_rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: prompt_id.clone(),
        text: prompt,
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        respond_to: reply_tx,
    });

    let mut outcome = None;
    let mut latest_todo_generation = 0u64;
    let mut images_omitted_noted = false;
    let mut last_subagent_status: HashMap<String, AgentStatus> = HashMap::new();
    let mut saw_terminal = false;
    // No sampling timeout. Start one fixed deadline when the first terminal
    // signal arrives (or cancellation is requested), never on progress events.
    let mut deadline = None;
    let mut cancel_ack = None::<oneshot::Receiver<Vec<RestoredQueueItem>>>;
    let mut sent_cancel = false;
    let mut present = |event: &SessionEvent| {
        on_event(event);
        let _ = write_headless_event(
            stderr,
            event,
            &mut latest_todo_generation,
            &mut images_omitted_noted,
            &mut last_subagent_status,
        );
        matches!(event,
            SessionEvent::TurnEnded { prompt_id: id, .. }
            | SessionEvent::PromptCompletedBeforeStart { prompt_id: id, .. }
            if id == &prompt_id
        )
    };
    while outcome.is_none() || !saw_terminal || cancel_ack.is_some() {
        if outcome.is_some() || saw_terminal || sent_cancel {
            deadline.get_or_insert_with(|| tokio::time::Instant::now() + handle.receipt_timeout());
        }
        tokio::select! {
            // Check the one-shot replies before an already expired timer.
            biased;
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
                if reply.is_err() { saw_terminal = true; }
                outcome = Some(reply.unwrap_or_else(|_| TurnOutcome::Error {
                    message: "session actor dropped prompt reply. Reopen the session and check the last response before retrying.".into(),
                }));
            }
            _ = async { tokio::time::sleep_until(deadline.unwrap()).await }, if deadline.is_some() => {
                // Slow stderr or observers can leave a published completion
                // behind progress events. Never chase newly arriving events.
                if !saw_terminal && outcome.is_some() && cancel_ack.is_none() {
                    for _ in 0..events.queued_len() {
                        let Ok(event) = events.try_recv() else { break };
                        saw_terminal = present(&event);
                        events.finish_write();
                        if saw_terminal { break; }
                    }
                }
                if !saw_terminal || outcome.is_none() || cancel_ack.is_some() {
                    terminal_error = Some("timed out waiting for prompt completion");
                }
                break;
            }
            event = events.recv(), if !saw_terminal => match event {
                Some(event) => {
                    saw_terminal = present(&event);
                    events.finish_write();
                }
                None => {
                    terminal_error = Some("session event stream closed before turn end");
                    saw_terminal = true;
                }
            }
        }
    }

    let mut outcome = outcome.unwrap_or_else(|| TurnOutcome::Error {
        message: "session actor did not return a prompt reply".into(),
    });
    let deadline =
        deadline.unwrap_or_else(|| tokio::time::Instant::now() + handle.receipt_timeout());
    let report = tokio::time::timeout_at(deadline, handle.receive_turn_report(receipt))
        .await
        .unwrap_or_else(|_| Err("timed out waiting for turn report".into()));
    let receipt_error = match report {
        Ok(report) => {
            if let Some(report) = report {
                for line in report.display_lines(true) {
                    let _ = writeln!(stderr, "{line}");
                }
            }
            terminal_error.map(str::to_owned)
        }
        Err(error) => Some(match terminal_error {
            Some(reason) => format!("{reason}. {error}"),
            None => error,
        }),
    };
    if let Some(message) = receipt_error {
        if matches!(
            outcome,
            TurnOutcome::Completed { .. } | TurnOutcome::Empty | TurnOutcome::WaitingUser { .. }
        ) {
            outcome = TurnOutcome::Error { message };
        } else {
            let _ = writeln!(stderr, "{message}");
        }
    }
    let pending_exit = match outcome {
        TurnOutcome::Completed { final_text } => write_headless_stdout(stdout, stderr, &final_text),
        TurnOutcome::Empty => HeadlessExit::Code(0),
        TurnOutcome::PermissionDenied => {
            let _ = writeln!(stderr, "permission denied. Review the requested action and your permission rules before retrying.");
            HeadlessExit::Code(1)
        }
        TurnOutcome::Cancelled => {
            let _ = writeln!(stderr, "cancelled");
            HeadlessExit::Code(1)
        }
        TurnOutcome::StationarityEnded => {
            let _ = writeln!(stderr, "stopped after repeated identical tool calls. Try a narrower prompt or specify a different approach.");
            HeadlessExit::Code(1)
        }
        TurnOutcome::MaxTurnsReached { limit } => {
            let _ = writeln!(
                stderr,
                "max turns reached ({limit}). Split the task or increase --max-turns."
            );
            HeadlessExit::Code(1)
        }
        TurnOutcome::Error { message } => {
            let _ = writeln!(stderr, "{message}");
            HeadlessExit::Code(1)
        }
        TurnOutcome::Steered { .. } => {
            let _ = writeln!(
                stderr,
                "internal protocol error: steered outcome on turn end. Restart the session and check the last response."
            );
            HeadlessExit::Code(1)
        }
        TurnOutcome::WaitingUser { message, .. } => {
            let exit = write_headless_stdout(stdout, stderr, &message);
            if exit == HeadlessExit::Code(0) {
                let _ = writeln!(stderr, "waiting for your reply");
            }
            exit
        }
        TurnOutcome::RejectedInteraction { message, .. } => {
            let _ = writeln!(stderr, "{message}");
            HeadlessExit::Code(1)
        }
    };

    // Snapshot unfinished work before retirement stops turns and drops queued
    // follow-ups. A child finishing between this check and retire() does not
    // change the exit code. Successful cleanup alone cannot prove completion.
    let pending_exit = if pending_exit == HeadlessExit::Code(0)
        && handle
            .agent_control()
            .is_some_and(|control| control.has_open_agents())
    {
        let _ = writeln!(stderr, "There was unfinished subagent work when headless shutdown began. Wait for all required results or use an interactive session.");
        HeadlessExit::Code(1)
    } else {
        pending_exit
    };
    let tree_result = handle.retire().await;

    // Drain any buffered events (including child transitions emitted during shutdown)
    // and sync with final agent snapshots without duplicating already-emitted status lines.
    for _ in 0..events.queued_len() {
        let Ok(event) = events.try_recv() else { break };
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
    let mut exit = pending_exit;
    match &tree_result {
        Ok(report) => {
            if !report.is_clean() {
                write_tree_cleanup_diagnostics(stderr, report);
                if exit == HeadlessExit::Code(0) {
                    exit = HeadlessExit::Code(1);
                }
            }
        }
        Err(err) => {
            let _ = writeln!(
                stderr,
                "session shutdown failed: {err}. Check the saved session before resuming."
            );
            if exit == HeadlessExit::Code(0) {
                exit = HeadlessExit::Code(1);
            }
        }
    }
    exit
}

fn write_headless_stdout(
    stdout: &mut impl Write,
    stderr: &mut impl Write,
    text: &str,
) -> HeadlessExit {
    if let Err(err) = writeln!(stdout, "{text}").and_then(|()| stdout.flush()) {
        if err.kind() == io::ErrorKind::BrokenPipe {
            return HeadlessExit::BrokenPipe;
        }
        let _ = writeln!(
            stderr,
            "failed to write stdout: {err}. Check the output destination and available space."
        );
        return HeadlessExit::Code(1);
    }
    HeadlessExit::Code(0)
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
            let _ = writeln!(
                stderr,
                "session shutdown failed: {detail}. Check the saved session before resuming."
            );
        } else {
            for (path, err) in &report.errors {
                let _ = writeln!(stderr, "subagent cleanup error ({path}): {err}");
            }
        }
    }
    if report.timed_out {
        let _ = writeln!(stderr, "session shutdown timed out. Check for running background tasks before restarting Tandrio.");
    }
}

fn write_headless_event(
    stderr: &mut impl Write,
    event: &SessionEvent,
    latest_todo_generation: &mut u64,
    images_omitted_noted: &mut bool,
    last_subagent_status: &mut HashMap<String, AgentStatus>,
) -> io::Result<()> {
    match event {
        SessionEvent::ToolStarted { name, .. } if name == "wait_agent" => {
            writeln!(stderr, "wait_agent waiting")?;
        }
        SessionEvent::ToolStarted { name, summary, .. } => {
            writeln!(stderr, "{name}: {summary}")?;
        }
        SessionEvent::ToolFinished {
            name,
            ok: true,
            preview,
            ..
        } if name == "wait_agent" => {
            // Never copy child messages or raw tool output to the progress stream.
            let progress = match serde_json::from_str::<tools::AgentWaitResult>(preview) {
                Ok(wait) if wait.timed_out => "timed out",
                Ok(wait) if wait.message.contains("Wait interrupted by new input.") => {
                    "interrupted"
                }
                Ok(_) => "activity",
                Err(_) => "finished",
            };
            writeln!(stderr, "wait_agent {progress}")?;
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
        SessionEvent::Retrying {
            attempt,
            max_retries,
            delay,
            reason,
            ..
        } => {
            writeln!(
                stderr,
                "{}",
                reason.format_retry_line(*attempt, *max_retries, *delay)
            )?;
        }
        SessionEvent::RetryAttemptStarted { .. } => {}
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
        SessionEvent::TurnEnded { .. } => {}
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
    Ok(())
}

fn write_line(out: &mut impl Write, text: &str) -> io::Result<()> {
    write!(out, "{text}")?;
    if !text.ends_with('\n') {
        writeln!(out)?;
    }
    Ok(())
}

pub const MAX_STDIN_PROMPT_BYTES: usize = 8 * 1024 * 1024;

pub fn read_bounded_stdin(mut reader: impl Read, max_bytes: usize) -> Result<String, String> {
    let limit = max_bytes.saturating_add(1);
    let mut buf = Vec::new();
    reader
        .by_ref()
        .take(limit as u64)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() > max_bytes {
        return Err(format!(
            "piped stdin exceeds maximum prompt size ({max_bytes} bytes). Split the input into smaller prompts."
        ));
    }
    String::from_utf8(buf).map_err(|_| {
        "refusing to merge binary stdin. Pipe UTF-8 text without NUL bytes.".to_string()
    })
}

pub fn merge_stdin_prompt(
    cli_prompt: Option<String>,
    stdin_is_tty: bool,
    stdin: &str,
) -> Result<String, String> {
    let merged = if stdin_is_tty {
        cli_prompt.unwrap_or_default()
    } else {
        if stdin.contains('\0') {
            return Err(
                "refusing to merge binary stdin. Pipe UTF-8 text without NUL bytes.".into(),
            );
        }
        let cli = cli_prompt.unwrap_or_default();
        if stdin.is_empty() {
            cli
        } else if cli.is_empty() {
            stdin.to_string()
        } else {
            format!("{cli}\n{stdin}")
        }
    };
    if merged.trim().is_empty() {
        return Err("print mode (-p) requires a non-empty prompt or stdin. Pass a prompt after -p or pipe in text.".into());
    }
    Ok(merged)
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
    fn wait_agent_progress_distinguishes_timeout_from_activity_without_disclosing_messages() {
        let mut output = Vec::new();
        for timed_out in [true, false] {
            let preview = serde_json::json!({"timed_out":timed_out,"message":"private text"});
            write_headless_event(
                &mut output,
                &SessionEvent::ToolFinished {
                    call_id: "wait".into(),
                    name: "wait_agent".into(),
                    ok: true,
                    outcome: protocol::InvocationOutcome::Succeeded,
                    summary: String::new(),
                    preview: preview.to_string(),
                    preview_truncated: false,
                    display: None,
                },
                &mut 0,
                &mut false,
                &mut HashMap::new(),
            )
            .unwrap();
        }
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("wait_agent timed out"), "{text}");
        assert!(text.contains("wait_agent activity"), "{text}");
        assert!(!text.contains("private"));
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
            segment_elapsed_ms: None,
            waiting_for_approval: false,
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
        assert!(
            text.contains("timed out. Check for running background tasks"),
            "{text}"
        );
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

    #[tokio::test]
    async fn bg_contract_headless_before_start_rejection_returns_and_retires() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let chat = chat::ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let (sampler, probe) = sampler::scripted_handle(vec![]);
        let wiring = test_wiring()
            .with_subagents(false)
            .with_disabled_providers(|visit| {
                visit(
                    &["", "test", "primary", "default", "scripted"]
                        .map(String::from)
                        .into_iter()
                        .collect(),
                )
            });
        let handle = shell::AgentHost::new_session_with_handles(
            dir.path().into(),
            sampler,
            chat,
            std::sync::Arc::new(crate::HeadlessPermission::new(true)),
            crate::headless_session_wiring(wiring),
        );
        let mut rejected = 0;
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            run_headless_with_event_observer(
                handle,
                "test".into(),
                &mut out,
                &mut err,
                CancellationToken::new(),
                |event| {
                    if matches!(event, SessionEvent::PromptCompletedBeforeStart { .. }) {
                        rejected += 1;
                    }
                },
            ),
        )
        .await
        .expect("a rejected prompt never emits TurnEnded");
        assert_eq!((code, rejected), (1, 1));
        assert!(out.is_empty() && probe.captured_requests().is_empty());
        let err = String::from_utf8(err).unwrap();
        assert!(
            err.contains("provider is disabled") && !err.contains("timed out"),
            "{err}"
        );
        assert!(chat::SessionWriteLease::acquire(&path).is_ok());
    }

    #[tokio::test]
    async fn bg_contract_headless_missing_terminal_is_bounded_and_never_succeeds() {
        use std::time::Duration;
        for error in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (events, rx) = shell::session_event_channel();
            let (cmd, mut commands) = tokio::sync::mpsc::unbounded_channel();
            let handle = SessionHandle::from_parts(
                cmd,
                rx,
                "s".into(),
                dir.path().into(),
                dir.path().join("s.jsonl"),
                std::sync::Arc::new(crate::HeadlessPermission::new(true)),
            )
            .with_receipt_timeout(Duration::from_millis(80));
            let reply = async {
                let Some(SessionCommand::Prompt { respond_to, .. }) = commands.recv().await else {
                    panic!()
                };
                let outcome = if error {
                    TurnOutcome::Error {
                        message: "admission denied".into(),
                    }
                } else {
                    TurnOutcome::Completed {
                        final_text: "false success".into(),
                    }
                };
                events
                    .send(SessionEvent::PromptCompletedBeforeStart {
                        prompt_id: "unrelated".into(),
                        outcome: outcome.clone(),
                        report_idle: false,
                    })
                    .unwrap();
                respond_to.send(outcome).unwrap();
                drop(commands);
            };
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let run = run_headless(
                handle,
                "go".into(),
                &mut stdout,
                &mut stderr,
                CancellationToken::new(),
            );
            let (result, ()) =
                tokio::join!(tokio::time::timeout(Duration::from_secs(2), run), reply);
            assert_eq!(result.unwrap(), 1);
            assert!(stdout.is_empty());
            let stderr = String::from_utf8(stderr).unwrap();
            assert!(
                stderr.contains("timed out waiting for prompt completion"),
                "{stderr}"
            );
            assert_eq!(stderr.contains("admission denied"), error);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn bg_contract_headless_slow_stderr_drains_already_queued_terminal() {
        use std::time::Duration;
        #[derive(Default)]
        struct SlowStderr(Vec<u8>);
        impl Write for SlowStderr {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                std::thread::sleep(Duration::from_millis(8));
                self.0.write(bytes)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let chat = chat::ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let calls = (0..16)
            .map(|i| protocol::ToolCall {
                id: format!("c-{i}"),
                name: "bash".into(),
                arguments: r#"{"command":"printf ok"}"#.into(),
            })
            .collect();
        let (sampler, _) = sampler::scripted_handle(vec![
            sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("", calls),
            }]),
            scripted_text("done"),
        ]);
        let handle = shell::AgentHost::new_session_with_handles(
            dir.path().into(),
            sampler,
            chat,
            std::sync::Arc::new(crate::HeadlessPermission::new(true)),
            crate::headless_session_wiring(test_wiring().with_subagents(false)),
        )
        .with_receipt_timeout(Duration::from_millis(120));
        let mut out = Vec::new();
        let mut err = SlowStderr::default();
        let mut ends = 0;
        let code = run_headless_with_event_observer(
            handle,
            "go".into(),
            &mut out,
            &mut err,
            CancellationToken::new(),
            |event| {
                if matches!(
                    event,
                    SessionEvent::TurnEnded {
                        outcome: TurnOutcome::Completed { .. },
                        ..
                    }
                ) {
                    ends += 1;
                }
            },
        )
        .await;
        let err = String::from_utf8(err.0).unwrap();
        assert_eq!(ends, 1);
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, b"done\n");
        assert!(!err.contains("timed out"));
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
            command_cwd: None,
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
            "file_path": "note.txt",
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
        let mut scripts = write_and_background_scripts();
        let ready = std::sync::Arc::new(tokio::sync::Notify::new());
        let (reply, events) = tokio::sync::oneshot::channel();
        scripts.insert(
            2,
            sampler::ScriptedResponse::DeferredEvents {
                started: ready.clone(),
                events,
            },
        );
        let (sampler, _) = sampler::scripted_handle(scripts);
        let handle = shell::AgentHost::new_session_with_handles(
            cwd.clone(),
            sampler,
            chat,
            std::sync::Arc::new(crate::HeadlessPermission::new(true)),
            crate::headless_session_wiring(test_wiring()),
        );
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let started = tokio::time::Instant::now();
        let tasks = handle.tasks().unwrap();
        let stop = async {
            ready.notified().await;
            let running = tasks.running_snapshots();
            let [task] = running.as_slice() else {
                panic!("{running:?}")
            };
            let args = serde_json::json!({"task_id": task.id}).to_string();
            let sampler::ScriptedResponse::Events(events) = scripted_call("c3", "kill_task", &args)
            else {
                unreachable!()
            };
            reply.send(events).unwrap();
        };
        let run = run_headless(
            handle,
            "go".into(),
            &mut stdout,
            &mut stderr,
            tokio_util::sync::CancellationToken::new(),
        );
        let (code, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(run, stop)
        })
        .await
        .expect("headless command did not settle");
        let records = tasks.record_snapshots();
        let [record] = records.as_slice() else {
            panic!("{records:?}")
        };
        assert_eq!(
            record.confirmed_termination(),
            Some(&tools::TerminationReason::ModelStopped)
        );
        assert!(record.delivery.is_some());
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

        fn set_context_window(&mut self, window: Option<u64>) {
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
        let (input_tx, input_rx) = crate::session_ui::input_event_channel();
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

    struct FailingWriter {
        buf: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        fail_write: Option<io::ErrorKind>,
        fail_flush: Option<io::ErrorKind>,
        flushed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl FailingWriter {
        fn new(fail_write: Option<io::ErrorKind>, fail_flush: Option<io::ErrorKind>) -> Self {
            Self {
                buf: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                fail_write,
                fail_flush,
                flushed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            }
        }

        fn text(&self) -> String {
            String::from_utf8_lossy(&self.buf.lock().unwrap()).into_owned()
        }
    }

    impl Write for FailingWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if let Some(kind) = self.fail_write {
                return Err(io::Error::new(
                    kind,
                    format!("injected write error: {kind:?}"),
                ));
            }
            self.buf.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if let Some(kind) = self.fail_flush {
                return Err(io::Error::new(
                    kind,
                    format!("injected flush error: {kind:?}"),
                ));
            }
            self.flushed
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    async fn spawn_headless_with_path(
        dir: &std::path::Path,
        filename: &str,
        scripts: Vec<sampler::ScriptedResponse>,
    ) -> (shell::SessionHandle, std::path::PathBuf) {
        let path = dir.join(filename);
        let chat = chat::ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let (sampler, _) = sampler::scripted_handle(scripts);
        let handle = shell::AgentHost::new_session_with_handles(
            dir.to_path_buf(),
            sampler,
            chat,
            std::sync::Arc::new(crate::HeadlessPermission::new(true)),
            test_wiring().with_subagents(false),
        );
        (handle, path)
    }

    fn waiting_user_script(question: &str) -> sampler::ScriptedResponse {
        let args = serde_json::json!({ "questions": [{
            "header": "Continue",
            "question": question,
            "options": [
                {"label":"Yes", "description":"Proceed"},
                {"label":"No", "description":"Stop"}
            ]
        }] })
        .to_string();
        scripted_call("c-ask", "ask_user", &args)
    }

    #[tokio::test]
    async fn headless_stdout_write_and_flush_errors_control_exit() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::time::Duration;
        use tokio::sync::Notify;

        let dir = tempfile::tempdir().unwrap();

        // 1a. Completed & WaitingUser with BrokenPipe on write or flush return HeadlessExit::BrokenPipe
        //     ONLY AFTER handle.retire() and event drain have completed.
        for (label, is_waiting, fail_write, fail_flush) in [
            (
                "completed-write",
                false,
                Some(io::ErrorKind::BrokenPipe),
                None,
            ),
            (
                "completed-flush",
                false,
                None,
                Some(io::ErrorKind::BrokenPipe),
            ),
            ("waiting-write", true, Some(io::ErrorKind::BrokenPipe), None),
            ("waiting-flush", true, None, Some(io::ErrorKind::BrokenPipe)),
        ] {
            let scripts = if is_waiting {
                vec![waiting_user_script("proceed?")]
            } else {
                vec![scripted_text("final reply")]
            };
            let (handle, path) =
                spawn_headless_with_path(dir.path(), &format!("{label}.jsonl"), scripts).await;
            let hold_started = Arc::new(Notify::new());
            let hold_release = Arc::new(Notify::new());
            handle.set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
                started: hold_started.clone(),
                release: hold_release.clone(),
                fail_with: None,
            }));

            let mut stdout = FailingWriter::new(fail_write, fail_flush);
            let mut stderr = FailingWriter::new(None, None);
            let stderr_buf = stderr.buf.clone();
            let saw_turn_ended = Arc::new(AtomicBool::new(false));
            let saw_turn_ended_flag = saw_turn_ended.clone();

            let task = tokio::spawn(async move {
                run_headless_with_event_observer_exit(
                    handle,
                    "go".into(),
                    &mut stdout,
                    &mut stderr,
                    CancellationToken::new(),
                    move |ev| {
                        if matches!(ev, SessionEvent::TurnEnded { .. }) {
                            saw_turn_ended_flag.store(true, Ordering::SeqCst);
                        }
                    },
                )
                .await
            });

            tokio::time::timeout(Duration::from_secs(3), hold_started.notified())
                .await
                .unwrap_or_else(|_| panic!("{label}: retire() must start after stdout error"));
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert!(
                !task.is_finished(),
                "{label}: run_headless_with_event_observer_exit must wait for handle.retire()"
            );
            assert!(
                matches!(
                    chat::SessionWriteLease::acquire(&path),
                    Err(chat::ChatError::WriterActive)
                ),
                "{label}: session write lease must remain active until retire() finishes"
            );

            hold_release.notify_one();
            let exit = tokio::time::timeout(Duration::from_secs(3), task)
                .await
                .expect("headless exit after retire release")
                .expect("headless task join");
            assert_eq!(exit, HeadlessExit::BrokenPipe, "{label}");
            assert!(saw_turn_ended.load(Ordering::SeqCst), "{label}");
            assert!(
                chat::SessionWriteLease::acquire(&path).is_ok(),
                "{label}: session write lease must be released after retire()"
            );
            let saved = std::fs::read_to_string(&path).unwrap();
            let expected_saved = if is_waiting {
                "proceed?"
            } else {
                "final reply"
            };
            assert!(
                saved.contains(expected_saved),
                "{label}: session JSONL must contain committed text, got: {saved}"
            );
            let stderr_text = String::from_utf8_lossy(&stderr_buf.lock().unwrap()).into_owned();
            assert!(
                !stderr_text.contains("waiting for your reply"),
                "{label}: broken stdout must not print waiting reply prompt, got: {stderr_text}"
            );
        }

        // 1b. BrokenPipe with unclean retire() still writes cleanup diagnostics and returns BrokenPipe.
        {
            let (handle, path) = spawn_headless_with_path(
                dir.path(),
                "broken-unclean.jsonl",
                vec![scripted_text("ok")],
            )
            .await;
            let hold_release = Arc::new(Notify::new());
            hold_release.notify_one();
            handle.set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
                started: Arc::new(Notify::new()),
                release: hold_release,
                fail_with: Some("injected broken-pipe cleanup failure".into()),
            }));
            let mut stdout = FailingWriter::new(Some(io::ErrorKind::BrokenPipe), None);
            let mut stderr = FailingWriter::new(None, None);
            let exit = run_headless_exit(
                handle,
                "go".into(),
                &mut stdout,
                &mut stderr,
                CancellationToken::new(),
            )
            .await;
            assert_eq!(exit, HeadlessExit::BrokenPipe);
            assert!(
                stderr
                    .text()
                    .contains("injected broken-pipe cleanup failure"),
                "stderr must still record cleanup diagnostics: {}",
                stderr.text()
            );
            let _ = path;
        }

        // 2. Completed & WaitingUser with ErrorKind::Other on write or flush -> returns Code(1)
        //    and writes diagnostic to stderr.
        for (label, is_waiting, fail_write, fail_flush) in [
            (
                "completed-other-write",
                false,
                Some(io::ErrorKind::Other),
                None,
            ),
            (
                "completed-other-flush",
                false,
                None,
                Some(io::ErrorKind::Other),
            ),
            (
                "waiting-other-write",
                true,
                Some(io::ErrorKind::Other),
                None,
            ),
            (
                "waiting-other-flush",
                true,
                None,
                Some(io::ErrorKind::Other),
            ),
        ] {
            let scripts = if is_waiting {
                vec![waiting_user_script("confirm?")]
            } else {
                vec![scripted_text("hello")]
            };
            let (handle, _) =
                spawn_headless_with_path(dir.path(), &format!("{label}.jsonl"), scripts).await;
            let mut stdout = FailingWriter::new(fail_write, fail_flush);
            let mut stderr = FailingWriter::new(None, None);
            let exit = run_headless_exit(
                handle,
                "go".into(),
                &mut stdout,
                &mut stderr,
                CancellationToken::new(),
            )
            .await;
            assert_eq!(exit, HeadlessExit::Code(1), "{label}");
            let err = stderr.text();
            assert!(
                !err.trim().is_empty(),
                "{label}: expected diagnostic on stderr"
            );
        }

        // 2b. Verify flush() is invoked on success for Completed and WaitingUser.
        for (label, is_waiting, expected_out) in [
            ("completed-ok", false, "success text\n"),
            (
                "waiting-ok",
                true,
                "[Continue] need input?\n  1. Yes — Proceed\n  2. No — Stop\n  (or reply with your own answer)\n",
            ),
        ] {
            let scripts = if is_waiting {
                vec![waiting_user_script("need input?")]
            } else {
                vec![scripted_text("success text")]
            };
            let (handle, _) =
                spawn_headless_with_path(dir.path(), &format!("{label}.jsonl"), scripts).await;
            let mut stdout = FailingWriter::new(None, None);
            let mut stderr = FailingWriter::new(None, None);
            let exit = run_headless_exit(
                handle,
                "go".into(),
                &mut stdout,
                &mut stderr,
                CancellationToken::new(),
            )
            .await;
            assert_eq!(exit, HeadlessExit::Code(0), "{label}");
            assert_eq!(stdout.text(), expected_out, "{label}");
            assert!(
                stdout.flushed.load(Ordering::SeqCst),
                "{label}: stdout.flush() must be called"
            );
        }

        // 3. Failing stderr writer during streaming events still consumes TurnEnded and finishes retire().
        {
            let bash_args = serde_json::json!({
                "command": "printf 'stream-line\\n'",
            })
            .to_string();
            let (handle, path) = spawn_headless_with_path(
                dir.path(),
                "failing-stderr.jsonl",
                vec![
                    scripted_call("c-bash", "bash", &bash_args),
                    scripted_text("stream done"),
                ],
            )
            .await;
            let mut stdout = FailingWriter::new(None, None);
            let mut stderr = FailingWriter::new(Some(io::ErrorKind::BrokenPipe), None);
            let mut saw_turn_ended = false;
            let exit = tokio::time::timeout(
                Duration::from_secs(5),
                run_headless_with_event_observer_exit(
                    handle,
                    "go".into(),
                    &mut stdout,
                    &mut stderr,
                    CancellationToken::new(),
                    |ev| {
                        if matches!(ev, SessionEvent::TurnEnded { .. }) {
                            saw_turn_ended = true;
                        }
                    },
                ),
            )
            .await
            .expect("headless must not hang when stderr fails");
            assert_eq!(exit, HeadlessExit::Code(0));
            assert!(saw_turn_ended, "TurnEnded must still be consumed");
            assert_eq!(stdout.text(), "stream done\n");
            assert!(
                chat::SessionWriteLease::acquire(&path).is_ok(),
                "retire() must release session write lease even when stderr fails"
            );
        }
    }

    #[tokio::test]
    async fn headless_writes_one_safe_stderr_line_per_scheduled_retry() {
        let mut out = Vec::new();
        let mut generation = 0;
        let mut noted = false;
        let mut subagent_status = HashMap::new();

        write_headless_event(
            &mut out,
            &SessionEvent::Retrying {
                request_id: "req-1".into(),
                attempt: 1,
                max_retries: 2,
                delay: std::time::Duration::from_secs(4),
                reason: sampler::RetryReasonKind::RateLimited,
            },
            &mut generation,
            &mut noted,
            &mut subagent_status,
        )
        .unwrap();
        write_headless_event(
            &mut out,
            &SessionEvent::RetryAttemptStarted {
                request_id: "req-1".into(),
                attempt: 1,
            },
            &mut generation,
            &mut noted,
            &mut subagent_status,
        )
        .unwrap();
        write_headless_event(
            &mut out,
            &SessionEvent::Retrying {
                request_id: "req-1".into(),
                attempt: 2,
                max_retries: 2,
                delay: std::time::Duration::from_millis(1500),
                reason: sampler::RetryReasonKind::ServerError,
            },
            &mut generation,
            &mut noted,
            &mut subagent_status,
        )
        .unwrap();

        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            text,
            "Rate limited · retry 1/2 in 4s\nServer error · retry 2/2 in 2s\n"
        );

        let dir = tempfile::tempdir().unwrap();
        let (handle, _) = spawn_headless_with_path(
            dir.path(),
            "headless-retry.jsonl",
            vec![sampler::ScriptedResponse::Events(vec![
                sampler::SamplingEvent::Retrying {
                    request_id: String::new(),
                    attempt: 1,
                    max_retries: 2,
                    delay: std::time::Duration::from_secs(4),
                    reason: sampler::RetryReasonKind::RateLimited,
                },
                sampler::SamplingEvent::RetryAttemptStarted {
                    request_id: String::new(),
                    attempt: 1,
                },
                sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant(
                        "ok",
                        Vec::<protocol::ToolCall>::new(),
                    ),
                },
            ])],
        )
        .await;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let exit = run_headless_exit(
            handle,
            "go".into(),
            &mut stdout,
            &mut stderr,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(exit, HeadlessExit::Code(0));
        assert_eq!(String::from_utf8(stdout).unwrap(), "ok\n");
        assert_eq!(
            String::from_utf8(stderr).unwrap(),
            "Rate limited · retry 1/2 in 4s\n"
        );
    }
}
