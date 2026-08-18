use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;
use tokio::task::{AbortHandle, JoinHandle};
use tokio_util::sync::CancellationToken;

use super::{TurnCtx, TurnOutcome};

static STUB_HANG_DROP_PROBE: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

pub fn set_stub_hang_drop_probe(flag: Arc<AtomicBool>) {
    *STUB_HANG_DROP_PROBE.lock().expect("stub hang drop probe") = Some(flag);
}

fn take_stub_hang_drop_probe() -> Option<Arc<AtomicBool>> {
    STUB_HANG_DROP_PROBE
        .lock()
        .expect("stub hang drop probe")
        .take()
}

struct DropProbe {
    flag: Arc<AtomicBool>,
}

impl Drop for DropProbe {
    fn drop(&mut self) {
        self.flag.store(true, Ordering::SeqCst);
    }
}

pub(crate) struct TurnFinished {
    pub prompt_id: String,
    pub outcome: TurnOutcome,
}

pub async fn process_conversation_turn(
    text: String,
    _cancel: CancellationToken,
    _ctx: TurnCtx,
) -> TurnOutcome {
    if text == "__hang__" {
        let _probe = take_stub_hang_drop_probe().map(|flag| DropProbe { flag });
        std::future::pending::<()>().await;
        unreachable!()
    }
    TurnOutcome::Completed { final_text: text }
}

struct FinishGuard {
    prompt_id: String,
    tx: mpsc::UnboundedSender<TurnFinished>,
    finished: bool,
}

impl FinishGuard {
    fn finish(mut self, outcome: TurnOutcome) {
        let _ = self.tx.send(TurnFinished {
            prompt_id: self.prompt_id.clone(),
            outcome,
        });
        self.finished = true;
    }
}

impl Drop for FinishGuard {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.tx.send(TurnFinished {
                prompt_id: self.prompt_id.clone(),
                outcome: TurnOutcome::Error {
                    message: "turn completion supervisor exited".into(),
                },
            });
        }
    }
}

pub(crate) fn spawn_turn_supervisor(
    prompt_id: String,
    text: String,
    cancel: CancellationToken,
    finished_tx: mpsc::UnboundedSender<TurnFinished>,
    ctx: TurnCtx,
) -> (JoinHandle<()>, AbortHandle) {
    let worker = tokio::spawn(async move {
        if text == "__panic__" {
            panic!("test panic");
        }
        process_conversation_turn(text, cancel, ctx).await
    });
    let worker_abort = worker.abort_handle();
    let supervisor = tokio::spawn(async move {
        let guard = FinishGuard {
            prompt_id: prompt_id.clone(),
            tx: finished_tx,
            finished: false,
        };
        let outcome = match worker.await {
            Ok(outcome) => outcome,
            Err(error) => TurnOutcome::Error {
                message: format!("turn task exited: {error}"),
            },
        };
        guard.finish(outcome);
    });
    (supervisor, worker_abort)
}
