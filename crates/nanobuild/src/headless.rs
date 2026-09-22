use std::io::Write;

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
        route: FollowUpRoute::Queue,
        respond_to: reply_tx,
    });

    let mut outcome = None;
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
                Some(SessionEvent::ToolStarted { name, summary, .. }) => {
                    let _ = writeln!(stderr, "{name}: {summary}");
                }
                Some(SessionEvent::ToolFinished { name, ok, .. }) => {
                    let _ = writeln!(stderr, "{name} {}", if ok { "ok" } else { "failed" });
                }
                Some(SessionEvent::ToolOutputDelta { text, .. }) => {
                    let _ = write!(stderr, "{text}");
                    let _ = stderr.flush();
                }
                Some(SessionEvent::Error { message }) => {
                    let _ = writeln!(stderr, "{message}");
                }
                Some(SessionEvent::Notice { text }) => {
                    let _ = writeln!(stderr, "{text}");
                }
                Some(SessionEvent::TurnEnded { .. }) | None => saw_turn_end = true,
                _ => {}
            }
        }
    }

    let outcome = outcome.expect("loop exits only with outcome");
    match outcome {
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
    }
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
