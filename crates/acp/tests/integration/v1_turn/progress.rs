//! Only the long V1 prompts get a renewable stall budget.
use std::collections::HashSet;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncWriteExt, DuplexStream};
use tokio::sync::Notify;
use tokio::time::{advance, sleep_until, timeout_at, Instant};

use crate::common::peer::Peer;

// Match the serialized output, never a substring of a session or tool UUID.
pub(super) const FINAL_LINES: &str = r"0298\n0299\n";

pub(super) enum Target<'a> {
    Stationarity,
    Bash {
        entered: Option<&'a Notify>,
        expected: &'a str,
    },
}

pub(super) async fn wait(
    peer: &mut Peer,
    started: Instant,
    session: &str,
    id: &str,
    target: Target<'_>,
) -> Result<(), String> {
    let (seconds, gate) = match target {
        Target::Stationarity => (10, None),
        Target::Bash { entered, .. } => (if entered.is_some() { 20 } else { 30 }, entered),
    };
    let stall = Duration::from_secs(seconds);
    let hard = started + Duration::from_secs(60);
    let mut last = started;
    let mut completed = HashSet::new();
    let mut bash = None;
    let mut bytes = 0;
    let mut chunks = 0;
    let mut answered = HashSet::new();
    let entered = async {
        match gate {
            Some(gate) => gate.notified().await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(entered);

    let outcome = loop {
        let cutoff = hard.min(last + stall);
        if Instant::now() >= hard {
            break Err("hard cap");
        }
        // Drain queued records one at a time before accepting the gate or
        // declaring a stall. A busy consumer can dispatch timely frames late.
        let index = peer.trace().frames.len();
        if !peer.receive_ready() {
            if peer.trace().closed {
                break Err("peer closed");
            }
            if Instant::now() >= cutoff {
                break Err("stalled");
            }
            tokio::select! {
                biased;
                ok = peer.receive_one() => if !ok { break Err("peer closed"); },
                () = &mut entered => {
                    if Instant::now() >= cutoff {
                        break Err("late writer gate");
                    }
                    break Ok(());
                }
                () = sleep_until(cutoff) => continue,
            }
        }
        let Some(received) = peer.complete_frame_received(index) else {
            break Err("incomplete frame");
        };
        if received < started {
            continue;
        }
        if received >= cutoff {
            break Err("late frame");
        }
        let frame = &peer.trace().frames[index];
        if frame["id"] == id && (frame.get("result").is_some() || frame.get("error").is_some()) {
            break if gate.is_some() {
                Err("prompt answered before writer gate")
            } else {
                Ok(())
            };
        }
        if frame["params"]["sessionId"] != session {
            continue;
        }
        if frame["method"] == "session/request_permission" && matches!(target, Target::Bash { .. })
        {
            if let Some(request) = frame["id"].as_str() {
                let request = request.to_owned();
                if answered.insert(request.clone()) {
                    let allow = json!({"outcome":{"outcome":"selected","optionId":"allow-once"}});
                    if Instant::now() >= cutoff
                        || timeout_at(cutoff, peer.reply(&request, allow))
                            .await
                            .is_err()
                    {
                        break Err("permission reply stalled");
                    }
                }
            }
            continue;
        }
        if frame["method"] != "session/update" {
            continue;
        }
        let update = &frame["params"]["update"];
        let Some(call) = update["toolCallId"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        match target {
            Target::Stationarity => {
                if update["sessionUpdate"] == "tool_call_update"
                    && update["name"] == "todo_write"
                    && update["status"] == "completed"
                    && completed.insert(call.to_owned())
                {
                    last = received;
                }
            }
            Target::Bash { expected, .. } => {
                if bash.is_none()
                    && update["sessionUpdate"] == "tool_call"
                    && update["name"] == "bash"
                {
                    bash = Some(call.to_owned());
                    last = received;
                } else if bash.as_deref() == Some(call)
                    && update["sessionUpdate"] == "tool_call_update"
                    && update.get("status").is_none()
                {
                    if let Some(text) = update["content"][0]["content"]["text"].as_str() {
                        if text.len() > bytes && expected.starts_with(text) {
                            bytes = text.len();
                            chunks += 1;
                            last = received;
                        }
                    }
                }
            }
        }
    };
    outcome.map_err(|reason| {
        format!(
            "{reason}: v1 prompt {id} session={session} elapsed={:?} stall_limit={stall:?} since_progress={:?} completed_todos={} bash={bash:?} chunks={chunks} bytes={bytes} permissions={}",
            started.elapsed(), last.elapsed(), completed.len(), answered.len()
        )
    })
}

fn fixture() -> (Peer, DuplexStream) {
    let (client, server) = tokio::io::duplex(8);
    let (reader, writer) = tokio::io::split(client);
    (Peer::spawn(reader, writer), server)
}

async fn queue(server: &mut DuplexStream, seconds: u64, frame: Value) {
    advance(Duration::from_secs(seconds)).await;
    // The marker exceeds the pipe capacity, forcing the previous frame
    // through the reader before we advance the paused clock again.
    server
        .write_all(format!("{frame}\n{{\"marker\":true}}\n").as_bytes())
        .await
        .unwrap();
}

fn update(session: &str, body: Value) -> Value {
    json!({"method":"session/update","params":{"sessionId":session,"update":body}})
}

fn todo(id: usize) -> Value {
    json!({"sessionUpdate":"tool_call_update","toolCallId":id.to_string(),"name":"todo_write","status":"completed"})
}

fn announcement() -> Value {
    json!({"sessionUpdate":"tool_call","name":"bash","toolCallId":"b"})
}

fn output(text: &str) -> Value {
    json!({"sessionUpdate":"tool_call_update","toolCallId":"b","content":[{"content":{"text":text}}]})
}

fn bash(entered: &Notify) -> Target<'_> {
    Target::Bash {
        entered: Some(entered),
        expected: "abcdef",
    }
}

#[test]
fn gate_matches_escaped_lines_not_ids() {
    let mut frame = update("019b-0299-7abc", output("0297\n0298\n"));
    assert!(!frame.to_string().contains(FINAL_LINES));
    frame["params"]["update"] = output("0298\n0299\n");
    assert!(frame.to_string().contains(FINAL_LINES));
}

#[tokio::test(start_paused = true)]
async fn queued_progress_crosses_original_deadlines() {
    let (mut peer, mut server) = fixture();
    let started = Instant::now();
    queue(&mut server, 8, update("s", todo(1))).await;
    queue(&mut server, 4, json!({"id":"other","result":{}})).await;
    queue(&mut server, 2, json!({"id":"p","error":{"code":-32603}})).await;
    wait(&mut peer, started, "s", "p", Target::Stationarity)
        .await
        .unwrap();
    assert!(peer.take_id("other").is_some());
    assert!(peer.take_id("p").is_some());

    let gate = Notify::new();
    let started = Instant::now();
    queue(&mut server, 15, update("s", announcement())).await;
    queue(&mut server, 10, update("s", output("a"))).await;
    queue(&mut server, 15, update("s", output("ab"))).await;
    gate.notify_one();
    wait(&mut peer, started, "s", "p", bash(&gate))
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn ungated_burst_needs_matching_output_and_prompt_response() {
    for call in ["b", "other"] {
        let (mut peer, mut server) = fixture();
        let started = Instant::now();
        queue(&mut server, 0, update("s", announcement())).await;
        let mut chunk = output("a");
        chunk["toolCallId"] = json!(call);
        queue(&mut server, 25, update("s", chunk)).await;
        queue(&mut server, 2, json!({"id":"other","result":{}})).await;
        queue(&mut server, 8, json!({"id":"p","result":{}})).await;
        let target = Target::Bash {
            entered: None,
            expected: "ab",
        };
        let result = wait(&mut peer, started, "s", "p", target).await;
        if call == "b" {
            result.unwrap();
            assert!(peer.take_id("p").is_some());
        } else {
            assert!(result.unwrap_err().contains("late frame"));
        }
        assert!(peer.take_id("other").is_some());
    }
}

#[tokio::test(start_paused = true)]
async fn only_fresh_distinct_progress_renews_the_stall_limit() {
    let gate = Notify::new();
    for target in [Target::Stationarity, bash(&gate)] {
        let (mut peer, mut server) = fixture();
        queue(&mut server, 0, update("s", todo(1))).await;
        queue(&mut server, 0, update("s", announcement())).await;
        queue(&mut server, 0, update("s", output("abc"))).await;
        advance(Duration::from_secs(1)).await;
        let started = Instant::now();
        queue(&mut server, 1, update("s", announcement())).await;
        queue(&mut server, 3, update("s", todo(1))).await;
        queue(&mut server, 0, update("s", output("a"))).await;
        queue(&mut server, 4, update("other", todo(2))).await;
        queue(&mut server, 0, update("other", output("ab"))).await;
        queue(&mut server, 0, update("s", todo(1))).await;
        queue(&mut server, 0, update("s", announcement())).await;
        queue(&mut server, 0, update("s", output("a"))).await;
        queue(&mut server, 0, update("s", output("xx"))).await;
        let mut unrelated = output("ab");
        unrelated["toolCallId"] = json!("other");
        queue(&mut server, 0, update("s", unrelated)).await;
        let limit = match target {
            Target::Stationarity => 14,
            Target::Bash { .. } => 24,
        };
        let err = wait(&mut peer, started, "s", "p", target)
            .await
            .unwrap_err();
        assert!(err.contains("stalled"), "{err}");
        assert_eq!(started.elapsed().as_secs(), limit, "{err}");
    }
}

#[tokio::test(start_paused = true)]
async fn late_progress_cannot_rescue_a_stalled_wait() {
    let gate = Notify::new();
    for (target, seconds, body) in [
        (Target::Stationarity, 11, todo(1)),
        (bash(&gate), 21, announcement()),
    ] {
        let (mut peer, mut server) = fixture();
        let started = Instant::now();
        queue(&mut server, seconds, update("s", body)).await;
        gate.notify_one();
        let err = wait(&mut peer, started, "s", "p", target)
            .await
            .unwrap_err();
        assert!(err.contains("late frame"), "{err}");
    }
}

#[tokio::test(start_paused = true)]
async fn queued_prompt_response_fails_even_with_a_ready_gate() {
    let (mut peer, mut server) = fixture();
    let started = Instant::now();
    queue(&mut server, 1, json!({"id":"p","result":{}})).await;
    let gate = Notify::new();
    gate.notify_one();
    let err = wait(&mut peer, started, "s", "p", bash(&gate))
        .await
        .unwrap_err();
    assert!(err.contains("prompt answered before writer gate"), "{err}");
    assert!(peer.take_id("p").is_some());
}

#[tokio::test(start_paused = true)]
async fn steady_progress_still_hits_hard_cap() {
    let gate = Notify::new();
    for target in [Target::Stationarity, bash(&gate)] {
        let (mut peer, mut server) = fixture();
        let started = Instant::now();
        queue(&mut server, 0, update("s", announcement())).await;
        for i in 1..=6 {
            let body = match target {
                Target::Stationarity => todo(i),
                Target::Bash { expected, .. } => output(&expected[..i]),
            };
            queue(&mut server, 9, update("s", body)).await;
        }
        let err = wait(&mut peer, started, "s", "p", target)
            .await
            .unwrap_err();
        assert!(err.contains("hard cap"), "{err}");
        assert_eq!(started.elapsed().as_secs(), 60, "{err}");
    }
}
