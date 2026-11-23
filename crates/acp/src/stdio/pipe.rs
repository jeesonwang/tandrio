//! The original blocking job owns its IO and credit from dispatch to return.

use std::any::Any;
use std::future::Future;
use std::io::{self, Write};
use std::pin::Pin;
use std::task::{ready, Context, Poll, Waker};

use async_task::{Runnable, Task};
use protocol::ContentReservation;

use super::{io_call, DirectionCompletion, ProgressIo, PIPE_BYTES};

pub(super) struct Pipe(State);

struct PaidIo {
    io: Box<ProgressIo>,
    _credit: ContentReservation,
    completion: DirectionCompletion,
}

impl PaidIo {
    fn finish(mut self, result: io::Result<()>) -> Finished {
        self.completion.io_failed |= result.is_err();
        (result, self)
    }
}

type Finished = (io::Result<()>, PaidIo);

struct Worker<Endpoint> {
    endpoint: Option<Endpoint>,
    io: Option<PaidIo>,
}

// The retained piper/async-task allocations coexist with the boxed Node. The
// first component covers piper 0.2.5's two Arc counters, head and tail, two
// atomic waker states and Wakers, buffer pointer, capacity, and closed flag.
// The second covers async-task 4.7.1's state, awaiter, vtable, panic flag, and
// padding before the future/result union. Charging each component padded to
// pointer alignment covers layout variations of these fixed fields.
pub(super) fn worker_bytes() -> usize {
    let pipe_control = 9 * size_of::<usize>() + 2 * size_of::<Option<Waker>>();
    let task_header = 5 * size_of::<usize>() + size_of::<Option<Waker>>();
    let worker = size_of::<Worker<piper::Reader>>().max(size_of::<Worker<piper::Writer>>());
    let result = size_of::<Result<Finished, Box<dyn Any + Send>>>();
    pipe_control + task_header + worker.max(result)
}

trait Transfer: Unpin {
    fn poll_transfer(
        &mut self,
        cx: &mut Context<'_>,
        io: &mut ProgressIo,
    ) -> Poll<io::Result<usize>>;

    fn flush_after_transfer(io: &mut ProgressIo) -> io::Result<()>;
}

impl Transfer for piper::Writer {
    fn poll_transfer(
        &mut self,
        cx: &mut Context<'_>,
        io: &mut ProgressIo,
    ) -> Poll<io::Result<usize>> {
        self.poll_fill(cx, io)
    }

    fn flush_after_transfer(_: &mut ProgressIo) -> io::Result<()> {
        Ok(())
    }
}

impl Transfer for piper::Reader {
    fn poll_transfer(
        &mut self,
        cx: &mut Context<'_>,
        io: &mut ProgressIo,
    ) -> Poll<io::Result<usize>> {
        self.poll_drain(cx, io)
    }

    fn flush_after_transfer(io: &mut ProgressIo) -> io::Result<()> {
        io.flush()
    }
}

impl<Endpoint: Transfer> Future for Worker<Endpoint> {
    type Output = Finished;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let worker = self.as_mut().get_mut();
        let io = worker.io.as_mut().expect("owned stdio worker IO");
        let endpoint = worker.endpoint.as_mut().expect("owned stdio worker pipe");
        let result = io_call(|| loop {
            match endpoint.poll_transfer(cx, &mut io.io) {
                Poll::Pending => return Ok(Poll::Pending),
                Poll::Ready(Ok(0)) => return Ok(Poll::Ready(())),
                Poll::Ready(Ok(_)) => continue,
                Poll::Ready(Err(err)) => return Err(err),
            }
        });
        let result = match result {
            Ok(Poll::Pending) => return Poll::Pending,
            Ok(Poll::Ready(())) => Ok(()),
            Err(err) => Err(err),
        };
        let flushed = Endpoint::flush_after_transfer(&mut io.io);
        let closed = io_call(|| {
            worker.endpoint.take();
            Ok(())
        });
        let io = worker.io.take().expect("owned stdio worker IO");
        Poll::Ready(io.finish(result.and(flushed).and(closed)))
    }
}

