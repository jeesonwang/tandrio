//! Prepaid stdio pipes with non-cancelling, fair retirement.
//!
//! The blocking job carries the original IO and its reservation. The retirement
//! observer normally joins its result. If the observer exits abnormally, closing
//! the async endpoint lets the original job finish and destroy its paid IO.

use std::io::{self, Read, Write};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use futures::io::{AsyncRead, AsyncWrite};
use protocol::{ContentBudget, ContentReservation};

use crate::{AcpResult, ProtocolError, ServerLimits};
use tokio_util::sync::CancellationToken;

mod pipe;
mod receipt;
use pipe::Pipe;
pub use receipt::StdioCleanupStatus;
pub(crate) use receipt::{OutputTimerPermit, Receipt};

const PIPE_BYTES: usize = 8 * 1024 * 1024;

enum StdioIo {
    #[cfg(unix)]
    Input(std::fs::File),
    #[cfg(not(unix))]
    Input(io::Stdin),
    #[cfg(any(unix, windows))]
    Output(std::fs::File),
    #[cfg(not(any(unix, windows)))]
    Output(io::Stdout),
    #[cfg(all(test, unix))]
    Probe(ProbeIo),
}

// Preserve the real worker/join state if a synchronous IO implementation
// panics: convert that panic to an allocation-free IO error inside its job.
fn io_call<T>(call: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(call))
        .unwrap_or_else(|_| Err(io::Error::from(io::ErrorKind::Other)))
}

impl Read for StdioIo {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        io_call(|| match self {
            Self::Input(input) => input.read(bytes),
            Self::Output(_) => Err(io::Error::other("stdout is not readable")),
            #[cfg(all(test, unix))]
            Self::Probe(probe) => {
                if let Some(entered) = probe.entered {
                    entered.store(true, Ordering::Release);
                }
                probe.stream.read(bytes)
            }
        })
    }
}

impl Write for StdioIo {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        io_call(|| match self {
            Self::Output(output) => output.write(bytes),
            Self::Input(_) => Err(io::Error::other("stdin is not writable")),
            #[cfg(all(test, unix))]
            Self::Probe(probe) => {
                if !probe.write_delay.is_zero() {
                    std::thread::sleep(probe.write_delay);
                }
                let count = bytes.len().min(probe.max_write);
                let written = probe.stream.write(&bytes[..count])?;
                if probe.panic_after_write {
                    panic!("injected synchronous worker panic after real write");
                }
                Ok(written)
            }
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        io_call(|| match self {
            Self::Output(output) => output.flush(),
            Self::Input(_) => Ok(()),
            #[cfg(all(test, unix))]
            Self::Probe(probe) if probe.fail_flush => {
                Err(io::Error::other("actual probe flush failure"))
            }
            #[cfg(all(test, unix))]
            Self::Probe(probe) => probe.stream.flush(),
        })
    }
}

struct ProgressIo {
    inner: StdioIo,
    receipt: Option<Receipt>,
}

impl Read for ProgressIo {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        #[cfg(unix)]
        if let (StdioIo::Input(input), Some(receipt)) = (&self.inner, &self.receipt) {
            if bytes.is_empty() || !wait_for_stdin(input, receipt)? {
                return Ok(0);
            }
        }
        self.inner.read(bytes)
    }
}

