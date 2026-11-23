use std::panic::Location;
use std::sync::{Arc, Mutex};

use futures::{
    FutureExt,
    channel::{mpsc, oneshot},
    future::{self, BoxFuture, Either},
};

use crate::ConnectionTo;
use crate::role::Role;
use crate::util::process_stream_concurrently;

pub type TaskTx = mpsc::UnboundedSender<Task>;

#[must_use]
pub(crate) struct Task {
    future: BoxFuture<'static, Result<(), crate::Error>>,
    #[cfg(feature = "test-task-drop")]
    test_drop: Option<TaskDropControl>,
}

/// Fault injection only: a unique control is attached to exactly one submitted task.
#[cfg(feature = "test-task-drop")]
pub struct TaskDropControl {
    /// Signals that the task actor has picked up the submitted task.
    pub picked_up: oneshot::Sender<()>,
    /// An explicit signal requests destruction of the SDK-owned task future.
    pub drop_request: oneshot::Receiver<()>,
    /// Attempts to report the task's drop, completion, or closed control channel.
    pub outcome: oneshot::Sender<TaskDropOutcome>,
}

/// Outcome of the test-only task drop control.
#[cfg(feature = "test-task-drop")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskDropOutcome {
    /// The SDK-owned task future was dropped after an explicit request.
    Dropped,
    /// The task completed before a drop request was selected.
    Completed,
    /// The request channel closed; the actor continues polling the task.
    ControlClosed,
}

impl Task {
    pub fn new(
        location: &'static Location<'static>,
        task_future: impl IntoFuture<Output = Result<(), crate::Error>, IntoFuture: Send + 'static>,
    ) -> Self {
        let task_future = task_future.into_future();
        Task {
            future: futures::FutureExt::map(
                task_future,
                |result| match result {
                    Ok(()) => Ok(()),
                    Err(err) => {
                        let data = err.data.clone();
                        Err(err.data(serde_json::json! {
                            {
                                "spawned_at": format!("{}:{}:{}", location.file(), location.line(), location.column()),
                                "data": data,
                            }
                        }))
                    }
                },
            )
            .boxed(),
            #[cfg(feature = "test-task-drop")]
            test_drop: None,
        }
    }

    #[cfg(feature = "test-task-drop")]
    pub fn with_test_drop(mut self, control: TaskDropControl) -> Self {
        self.test_drop = Some(control);
        self
    }

    #[cfg(feature = "test-task-drop")]
    async fn run(self) -> Result<(), crate::Error> {
        let Some(control) = self.test_drop else { return self.future.await; };
        let TaskDropControl { picked_up, drop_request, outcome } = control;
        let _ = picked_up.send(());
        match future::select(self.future, drop_request).await {
            Either::Left((result, _)) => {
                let _ = outcome.send(TaskDropOutcome::Completed);
                result
            }
            Either::Right((Ok(()), task)) => {
                // Drop the SDK-owned mapped box, not merely an inner prompt future.
                drop(task);
                let _ = outcome.send(TaskDropOutcome::Dropped);
                Ok(())
            }
            Either::Right((Err(_), task)) => {
                let _ = outcome.send(TaskDropOutcome::ControlClosed);
                task.await
            }
        }
    }

    pub fn spawn(self, task_tx: &TaskTx) -> Result<(), crate::Error> {
        task_tx
            .unbounded_send(self)
            .map_err(crate::util::internal_error)?;
        Ok(())
    }

    #[cfg(test)]
    pub(super) async fn run_for_test(self) -> Result<(), crate::Error> {
        self.future.await
    }
}

/// The "task actor" manages dynamically spawned tasks.
pub(super) async fn task_actor<R: Role>(
    task_rx: mpsc::UnboundedReceiver<Task>,
    cx: &ConnectionTo<R>,
) -> Result<(), crate::Error> {
    let (error_tx, error_rx) = oneshot::channel();
    let first_error = Arc::new(Mutex::new(Some(error_tx)));
    let running = process_stream_concurrently(
        task_rx,
        async |task: Task| {
            #[cfg(feature = "test-task-drop")]
            let result = task.run().await;
            #[cfg(not(feature = "test-task-drop"))]
            let result = task.future.await;
            if let Err(error) = result
                && let Some(tx) = first_error
                    .lock()
                    .expect("task error mutex poisoned")
                    .take()
            {
                drop(tx.send(error));
            }
            Ok(())
        },
        |a, b| Box::pin(a(b)),
    );
    let on_error = async {
        let error = error_rx
            .await
            .expect("task driver dropped before completion");
        cx.request_shutdown();
        // Keep polling all tasks until owned supervisors acknowledge cleanup.
        // Do not join arbitrary never-ending application tasks afterwards.
        cx.wait_protected_operations().await;
        Err(error)
    };
    match future::select(Box::pin(running), Box::pin(on_error)).await {
        Either::Left((result, _)) | Either::Right((result, _)) => result,
    }
}