fn spawn_worker(endpoint: impl Transfer + Send + 'static, io: PaidIo) -> Task<Finished> {
    let (runnable, task) = async_task::spawn(
        Worker {
            endpoint: Some(endpoint),
            io: Some(io),
        },
        |runnable: Runnable| {
            // Each regular pump poll uses the shared blocking executor only
            // until it returns. A full or empty piper releases that slot on
            // Pending, and the pipe's waker schedules the next poll.
            blocking::unblock(move || {
                runnable.run();
            })
            .detach();
        },
    );
    runnable.schedule();
    task
}

enum State {
    Idle(Option<PaidIo>),
    Reading(Active<piper::Reader>),
    Writing(Active<piper::Writer>),
}

struct Active<Endpoint> {
    // Destruction closes the async half before abandoning the task's result.
    endpoint: Option<Endpoint>,
    join: WorkerResult,
}

struct WorkerResult(Option<Task<Finished>>);

impl Drop for WorkerResult {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            // Detach discards the result when the original blocking closure
            // finishes. Dropping Task would cancel it instead, potentially
            // before it drained all accepted output.
            task.detach();
        }
    }
}

impl<Endpoint> Active<Endpoint> {
    fn new(endpoint: Endpoint, task: Task<Finished>) -> Self {
        Self {
            endpoint: Some(endpoint),
            join: WorkerResult(Some(task)),
        }
    }

    fn poll_stop(&mut self, cx: &mut Context<'_>) -> Poll<Finished> {
        self.endpoint.take();
        self.poll_result(cx)
    }

    fn poll_result(&mut self, cx: &mut Context<'_>) -> Poll<Finished> {
        let result = ready!(Pin::new(self.join.0.as_mut().expect("active stdio task")).poll(cx));
        self.join.0.take();
        Poll::Ready(result)
    }
}

impl Pipe {
    pub(super) fn new(
        io: ProgressIo,
        credit: ContentReservation,
        completion: DirectionCompletion,
    ) -> Self {
        Self(State::Idle(Some(PaidIo {
            io: Box::new(io),
            _credit: credit,
            completion,
        })))
    }

    pub(super) fn poll_read(
        &mut self,
        cx: &mut Context<'_>,
        bytes: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        if bytes.is_empty() {
            return Poll::Ready(Ok(0));
        }
        loop {
            match &mut self.0 {
                State::Idle(io) => {
                    let (reader, writer) = piper::pipe(PIPE_BYTES);
                    let task = spawn_worker(writer, io.take().expect("idle stdio"));
                    self.0 = State::Reading(Active::new(reader, task));
                }
                State::Reading(active) if active.endpoint.is_some() => {
                    let reader = active.endpoint.as_mut().expect("active read pipe");
                    let read = ready!(reader.poll_drain_bytes(cx, bytes));
                    if read == 0 {
                        let (result, io) = ready!(active.poll_result(cx));
                        self.0 = State::Idle(Some(io));
                        result?;
                    }
                    return Poll::Ready(Ok(read));
                }
                _ => ready!(self.poll_stop(cx))?,
            }
        }
    }

    pub(super) fn poll_write(
        &mut self,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        loop {
            match &mut self.0 {
                State::Idle(io) => {
                    let (reader, writer) = piper::pipe(PIPE_BYTES);
                    let task = spawn_worker(reader, io.take().expect("idle stdio"));
                    self.0 = State::Writing(Active::new(writer, task));
                }
                State::Writing(active) if active.endpoint.is_some() => {
                    let writer = active.endpoint.as_mut().expect("active write pipe");
                    return writer.poll_fill_bytes(cx, bytes).map(Ok);
                }
                _ => ready!(self.poll_stop(cx))?,
            }
        }
    }

    pub(super) fn poll_stop(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let (result, io) = match &mut self.0 {
            State::Idle(_) => return Poll::Ready(Ok(())),
            State::Reading(active) => ready!(active.poll_stop(cx)),
            State::Writing(active) => ready!(active.poll_stop(cx)),
        };
        self.0 = State::Idle(Some(io));
        Poll::Ready(result)
    }
}