#[cfg(unix)]
fn wait_for_stdin(input: &std::fs::File, receipt: &Receipt) -> io::Result<bool> {
    use std::os::fd::AsRawFd;

    // The peer can keep its write end open after SIGTERM. Check for a stop
    // between bounded waits without changing the shared stdin file flags.
    let mut fd = libc::pollfd {
        fd: input.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    while !receipt.input_stop_requested() {
        // SAFETY: input owns the descriptor and fd is one writable pollfd.
        let ready = unsafe { libc::poll(&mut fd, 1, 100) };
        if ready > 0 {
            return Ok(true);
        }
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
    Ok(false)
}

impl Write for ProgressIo {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let result = self.inner.write(bytes);
        if result.as_ref().is_ok_and(|written| *written > 0) {
            if let Some(receipt) = &self.receipt {
                receipt.note_output_progress();
            }
        }
        result
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

// Each stdio invocation admits two nodes. The intrusive queue never allocates
// another node or grows a container.
struct Node {
    io: Pipe,
    receipt: Receipt,
    direction: usize,
    reaper: &'static Reaper,
    #[cfg(test)]
    panic_after_pending: bool,
    next: Option<Retirement>,
}

struct Retirement(Option<Box<Node>>);

impl Retirement {
    fn node(&self) -> &Node {
        self.0.as_deref().expect("owned stdio node")
    }

    fn node_mut(&mut self) -> &mut Node {
        self.0.as_deref_mut().expect("owned stdio node")
    }
}

impl Drop for Retirement {
    fn drop(&mut self) {
        // Moving from the temporary Box frees the node before the pipe's
        // destructor can release the physical owner's entire reservation.
        let io = self.0.take().expect("owned stdio node").io;
        drop(io);
    }
}

struct DirectionCompletion {
    receipt: Option<Receipt>,
    reaper: &'static Reaper,
    io_failed: bool,
    direction: usize,
}

impl Drop for DirectionCompletion {
    fn drop(&mut self) {
        // PaidIo drops its actual IO and refunds its reservation first.
        let receipt = self.receipt.take().expect("owned stdio receipt");
        receipt.complete(self.direction, self.io_failed);
        drop(receipt);
        self.reaper.complete();
    }
}

pub(crate) struct BudgetedStdio {
    owner: Option<Retirement>,
    shutdown: CancellationToken,
    closed: bool,
}

fn owner_bytes() -> usize {
    PIPE_BYTES + size_of::<Node>() + size_of::<ProgressIo>() + pipe::worker_bytes()
}

fn open_stdout() -> io::Result<StdioIo> {
    // Stdout::write feeds a LineWriter, so success can mean only that bytes
    // entered a userspace buffer. The IO owner instead holds a duplicate of
    // the underlying handle and reports progress after its real write.
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        let stdout = io::stdout();
        let handle = stdout.as_fd().try_clone_to_owned()?;
        Ok(StdioIo::Output(std::fs::File::from(handle)))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        let stdout = io::stdout();
        let handle = stdout.as_handle().try_clone_to_owned()?;
        Ok(StdioIo::Output(std::fs::File::from(handle)))
    }
    #[cfg(not(any(unix, windows)))]
    {
        Ok(StdioIo::Output(io::stdout()))
    }
}

pub(crate) fn open(
    budget: &Arc<ContentBudget>,
    limits: ServerLimits,
    shutdown: CancellationToken,
) -> AcpResult<(BudgetedStdio, BudgetedStdio, Receipt)> {
    open_with(
        budget,
        limits,
        shutdown,
        &REAPER,
        || {
            // Read unbuffered on Unix so poll also sees bytes beyond a
            // partial pipe fill. A buffered Stdin could hide those bytes.
            #[cfg(unix)]
            let input = {
                use std::os::fd::AsFd;
                std::fs::File::from(io::stdin().as_fd().try_clone_to_owned()?)
            };
            #[cfg(not(unix))]
            let input = io::stdin();
            Ok((StdioIo::Input(input), open_stdout()?))
        },
        || Ok(()),
    )
}

fn open_with(
    budget: &Arc<ContentBudget>,
    limits: ServerLimits,
    shutdown: CancellationToken,
    reaper: &'static Reaper,
    make_io: impl FnOnce() -> io::Result<(StdioIo, StdioIo)>,
    start_reaper: impl FnOnce() -> io::Result<()>,
) -> AcpResult<(BudgetedStdio, BudgetedStdio, Receipt)> {
    let each = owner_bytes();
    // Admit both ring capacities, node/IO allocations, active worker storage,
    // and the shared receipt before constructing any IO or heap owner.
    let mut credit = budget
        .try_reserve(0, each * 2 + Receipt::bytes())
        .map_err(|_| ProtocolError::internal("content budget exceeded for stdio"))?;
    start_reaper().map_err(|_| ProtocolError::internal("stdio retirement worker unavailable"))?;
    let generation = reaper
        .admit()
        .map_err(|_| ProtocolError::invalid_request("stdio IO is still active"))?;
    let mut admission = Admission {
        reaper,
        remaining: 2,
    };
    let receipt_credit = credit.split(0, Receipt::bytes()).expect("prepaid receipt");
    let incoming = credit.split(0, each).expect("prepaid input");
    let receipt = Receipt::new(receipt_credit, limits, generation);
    let (input, output) =
        make_io().map_err(|_| ProtocolError::internal("stdio output unavailable"))?;
    let input = BudgetedStdio::new(
        input,
        incoming,
        receipt.clone(),
        reaper,
        shutdown.clone(),
        1,
    );
    admission.remaining -= 1;
    let output = BudgetedStdio::new(output, credit, receipt.clone(), reaper, shutdown, 2);
    admission.remaining -= 1;
    Ok((input, output, receipt))
}

struct Admission {
    reaper: &'static Reaper,
    remaining: usize,
}
impl Drop for Admission {
    fn drop(&mut self) {
        for _ in 0..self.remaining {
            self.reaper.complete();
        }
    }
}

impl BudgetedStdio {
    fn new(
        io: StdioIo,
        credit: ContentReservation,
        receipt: Receipt,
        reaper: &'static Reaper,
        shutdown: CancellationToken,
        direction: usize,
    ) -> Self {
        let node = Box::new(Node {
            io: Pipe::new(
                ProgressIo {
                    inner: io,
                    receipt: Some(receipt.clone()),
                },
                credit,
                DirectionCompletion {
                    receipt: Some(receipt.clone()),
                    reaper,
                    io_failed: false,
                    direction,
                },
            ),
            receipt,
            direction,
            reaper,
            #[cfg(test)]
            panic_after_pending: false,
            next: None,
        });
        Self {
            owner: Some(Retirement(Some(node))),
            shutdown,
            closed: false,
        }
    }

    fn io(&mut self) -> &mut Pipe {
        &mut self.owner.as_mut().expect("owned stdio").node_mut().io
    }
}

impl AsyncRead for BudgetedStdio {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        self.get_mut().io().poll_read(cx, bytes)
    }
}

impl AsyncWrite for BudgetedStdio {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.closed {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "stdio is closed",
            )));
        }
        this.io().poll_write(cx, bytes)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().io().poll_stop(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let result = this.io().poll_stop(cx);
        if matches!(result, Poll::Ready(Ok(()))) {
            this.closed = true;
        }
        result
    }
}

impl Drop for BudgetedStdio {
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Some(owner) = self.owner.take() {
            owner.node().receipt.deadline();
            owner.node().reaper.push(owner);
        }
    }
}

struct Queue {
    handle: Option<JoinHandle<()>>,
    exiting: bool,
    owners: usize,
    generation: usize,
    joining: bool,
    joined_generation: usize,
    fatal: bool,
    notified: bool,
    head: Option<Retirement>,
    failed: Option<Retirement>,
}

struct Reaper {
    queue: Mutex<Queue>,
    ready: Condvar,
    panics: AtomicUsize,
    stop: StopToken,
    #[cfg(test)]
    join_gate: Mutex<Option<&'static JoinGate>>,
    #[cfg(test)]
    panic_on_exit: AtomicBool,
    #[cfg(test)]
    panic_outer_after_pending: AtomicBool,
}

// Stack-owned observation work. Unwinding stops observation, while dropping
// these adapters still closes the normal input/output pipe endpoints.
struct RetirementWork {
    reaper: &'static Reaper,
    pending: Option<Retirement>,
    next: Option<Retirement>,
    polling: Option<Retirement>,
}

impl Drop for RetirementWork {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        let (head, failed) = {
            let mut queue = self.reaper.queue.lock().unwrap_or_else(|p| p.into_inner());
            queue.fatal = true;
            (queue.head.take(), queue.failed.take())
        };
        // A paid owner's physical completion can lock Queue. All queue
        // claims are moved out before any endpoint may be destroyed here.
        for mut list in [
            self.pending.take(),
            self.next.take(),
            self.polling.take(),
            head,
            failed,
        ] {
            while let Some(mut owner) = list {
                let node = owner.node_mut();
                list = node.next.take();
                node.receipt.thread_failed();
                drop(owner);
            }
        }
    }
}

// Specialized process-service cancellation token. A request never drops IO:
// the service exits only after every actual owner has physically retired.
struct StopToken(AtomicBool);

static REAPER: Reaper = Reaper::new();

impl Reaper {
    const fn new() -> Self {
        Self {
            queue: Mutex::new(Queue {
                handle: None,
                exiting: false,
                owners: 0,
                generation: 0,
                joining: false,
                joined_generation: 0,
                fatal: false,
                notified: false,
                head: None,
                failed: None,
            }),
            ready: Condvar::new(),
            panics: AtomicUsize::new(0),
            stop: StopToken(AtomicBool::new(false)),
            #[cfg(test)]
            join_gate: Mutex::new(None),
            #[cfg(test)]
            panic_on_exit: AtomicBool::new(false),
            #[cfg(test)]
            panic_outer_after_pending: AtomicBool::new(false),
        }
    }

    fn admit(&'static self) -> io::Result<usize> {
        self.admit_with(|| {
            std::thread::Builder::new()
                .name("acp-stdio-retire".into())
                .spawn(move || self.run())
        })
    }

