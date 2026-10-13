use std::io::{self, Write};

use shell::{
    FollowUpRoute, RestoredQueueItem, SessionCommand, SessionEvent, SessionHandle, TurnOutcome,
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub async fn run_headless(
    handle: SessionHandle,
    prompt: String,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
    interrupt: CancellationToken,
) -> i32 {
    let mut events = handle.subscribe().expect("subscribe once");
    let (reply_tx, mut reply_rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: Uuid::now_v7().to_string(),
        text: prompt,
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        respond_to: reply_tx,
    });

    let mut outcome = None;
    let mut latest_todo_generation = 0u64;
    let mut images_omitted_noted = false;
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
                    if write_headless_event(
                        stderr,
                        &event,
                        &mut latest_todo_generation,
                        &mut images_omitted_noted,
                    )
                    .unwrap_or(false)
                    {
                        saw_turn_end = true;
                    }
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
    };
    // TurnEnded stops the live read. A child update can still be queued, or
    // not sent yet, when the parent turn ends. Drain, then name every current
    // snapshot so an error or interrupt still reports the child id.
    while let Ok(event) = events.try_recv() {
        let _ = write_headless_event(
            stderr,
            &event,
            &mut latest_todo_generation,
            &mut images_omitted_noted,
        );
    }
    if let Ok(rows) = handle.subagents().await {
        for row in rows {
            let _ = writeln!(stderr, "subagent {} {:?}", row.agent_id, row.status);
        }
    }
    if let Err(err) = handle.shutdown_subagents().await {
        let target = crate::session_ui::subagent_failure_target(&err);
        let _ = writeln!(stderr, "subagent cleanup failed: {target}");
        if code == 0 {
            return 1;
        }
        return code;
    }
    code
}

fn write_headless_event(
    stderr: &mut impl Write,
    event: &SessionEvent,
    latest_todo_generation: &mut u64,
    images_omitted_noted: &mut bool,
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
        SessionEvent::ToolOutputDelta { text, .. } => {
            write!(stderr, "{text}")?;
            stderr.flush()?;
        }
        SessionEvent::Error { message } => {
            writeln!(stderr, "{message}")?;
        }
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
            writeln!(
                stderr,
                "subagent {} {:?}",
                snapshot.agent_id, snapshot.status
            )?;
        }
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
    fn todo_write_headless_prints_prompt_and_failure_body() {
        let mut out = Vec::new();
        let mut generation = 0;
        let mut noted = false;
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
        write_headless_event(
            &mut out,
            &SessionEvent::TodosUpdated {
                items: Vec::new(),
                prompt_text: "- [pending] b: new\n".into(),
                generation: 2,
            },
            &mut generation,
            &mut noted,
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
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("- [pending] b: new\n"));
        assert!(!text.contains("old"));
    }
}