    fn admit_with(
        &'static self,
        spawn: impl FnOnce() -> io::Result<JoinHandle<()>>,
    ) -> io::Result<usize> {
        let mut queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());
        if queue.fatal {
            return Err(io::Error::other(
                "stdio retirement worker previously panicked",
            ));
        }
        if queue.owners != 0 || queue.joining {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "stdio IO remains active",
            ));
        }
        if let Some(handle) = queue.handle.as_ref() {
            if !handle.is_finished() {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "previous stdio retirement has not exited",
                ));
            }
            let handle = queue.handle.take().expect("finished previous handle");
            if handle.join().is_err() {
                queue.fatal = true;
                return Err(io::Error::other("stdio retirement worker panicked"));
            }
            queue.joined_generation = queue.generation;
            queue.exiting = false;
        }
        // Publish both real owners and reset cancellation UNDER the same lock
        // before spawning. The real thread cannot observe stale stop/owners.
        self.stop.0.store(false, Ordering::Release);
        queue.owners = 2;
        match spawn() {
            Ok(handle) => {
                queue.handle = Some(handle);
                queue.generation += 1;
                Ok(queue.generation)
            }
            Err(error) => {
                queue.owners = 0;
                self.stop.0.store(true, Ordering::Release);
                Err(error)
            }
        }
    }

    fn complete(&self) {
        let mut queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());
        queue.owners -= 1;
        if queue.owners == 0 {
            self.stop.0.store(true, Ordering::Release);
        }
        queue.notified = true;
        self.ready.notify_one();
    }

    fn retry(&self, receipt: &Receipt) {
        let mut queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());
        if queue.fatal {
            return;
        }
        let mut failed = queue.failed.take();
        while let Some(mut owner) = failed.take() {
            let node = owner.node_mut();
            failed = node.next.take();
            if node.receipt.same(receipt) {
                node.receipt.retry(node.direction);
                node.next = queue.head.take();
                queue.head = Some(owner);
            } else {
                node.next = queue.failed.take();
                queue.failed = Some(owner);
            }
        }
        queue.notified = true;
        self.ready.notify_one();
    }

    async fn shutdown_until(&self, generation: usize, deadline: Instant) -> bool {
        self.stop.0.store(true, Ordering::Release);
        self.wake();
        loop {
            let handle = {
                let mut queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());
                if queue.joined_generation >= generation {
                    return true;
                }
                if queue.handle.as_ref().is_some_and(JoinHandle::is_finished) {
                    queue.joining = true;
                    queue.handle.take()
                } else {
                    if queue.fatal && !queue.joining && queue.owners == 0 {
                        return false;
                    }
                    None
                }
            };
            if let Some(handle) = handle {
                #[cfg(test)]
                if let Some(gate) = *self.join_gate.lock().unwrap() {
                    gate.wait();
                }
                let joined = handle.join().is_ok();
                let mut queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());
                queue.joining = false;
                queue.exiting = false;
                if joined {
                    queue.joined_generation = generation;
                    return true;
                }
                // A real failed join and physical IO completion are separate.
                // Keep observing already-running workers within the deadline.
                queue.fatal = true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            // Scheduler backoff is not completion evidence: success requires
            // the real handle's is_finished plus an actual JoinHandle::join.
            tokio::time::sleep(
                Duration::from_millis(1).min(deadline.saturating_duration_since(Instant::now())),
            )
            .await;
        }
    }

    fn push(&self, mut owner: Retirement) {
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if queue.fatal {
            drop(queue);
            owner.node().receipt.thread_failed();
            return;
        }
        owner.node_mut().next = queue.head.take();
        queue.head = Some(owner);
        queue.notified = true;
        self.ready.notify_one();
    }

    fn wake(&self) {
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        queue.notified = true;
        self.ready.notify_one();
    }

    fn run(&'static self) {
        // A static RawWaker requires no Arc, allocation, or parallel registry.
        let waker = unsafe { Waker::from_raw(raw_waker(self)) };
        let mut context = Context::from_waker(&waker);
        let mut work = RetirementWork {
            reaper: self,
            pending: None,
            next: None,
            polling: None,
        };
        loop {
            let mut queue = self
                .queue
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            while !queue.notified && queue.head.is_none() {
                if self.stop.0.load(Ordering::Acquire) && queue.owners == 0 {
                    queue.exiting = true;
                    #[cfg(test)]
                    if self.panic_on_exit.load(Ordering::Acquire) {
                        panic!("injected actual retirement thread exit panic");
                    }
                    return;
                }
                queue = self
                    .ready
                    .wait(queue)
                    .unwrap_or_else(|poison| poison.into_inner());
            }
            queue.notified = false;
            while let Some(mut owner) = queue.head.take() {
                let node = owner.node_mut();
                queue.head = node.next.take();
                node.next = work.pending.take();
                work.pending = Some(owner);
            }
            drop(queue);
            // Poll every actual owner once before sleeping. A blocked stdin
            // cannot prevent another direction from completing.
            while let Some(mut owner) = work.pending.take() {
                work.pending = owner.node_mut().next.take();
                work.polling = Some(owner);
                let node = work.polling.as_mut().expect("current retiree").node_mut();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let result = node.io.poll_stop(&mut context);
                    #[cfg(test)]
                    if result.is_pending() && node.panic_after_pending {
                        node.panic_after_pending = false;
                        panic!("injected retirement panic after actual pending poll");
                    }
                    result
                }));
                #[cfg(test)]
                if matches!(result, Ok(Poll::Pending))
                    && self.panic_outer_after_pending.swap(false, Ordering::AcqRel)
                {
                    panic!("injected actual supervisor thread panic with blocked IO");
                }
                match result {
                    Ok(Poll::Pending) => {
                        node.next = work.next.take();
                        work.next = work.polling.take();
                    }
                    Ok(Poll::Ready(_)) => {
                        // The task returned its real IO, including on IO error.
                        drop(work.polling.take());
                    }
                    Err(_) => {
                        let mut queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());
                        node.receipt.failed(node.direction);
                        node.next = queue.failed.take();
                        queue.failed = work.polling.take();
                        self.panics.fetch_add(1, Ordering::Release);
                    }
                }
            }
            work.pending = work.next.take();
        }
    }
}

pub(crate) async fn shutdown(receipt: &Receipt) -> StdioCleanupStatus {
    REAPER.retry(receipt);
    let deadline = receipt.deadline();
    let retired = receipt.wait().await;
    let thread_failed = || REAPER.queue.lock().unwrap_or_else(|p| p.into_inner()).fatal;
    if (retired || thread_failed()) && REAPER.shutdown_until(receipt.generation(), deadline).await {
        receipt.joined();
    }
    if thread_failed() {
        receipt.thread_failed();
    }
    receipt.status()
}

#[cfg(test)]
struct JoinGate {
    entered: AtomicBool,
    release: Mutex<bool>,
    ready: Condvar,
}

#[cfg(test)]
impl JoinGate {
    const fn new() -> Self {
        Self {
            entered: AtomicBool::new(false),
            release: Mutex::new(false),
            ready: Condvar::new(),
        }
    }
    fn wait(&self) {
        self.entered.store(true, Ordering::Release);
        let mut release = self.release.lock().unwrap();
        while !*release {
            release = self.ready.wait(release).unwrap();
        }
    }
    fn release(&self) {
        *self.release.lock().unwrap() = true;
        self.ready.notify_all();
    }
}

fn raw_waker(reaper: &'static Reaper) -> RawWaker {
    RawWaker::new(reaper as *const Reaper as *const (), &WAKER)
}

unsafe fn clone_waker(pointer: *const ()) -> RawWaker {
    RawWaker::new(pointer, &WAKER)
}

unsafe fn wake_reaper(pointer: *const ()) {
    // SAFETY: all wakers reference a static Reaper and no waker owns it.
    unsafe { &*(pointer as *const Reaper) }.wake();
}

unsafe fn drop_waker(_: *const ()) {}

static WAKER: RawWakerVTable =
    RawWakerVTable::new(clone_waker, wake_reaper, wake_reaper, drop_waker);

#[cfg(all(test, unix))]
struct ProbeIo {
    stream: std::os::unix::net::UnixStream,
    max_write: usize,
    write_delay: Duration,
    fail_flush: bool,
    entered: Option<&'static std::sync::atomic::AtomicBool>,
    panic_after_write: bool,
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use futures::io::AsyncWriteExt;
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    #[test]
    #[ignore = "subprocess helper for the real stdout pipe probe"]
    fn stdio_stdout_child_probe() {
        if std::env::var_os("ACP_STDOUT_PROBE_CHILD").is_none() {
            return;
        }
        let mut output = ProgressIo {
            inner: open_stdout().expect("open stdout"),
            receipt: None,
        };
        std::io::Write::write_all(&mut output, b"ACP_RAW_STDOUT_PAYLOAD_72FCB")
            .expect("write stdout probe");
        eprintln!("ACP_STDOUT_PROBE_WRITTEN");
        let mut gate = [0u8; 1];
        std::io::Read::read_exact(&mut io::stdin(), &mut gate).expect("release stdout probe");
        std::io::Write::flush(&mut output).expect("flush stdout probe");
        drop(output);
        let mut original = io::stdout();
        std::io::Write::write_all(&mut original, b"ACP_ORIGINAL_STDOUT_STILL_OPEN\n")
            .expect("write through original stdout");
        std::io::Write::flush(&mut original).expect("flush original stdout");
        std::process::exit(0);
    }

    #[test]
    #[ignore = "subprocess helper with an otherwise unused one-slot blocking pool"]
    fn stdio_cooperative_pump_child() {
        if std::env::var_os("ACP_COOPERATIVE_PUMP_CHILD").is_none() {
            return;
        }
        static REAPER: Reaper = Reaper::new();
        let budget = ContentBudget::new(4, owner_bytes() * 2 + Receipt::bytes());
        let (input, _input_peer) = pair(3, false);
        let (output, mut peer) = pair(3, false);
        let (input, mut output, receipt) = open_probe(&budget, &REAPER, input, output);
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        futures::executor::block_on(output.write_all(b"pipe open")).unwrap();
        let mut bytes = [0; 9];
        peer.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"pipe open");

        // No flush or close has happened. A pump waiting for more buffered
        // bytes must leave the only shared slot available for unrelated work.
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        blocking::unblock(move || send.send(()).unwrap()).detach();
        let result = receive.recv_timeout(Duration::from_secs(1));
        drop((input, output));
        settled(&budget, &REAPER, receipt);
        assert_eq!(result, Ok(()), "the idle pump occupied the blocking slot");
    }

    #[tokio::test]
    async fn stdio_idle_pump_releases_the_only_blocking_slot() {
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "stdio::tests::stdio_cooperative_pump_child",
                "--ignored",
                "--nocapture",
            ])
            .env("ACP_COOPERATIVE_PUMP_CHILD", "1")
            .env("BLOCKING_MAX_THREADS", "1")
            .kill_on_drop(true);
        let result = tokio::time::timeout(Duration::from_secs(8), child.output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            result.status.success(),
            "child failure: {}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }

    #[tokio::test]
    async fn stdio_output_write_reports_physical_pipe_progress() {
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "stdio::tests::stdio_stdout_child_probe",
                "--ignored",
                "--nocapture",
            ])
            .env("ACP_STDOUT_PROBE_CHILD", "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut output = child.stdout.take().unwrap();
        let mut errors = tokio::io::BufReader::new(child.stderr.take().unwrap());
        let ready = tokio::time::timeout(Duration::from_secs(3), async {
            let mut line = String::new();
            loop {
                line.clear();
                if tokio::io::AsyncBufReadExt::read_line(&mut errors, &mut line)
                    .await
                    .unwrap()
                    == 0
                {
                    break false;
                }
                if line.contains("ACP_STDOUT_PROBE_WRITTEN") {
                    break true;
                }
            }
        })
        .await
        .unwrap_or(false);
        let visible = if ready {
            tokio::time::timeout(Duration::from_millis(400), async {
                let mut seen = Vec::new();
                let mut bytes = [0u8; 512];
                loop {
                    let read = tokio::io::AsyncReadExt::read(&mut output, &mut bytes)
                        .await
                        .unwrap();
                    if read == 0 {
                        break false;
                    }
                    seen.extend_from_slice(&bytes[..read]);
                    if seen
                        .windows(b"ACP_RAW_STDOUT_PAYLOAD_72FCB".len())
                        .any(|part| part == b"ACP_RAW_STDOUT_PAYLOAD_72FCB")
                    {
                        break true;
                    }
                }
            })
            .await
            .unwrap_or(false)
        } else {
            false
        };
        let _ = tokio::io::AsyncWriteExt::write_all(&mut input, &[1]).await;
        drop(input);
        let exited = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
        if exited.is_err() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        let mut remaining = Vec::new();
        let drained = tokio::time::timeout(
            Duration::from_secs(3),
            tokio::io::AsyncReadExt::read_to_end(&mut output, &mut remaining),
        )
        .await;
        assert!(
            ready,
            "the child must complete its synchronous stdout write"
        );
        assert!(
            visible,
            "a successful write must put the bytes in the real OS pipe before flush"
        );
        assert!(matches!(exited, Ok(Ok(status)) if status.success()));
        assert!(matches!(drained, Ok(Ok(_))));
        assert!(
            remaining
                .windows(b"ACP_ORIGINAL_STDOUT_STILL_OPEN".len())
                .any(|part| part == b"ACP_ORIGINAL_STDOUT_STILL_OPEN"),
            "retiring the duplicate must leave the original stdout open"
        );
    }

    fn pair(max_write: usize, fail_flush: bool) -> (StdioIo, UnixStream) {
        let (stream, peer) = UnixStream::pair().unwrap();
        (
            StdioIo::Probe(ProbeIo {
                stream,
                max_write,
                write_delay: Duration::ZERO,
                fail_flush,
                entered: None,
                panic_after_write: false,
            }),
            peer,
        )
    }

    fn open_probe(
        budget: &Arc<ContentBudget>,
        reaper: &'static Reaper,
        input: StdioIo,
        output: StdioIo,
    ) -> (BudgetedStdio, BudgetedStdio, Receipt) {
        open_with(
            budget,
            ServerLimits::default(),
            CancellationToken::new(),
            reaper,
            || Ok((input, output)),
            || Ok(()),
        )
        .unwrap()
    }

    fn settled(budget: &Arc<ContentBudget>, reaper: &'static Reaper, receipt: Receipt) {
        until(|| receipt.status().pending_directions == 0);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        assert!(runtime.block_on(reaper.shutdown_until(receipt.generation(), receipt.deadline())));
        receipt.joined();
        assert!(receipt.status().confirmed());
        assert_eq!(
            budget.snapshot().bytes,
            Receipt::bytes(),
            "the real observer still owns its exact paid receipt allocation"
        );
        drop(receipt);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    fn until(mut condition: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < end, "real stdio IO owner did not retire");
            std::thread::yield_now();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stdio_flush_with_real_output_progress_does_not_hit_idle_limit() {
        static OUTPUT_REAPER: Reaper = Reaper::new();
        let budget = ContentBudget::new(4, owner_bytes() * 2 + Receipt::bytes());
        let (input, input_peer) = pair(usize::MAX, false);
        let (mut output, mut output_peer) = pair(1, false);
        if let StdioIo::Probe(probe) = &mut output {
            probe.write_delay = Duration::from_millis(80);
        }
        let (input, output, receipt) = open_probe(&budget, &OUTPUT_REAPER, input, output);
        let mut writer =
            crate::sdk_transport::GatedWrite::new(output, crate::SdkTransportControl::new(1024))
                .with_output_idle(Duration::from_millis(400))
                .with_stdio_progress(receipt.clone());
        let start = Instant::now();
        let reader = tokio::task::spawn_blocking(move || -> io::Result<_> {
            output_peer.set_read_timeout(Some(Duration::from_secs(3)))?;
            let mut bytes = [0; 10];
            let mut observed = Vec::new();
            for byte in &mut bytes {
                output_peer.read_exact(std::slice::from_mut(byte))?;
                observed.push(Instant::now());
            }
            Ok((bytes, observed, output_peer))
        });
        let result = tokio::time::timeout(Duration::from_secs(3), async {
            writer.write_all(b"abcdefghij").await?;
            writer.flush().await
        })
        .await;
        let decision = Instant::now();
        drop(writer);
        drop(input);
        drop(input_peer);
        let observed = reader.await;
        let settled_budget = budget.clone();
        tokio::task::spawn_blocking(move || settled(&settled_budget, &OUTPUT_REAPER, receipt))
            .await
            .unwrap();
        let (bytes, observed, _output_peer) = observed.unwrap().unwrap();
        assert_eq!(&bytes, b"abcdefghij");
        assert!(decision.duration_since(start) > Duration::from_millis(400));
        assert!(
            observed.iter().filter(|time| **time < decision).count() >= 2,
            "the real peer must receive bytes before the flush finishes or fails"
        );
        assert!(
            observed
                .windows(2)
                .all(|pair| pair[1].duration_since(pair[0]) < Duration::from_millis(400)),
            "the peer must keep receiving output within the idle limit: {observed:?}"
        );
        assert!(
            matches!(result, Ok(Ok(()))),
            "flush must not time out while the real peer keeps receiving bytes: {result:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stdio_idle_timeout_retains_unfinished_physical_writer() {
        static OUTPUT_REAPER: Reaper = Reaper::new();
        let budget = ContentBudget::new(4, owner_bytes() * 2 + Receipt::bytes());
        let (input, input_peer) = pair(usize::MAX, false);
        let (mut output, mut output_peer) = pair(1, false);
        if let StdioIo::Probe(probe) = &mut output {
            probe.write_delay = Duration::from_millis(800);
        }
        let (input, output, receipt) = open_probe(&budget, &OUTPUT_REAPER, input, output);
        let mut writer =
            crate::sdk_transport::GatedWrite::new(output, crate::SdkTransportControl::new(1024))
                .with_output_idle(Duration::from_millis(150))
                .with_stdio_progress(receipt.clone());
        let reader = tokio::task::spawn_blocking(move || -> io::Result<_> {
            output_peer.set_read_timeout(Some(Duration::from_secs(3)))?;
            let mut byte = [0; 1];
            output_peer.read_exact(&mut byte)?;
            Ok((byte, output_peer))
        });
        let result = tokio::time::timeout(Duration::from_secs(3), async {
            writer.write_all(b"x").await?;
            writer.flush().await
        })
        .await;
        drop(writer);
        let output_pending = receipt.status().pending_output;
        drop(input);
        drop(input_peer);
        let received = reader.await;
        let settled_budget = budget.clone();
        tokio::task::spawn_blocking(move || settled(&settled_budget, &OUTPUT_REAPER, receipt))
            .await
            .unwrap();
        let (byte, _output_peer) = received.unwrap().unwrap();
        assert_eq!(&byte, b"x");
        assert!(
            matches!(result, Ok(Err(ref error)) if error.kind() == io::ErrorKind::TimedOut),
            "a genuine lack of physical progress must time out: {result:?}"
        );
        assert!(
            output_pending,
            "timeout must not pretend the physical writer has retired"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stdio_late_progress_cannot_turn_expired_flush_into_success() {
        static OUTPUT_REAPER: Reaper = Reaper::new();
        let budget = ContentBudget::new(4, owner_bytes() * 2 + Receipt::bytes());
        let (input, input_peer) = pair(usize::MAX, false);
        let (mut output, mut output_peer) = pair(1, false);
        if let StdioIo::Probe(probe) = &mut output {
            probe.write_delay = Duration::from_millis(350);
        }
        let (input, output, receipt) = open_probe(&budget, &OUTPUT_REAPER, input, output);
        let control = crate::SdkTransportControl::new(1024);
        control.bind_content_budget(budget.clone());
        let mut writer = crate::sdk_transport::GatedWrite::new(output, control)
            .with_output_idle(Duration::from_millis(150))
            .with_stdio_progress(receipt.clone());
        let reader = tokio::task::spawn_blocking(move || -> io::Result<_> {
            output_peer.set_read_timeout(Some(Duration::from_secs(3)))?;
            let mut byte = [0; 1];
            output_peer.read_exact(&mut byte)?;
            Ok((byte, Instant::now(), output_peer))
        });
        writer.write_all(b"x").await.unwrap();
        let started = Instant::now();
        let mut flush = Box::pin(writer.flush());
        let was_pending = futures::poll!(flush.as_mut()).is_pending();
        drop(flush);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let observed = reader.await;
        // Prove the underlying writer is already flushable before returning
        // to the guarded flush with its original, expired deadline.
        let underlying =
            tokio::time::timeout(Duration::from_secs(2), writer.inner_mut_for_test().flush()).await;
        let result = tokio::time::timeout(Duration::from_secs(2), writer.flush()).await;
        drop(writer);
        drop(input);
        drop(input_peer);
        let settled_budget = budget.clone();
        tokio::task::spawn_blocking(move || settled(&settled_budget, &OUTPUT_REAPER, receipt))
            .await
            .unwrap();
        let (byte, observed, _output_peer) = observed.unwrap().unwrap();
        assert_eq!(&byte, b"x");
        assert!(
            was_pending,
            "the initial flush must wait for the real writer"
        );
        assert!(observed.duration_since(started) > Duration::from_millis(150));
        assert!(
            matches!(underlying, Ok(Ok(()))),
            "the underlying physical flush must finish"
        );
        assert!(
            matches!(result, Ok(Err(ref error)) if error.kind() == io::ErrorKind::TimedOut),
            "late physical output must not turn an expired flush into success: {result:?}"
        );
    }

    #[test]
    fn stdio_stdout_open_failure_refunds_admission_and_allows_retry() {
        static RETRY: Reaper = Reaper::new();
        let budget = ContentBudget::new(4, owner_bytes() * 2 + Receipt::bytes());
        let error = open_with(
            &budget,
            ServerLimits::default(),
            CancellationToken::new(),
            &RETRY,
            || Err(io::Error::other("injected stdout duplication failure")),
            || Ok(()),
        )
        .err()
        .expect("stdout setup must fail");
        assert!(error.message.contains("stdio output unavailable"));
        assert_eq!(budget.snapshot().bytes, 0);
        let generation = {
            let queue = RETRY.queue.lock().unwrap();
            assert_eq!(queue.owners, 0);
            queue.generation
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        assert!(runtime
            .block_on(RETRY.shutdown_until(generation, Instant::now() + Duration::from_secs(3))));
        let (input, _input_peer) = pair(3, false);
        let (output, _output_peer) = pair(3, false);
        let (mut input, mut output, receipt) = open_probe(&budget, &RETRY, input, output);
        RETRY.push(input.owner.take().unwrap());
        RETRY.push(output.owner.take().unwrap());
        settled(&budget, &RETRY, receipt);
    }

    #[test]
    fn stdio_start_failure_returns_atomic_admission_and_allows_real_retry() {
        static RETRY: Reaper = Reaper::new();
        let budget = ContentBudget::new(4, owner_bytes() * 2 + Receipt::bytes());
        let error = open_with(
            &budget,
            ServerLimits::default(),
            CancellationToken::new(),
            &RETRY,
            || panic!("failed startup cannot create IO"),
            || {
                RETRY
                    .admit_with(|| Err(io::Error::other("injected thread creation failure")))
                    .map(|_| ())
            },
        )
        .err()
        .expect("startup must fail");
        assert!(error.message.contains("retirement worker unavailable"));
        assert_eq!(budget.snapshot().bytes, 0);
        assert!(RETRY.queue.lock().unwrap().handle.is_none());
        assert_eq!(RETRY.queue.lock().unwrap().owners, 0);
        // The retry creates the actual OS service thread rather than caching
        // the previous error. Submit real IO nodes to that real service.
        let (input, _input_peer) = pair(3, false);
        let (output, _output_peer) = pair(3, false);
        let (mut input, mut output, receipt) = open_probe(&budget, &RETRY, input, output);
        RETRY.push(input.owner.take().unwrap());
        RETRY.push(output.owner.take().unwrap());
        settled(&budget, &RETRY, receipt);
    }

    #[test]
    fn stdio_real_short_writes_repeated_flush_and_close_reuse_exact_admission() {
        static SHORT: Reaper = Reaper::new();
        let budget = ContentBudget::new(4, owner_bytes() * 2 + Receipt::bytes());
        let (input, _input_peer) = pair(3, false);
        let (output, mut peer) = pair(3, false);
        let (input, mut output, receipt) = open_probe(&budget, &SHORT, input, output);
        let admitted = budget.snapshot().bytes;
        assert_eq!(admitted, budget.snapshot().max_bytes);
        futures::executor::block_on(async {
            output.write_all(b"first actual short write").await.unwrap();
            output.flush().await.unwrap();
            assert_eq!(budget.snapshot().bytes, admitted);
            output
                .write_all(b"second actual short write")
                .await
                .unwrap();
            output.close().await.unwrap();
            output.close().await.unwrap();
            let error = output.write_all(b"closed").await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        });
        let mut bytes = [0u8; 49];
        // Two separately flushed writes, limited to at most three actual
        // UnixStream bytes per syscall; no mock AsyncWrite or fake receipts.
        peer.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"first actual short writesecond actual short write");
        assert_eq!(budget.snapshot().bytes, admitted);
        drop(output);
        until(|| budget.snapshot().bytes == owner_bytes() + Receipt::bytes());
        drop(input);
        settled(&budget, &SHORT, receipt);
    }

    #[test]
    fn stdio_actual_flush_error_reaches_caller_then_real_owner_retires() {
        static FLUSH: Reaper = Reaper::new();
        let budget = ContentBudget::new(4, owner_bytes() * 2 + Receipt::bytes());
        let (input, _input_peer) = pair(2, false);
        let (output, mut peer) = pair(2, true);
        let (input, mut output, receipt) = open_probe(&budget, &FLUSH, input, output);
        futures::executor::block_on(async {
            output.write_all(b"actual prefix").await.unwrap();
            let error = output.flush().await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Other);
            assert_eq!(error.to_string(), "actual probe flush failure");
        });
        let mut prefix = [0u8; 13];
        peer.read_exact(&mut prefix).unwrap();
        assert_eq!(&prefix, b"actual prefix");
        drop((input, output));
        until(|| receipt.status().pending_directions == 0);
        assert!(
            receipt.status().io_failed,
            "retired IO error is not operation success"
        );
        settled(&budget, &FLUSH, receipt);
    }

    #[test]
    fn stdio_unknown_retirement_panic_keeps_actual_blocked_owner_and_other_io_progresses() {
        static PANIC_REAPER: Reaper = Reaper::new();
        let budget = ContentBudget::new(4, owner_bytes() * 2 + Receipt::bytes());
        static ENTERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let (mut input, mut input_peer) = pair(3, false);
        if let StdioIo::Probe(probe) = &mut input {
            probe.entered = Some(&ENTERED);
        }
        let (output, _output_peer) = pair(3, false);
        let (mut input, mut output, receipt) = open_probe(&budget, &PANIC_REAPER, input, output);
        let mut byte = [0u8; 1];
        let mut context = Context::from_waker(futures::task::noop_waker_ref());
        assert!(Pin::new(&mut input)
            .poll_read(&mut context, &mut byte)
            .is_pending());
        until(|| ENTERED.load(Ordering::Acquire));
        let mut failed = input.owner.take().unwrap();
        // Panic AFTER the real poll_stop has closed its outer endpoint and
        // observed Pending on the real, physically blocked IO worker.
        failed.node_mut().panic_after_pending = true;
        PANIC_REAPER.push(failed);
        PANIC_REAPER.push(output.owner.take().unwrap());
        // PaidIo refunds its credit before DirectionCompletion clears the
        // output bit. The budget alone cannot confirm output retirement.
        until(|| {
            PANIC_REAPER.panics.load(Ordering::Acquire) == 1 && !receipt.status().pending_output
        });
        assert_eq!(
            budget.snapshot().bytes,
            owner_bytes() + Receipt::bytes(),
            "panic is not proof of actual blocking read exit"
        );
        let status = receipt.status();
        assert!(status.failed_input && status.pending_input);
        assert_eq!(status.failed_directions, 1);
        assert_eq!(status.pending_directions, 1);
        // The production recovery path requeues the same pipe after its
        // pending poll panicked; no reconstruction/new worker is needed.
        PANIC_REAPER.retry(&receipt);
        until(|| receipt.status().failed_directions == 0);
        assert_eq!(receipt.status().pending_directions, 1);
        input_peer.write_all(b"x").unwrap();
        drop(input_peer);
        settled(&budget, &PANIC_REAPER, receipt);
    }
    #[test]
    fn stdio_real_worker_panic_becomes_io_error_and_preserves_actual_retirement() {
        static WORKER_PANIC: Reaper = Reaper::new();
        let budget = ContentBudget::new(4, owner_bytes() * 2 + Receipt::bytes());
        let (input, _input_peer) = pair(3, false);
        let (mut output, mut peer) = pair(3, false);
        if let StdioIo::Probe(probe) = &mut output {
            probe.panic_after_write = true;
        }
        let (input, mut output, receipt) = open_probe(&budget, &WORKER_PANIC, input, output);
        futures::executor::block_on(async {
            output
                .write_all(b"actual worker write before panic")
                .await
                .unwrap();
            assert_eq!(
                output.flush().await.unwrap_err().kind(),
                io::ErrorKind::Other
            );
        });
        let mut prefix = [0; 3];
        peer.read_exact(&mut prefix).unwrap();
        assert_eq!(&prefix, b"act");
        drop((input, output));
        let mut byte = [0; 1];
        assert_eq!(peer.read(&mut byte).unwrap(), 0);
        until(|| receipt.status().pending_directions == 0);
        assert!(receipt.status().io_failed);
        assert_eq!(receipt.status().failed_directions, 0);
        assert_eq!(WORKER_PANIC.panics.load(Ordering::Acquire), 0);
        settled(&budget, &WORKER_PANIC, receipt);
    }
    #[test]
    fn stdio_outer_thread_panic_keeps_the_original_blocked_io_owner_paid() {
        static OUTER: Reaper = Reaper::new();
        static ENTERED: AtomicBool = AtomicBool::new(false);
        let budget = ContentBudget::new(4, owner_bytes() * 2 + Receipt::bytes());
        let (mut input, mut peer) = pair(3, false);
        if let StdioIo::Probe(probe) = &mut input {
            probe.entered = Some(&ENTERED);
        }
        let (output, _output_peer) = pair(3, false);
        let (mut input, output, receipt) = open_probe(&budget, &OUTER, input, output);
        let mut byte = [0; 1];
        let mut context = Context::from_waker(futures::task::noop_waker_ref());
        assert!(Pin::new(&mut input)
            .poll_read(&mut context, &mut byte)
            .is_pending());
        until(|| ENTERED.load(Ordering::Acquire));
        drop(output);
        until(|| receipt.status().pending_directions == 1);
        OUTER
            .panic_outer_after_pending
            .store(true, Ordering::Release);
        drop(input);
        until(|| {
            OUTER
                .queue
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .handle
                .as_ref()
                .unwrap()
                .is_finished()
        });
        let retained = budget.snapshot().bytes;
        let pending = receipt.status().pending_directions;
        // A single half-close unblocks the reader. Sending a byte first lets
        // the reader exit before shutdown, which fails with ENOTCONN on Darwin.
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        if pending != 0 {
            // The repaired implementation will resume the retained IO owner.
            OUTER.retry(&receipt);
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let _ = runtime.block_on(OUTER.shutdown_until(receipt.generation(), receipt.deadline()));
        let eof = peer.read(&mut byte);
        eprintln!(
            "outer_panic_partial retained_bytes={retained} pending_directions={pending} actual_fd_read={eof:?}"
        );
        assert_eq!(
            eof.unwrap(),
            0,
            "the original actual owner still requires approved recovery"
        );
        drop(receipt);
        assert_eq!(
            retained,
            owner_bytes() + Receipt::bytes(),
            "outer unwind cannot refund a still physically blocked pipe/job"
        );
        assert_eq!(pending, 1, "thread panic is not actual input completion");
        assert_eq!(budget.snapshot().bytes, 0);
    }
    #[test]
    fn stdio_outer_panic_late_output_drains_accepted_bytes_while_input_stays_paid() {
        static OUTER: Reaper = Reaper::new();
        static ENTERED: AtomicBool = AtomicBool::new(false);
        let budget = ContentBudget::new(4, owner_bytes() * 2 + Receipt::bytes());
        let (mut input, mut input_peer) = pair(3, false);
        if let StdioIo::Probe(probe) = &mut input {
            probe.entered = Some(&ENTERED);
        }
        let (mut output, mut output_peer) = pair(3, false);
        let StdioIo::Probe(probe) = &mut output else {
            unreachable!();
        };
        // Fill the actual socket so accepted output cannot physically finish
        // until the peer reads. No timer or fabricated writer completion.
        let filler = [0xee; 4096];
        probe.stream.set_nonblocking(true).unwrap();
        let mut filled = 0;
        loop {
            match probe.stream.write(&filler) {
                Ok(count) => filled += count,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => panic!("failed to fill real output socket: {err}"),
            }
        }
        assert!(filled > 0);
        probe.stream.set_nonblocking(false).unwrap();

        let (mut input, mut output, receipt) = open_probe(&budget, &OUTER, input, output);
        let mut byte = [0; 1];
        let mut context = Context::from_waker(futures::task::noop_waker_ref());
        assert!(Pin::new(&mut input)
            .poll_read(&mut context, &mut byte)
            .is_pending());
        until(|| ENTERED.load(Ordering::Acquire));
        let payload = b"accepted before actual observer failure";
        futures::executor::block_on(output.write_all(payload)).unwrap();
        OUTER
            .panic_outer_after_pending
            .store(true, Ordering::Release);
        drop(input);
        until(|| {
            OUTER
                .queue
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .handle
                .as_ref()
                .unwrap()
                .is_finished()
        });
        output_peer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        drop(output);
        assert_eq!(
            budget.snapshot().bytes,
            owner_bytes() * 2 + Receipt::bytes()
        );
        assert_eq!(receipt.status().pending_directions, 2);
        let mut observed = Vec::new();
        output_peer.read_to_end(&mut observed).unwrap();
        assert!(observed[..filled].iter().all(|byte| *byte == 0xee));
        assert_eq!(&observed[filled..], payload);
        until(|| receipt.status().pending_directions == 1);
        assert!(receipt.status().pending_input);
        assert_eq!(budget.snapshot().bytes, owner_bytes() + Receipt::bytes());

        input_peer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        input_peer.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(input_peer.read(&mut byte).unwrap(), 0);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        assert!(!runtime.block_on(OUTER.shutdown_until(receipt.generation(), receipt.deadline())));
        let status = receipt.status();
        assert_eq!(status.pending_directions, 0);
        assert_eq!(status.failed_directions, 0);
        assert!(status.retirement_thread_failed);
        assert!(!status.retirement_thread_joined);
        assert!(!status.confirmed());
        assert_eq!(budget.snapshot().bytes, Receipt::bytes());
        drop(receipt);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stdio_concurrent_shutdown_waits_for_the_actual_join_window() {
        static SERVICE: Reaper = Reaper::new();
        static GATE: JoinGate = JoinGate::new();
        struct Release;
        impl Drop for Release {
            fn drop(&mut self) {
                GATE.release();
            }
        }
        let _release = Release;
        *SERVICE.join_gate.lock().unwrap() = Some(&GATE);
        let budget = ContentBudget::new(4, owner_bytes() * 2 + Receipt::bytes());
        let (input, _input_peer) = pair(3, false);
        let (output, mut peer) = pair(3, false);
        let (input, mut output, receipt) = open_probe(&budget, &SERVICE, input, output);
        output.write_all(b"real join gate").await.unwrap();
        output.flush().await.unwrap();
        let mut actual = [0; 14];
        peer.read_exact(&mut actual).unwrap();
        assert_eq!(&actual, b"real join gate");
        drop((input, output));
        until(|| receipt.status().pending_directions == 0);
        let generation = receipt.generation();
        let deadline = receipt.deadline();
        let first = tokio::spawn(SERVICE.shutdown_until(generation, deadline));
        tokio::time::timeout(Duration::from_secs(5), async {
            while !GATE.entered.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(SERVICE.queue.lock().unwrap().joining);
        assert!(SERVICE.queue.lock().unwrap().handle.is_none());
        let mut second = tokio::spawn(SERVICE.shutdown_until(generation, deadline));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut second)
                .await
                .is_err(),
            "a temporarily absent handle is not an actual completed join"
        );
        GATE.release();
        assert!(first.await.unwrap());
        assert!(second.await.unwrap());
        receipt.joined();
        assert!(receipt.status().confirmed());
        drop(receipt);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stdio_concurrent_receipt_waiters_observe_the_same_physical_exit() {
        static SERVICE: Reaper = Reaper::new();
        static ENTERED: AtomicBool = AtomicBool::new(false);
        let budget = ContentBudget::new(4, owner_bytes() * 2 + Receipt::bytes());
        let (mut input, peer) = pair(3, false);
        if let StdioIo::Probe(probe) = &mut input {
            probe.entered = Some(&ENTERED);
        }
        let (output, _output_peer) = pair(3, false);
        let (mut input, output, receipt) = open_probe(&budget, &SERVICE, input, output);
        let mut byte = [0; 1];
        let mut context = Context::from_waker(futures::task::noop_waker_ref());
        assert!(Pin::new(&mut input)
            .poll_read(&mut context, &mut byte)
            .is_pending());
        until(|| ENTERED.load(Ordering::Acquire));
        drop((input, output));
        until(|| receipt.status().pending_directions == 1);
        assert!(receipt.status().pending_input);
        assert!(!receipt.status().pending_output);
        let deadline = receipt.recorded_deadline().unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(receipt.recorded_deadline(), Some(deadline));
        let first_receipt = receipt.clone();
        let second_receipt = receipt.clone();
        let first = tokio::spawn(async move { first_receipt.wait().await });
        let second = tokio::spawn(async move { second_receipt.wait().await });
        assert!(!first.is_finished());
        assert!(!second.is_finished());
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(1), first)
            .await
            .unwrap()
            .unwrap());
        assert!(tokio::time::timeout(Duration::from_secs(1), second)
            .await
            .unwrap()
            .unwrap());
        assert_eq!(
            receipt.recorded_deadline(),
            Some(deadline),
            "late observation cannot create another 30 seconds"
        );
        assert!(
            SERVICE
                .shutdown_until(receipt.generation(), receipt.deadline())
                .await
        );
        receipt.joined();
        assert!(receipt.status().confirmed());
        assert_eq!(budget.snapshot().bytes, Receipt::bytes());
        drop(receipt);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn stdio_next_actual_thread_generation_starts_with_owners_and_stop_linearized() {
        static SERVICE: Reaper = Reaper::new();
        let budget = ContentBudget::new(4, owner_bytes() * 2 + Receipt::bytes());
        let (input, _peer) = pair(3, false);
        let (output, _peer2) = pair(3, false);
        let (input, output, receipt) = open_probe(&budget, &SERVICE, input, output);
        let previous = receipt.generation();
        drop((input, output));
        settled(&budget, &SERVICE, receipt);
        let (input, _peer) = pair(3, false);
        let (output, mut peer2) = pair(3, false);
        let (input, mut output, receipt) = open_probe(&budget, &SERVICE, input, output);
        assert!(receipt.generation() > previous);
        assert_eq!(SERVICE.queue.lock().unwrap().owners, 2);
        assert!(!SERVICE.stop.0.load(Ordering::Acquire));
        futures::executor::block_on(async {
            output.write_all(b"actual next generation").await.unwrap();
            output.flush().await.unwrap();
        });
        let mut actual = [0; 22];
        peer2.read_exact(&mut actual).unwrap();
        assert_eq!(&actual, b"actual next generation");
        drop((input, output));
        settled(&budget, &SERVICE, receipt);
    }
}
