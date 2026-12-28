//! Private support for stdio_budget_accounting.rs; no production accounting is
//! replaced or manually funded here.

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicIsize, AtomicPtr, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use acp::{
    AcpServerOptions, Gateway, ServerLimits, SessionStorageLayout, ShellSessionFactory,
    WorkspaceProfile,
};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

// Cargo.lock's blocking 1.7.0 uses piper 0.2.5 with this default capacity in
// both Unblock::poll_read and Unblock::poll_write. Other source buffers in this
// probe are tiny, and the client fixture lives in a different process.
const PIPE_BYTES: usize = 8 * 1024 * 1024;
const FRAME_BYTES: usize = 128 * 1024 * 1024;
const CONTENT_BYTES: usize = 512 * 1024 * 1024;
const CHILD_ENV: &str = "ACP_STDIO_BUDGET_CHILD_SCENARIO";
const DIRECTORY_ENV: &str = "ACP_STDIO_BUDGET_CHILD_DIRECTORY";
const DEADLINE: Duration = Duration::from_secs(10);
const PROCESS_DEADLINE: Duration = Duration::from_secs(20);
static LIVE_PIPE_LAYOUTS: AtomicIsize = AtomicIsize::new(0);
static OBSERVED_BUDGET: AtomicPtr<protocol::ContentBudget> = AtomicPtr::new(std::ptr::null_mut());
static UNPAID_ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

fn observe_new_pipe() {
    let count = LIVE_PIPE_LAYOUTS.fetch_add(1, Ordering::SeqCst) + 1;
    let pointer = OBSERVED_BUDGET.load(Ordering::SeqCst);
    if !pointer.is_null() {
        // The child keeps its actual Arc alive from registration until every
        // pipe has deallocated; snapshot only locks the ledger, no allocation.
        let bytes = unsafe { &*pointer }.snapshot().bytes;
        if bytes < usize::try_from(count).unwrap() * PIPE_BYTES {
            UNPAID_ALLOCATIONS.fetch_add(1, Ordering::SeqCst);
        }
    }
}

pub struct AllocationWitness;

unsafe impl GlobalAlloc for AllocationWitness {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() && is_pipe_layout(layout.size(), layout.align()) {
            observe_new_pipe();
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
        if is_pipe_layout(layout.size(), layout.align()) {
            LIVE_PIPE_LAYOUTS.fetch_sub(1, Ordering::SeqCst);
        }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let output = unsafe { System.realloc(pointer, layout, size) };
        if !output.is_null() {
            if is_pipe_layout(layout.size(), layout.align()) {
                LIVE_PIPE_LAYOUTS.fetch_sub(1, Ordering::SeqCst);
            }
            if is_pipe_layout(size, layout.align()) {
                observe_new_pipe();
            }
        }
        output
    }
}

fn is_pipe_layout(size: usize, alignment: usize) -> bool {
    size == PIPE_BYTES && alignment == 1
}

#[derive(Clone, Copy, Debug)]
pub enum Scenario {
    ReaderEof,
    ReaderDrop,
    WriterEof,
    WriterDrop,
    WriterFlush,
    WriterError,
    InsufficientBudget,
}

impl Scenario {
    fn name(self) -> &'static str {
        match self {
            Self::ReaderEof => "reader-eof",
            Self::ReaderDrop => "reader-drop",
            Self::WriterEof => "writer-eof",
            Self::WriterDrop => "writer-drop",
            Self::WriterFlush => "writer-flush",
            Self::WriterError => "writer-error",
            Self::InsufficientBudget => "insufficient-budget",
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "reader-eof" => Self::ReaderEof,
            "reader-drop" => Self::ReaderDrop,
            "writer-eof" => Self::WriterEof,
            "writer-drop" => Self::WriterDrop,
            "writer-flush" => Self::WriterFlush,
            "writer-error" => Self::WriterError,
            "insufficient-budget" => Self::InsufficientBudget,
            _ => panic!("unknown stdio probe scenario"),
        }
    }

    fn writes(self) -> bool {
        matches!(
            self,
            Self::WriterEof | Self::WriterDrop | Self::WriterFlush | Self::WriterError
        )
    }

    fn drops_waiter(self) -> bool {
        matches!(self, Self::ReaderDrop | Self::WriterDrop)
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Snapshot {
    stage: String,
    live_pipe_blocks: usize,
    live_pipe_bytes: usize,
    content_bytes: usize,
    content_items: usize,
    baseline_content_bytes: usize,
    max_content_bytes: usize,
    frame_bytes: usize,
    accepted_wire_bytes: Option<usize>,
    queued_wire_bytes: Option<usize>,
    transport_ended: Option<bool>,
    serve_finished: bool,
    unpaid_allocations: usize,
    serve_error: Option<String>,
}

#[derive(Debug)]
pub struct Observation {
    scenario: &'static str,
    snapshots: Vec<Snapshot>,
}

// Saturate the actual OS pipe while its parent deliberately does not read.
// The helper restores the original flags before the Gateway starts or sends
// its next response. Spaces are valid leading JSON whitespace in the capture.
fn fill_stdout_pipe() {
    let script = r#"
import fcntl, os
old = fcntl.fcntl(1, fcntl.F_GETFL)
try:
    fcntl.fcntl(1, fcntl.F_SETFL, old | os.O_NONBLOCK)
    for size in (8192, 1024, 256, 1):
        while True:
            try:
                os.write(1, b' ' * size)
            except BlockingIOError:
                break
finally:
    fcntl.fcntl(1, fcntl.F_SETFL, old)
"#;
    let status = Command::new("python3")
        .args(["-c", script])
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .status()
        .expect("start real stdout pipe filler");
    assert!(status.success(), "stdout pipe filler must exit cleanly");
}

fn live_blocks(baseline: isize) -> usize {
    usize::try_from(LIVE_PIPE_LAYOUTS.load(Ordering::SeqCst) - baseline)
        .expect("the isolated probe must not destroy a pre-existing pipe allocation")
}

async fn until(mut condition: impl FnMut() -> bool, description: &str) {
    tokio::time::timeout(DEADLINE, async {
        while !condition() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("stdio probe did not reach {description}"));
}

fn save_snapshot(directory: &Path, snapshot: &Snapshot) {
    let temporary = directory.join(format!("{}.pending", snapshot.stage));
    let complete = directory.join(format!("{}.json", snapshot.stage));
    let file = std::fs::File::create(&temporary).unwrap();
    serde_json::to_writer(file, snapshot).unwrap();
    std::fs::rename(temporary, complete).unwrap();
}

pub fn run_child() {
    let scenario =
        Scenario::parse(&std::env::var(CHILD_ENV).expect("parent supplies the child scenario"));
    let directory = PathBuf::from(
        std::env::var_os(DIRECTORY_ENV).expect("parent supplies a sideband directory"),
    );
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async move {
        let workspace = directory.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let storage = SessionStorageLayout {
            root: directory.join("state"),
        };
        std::fs::create_dir_all(&storage.root).unwrap();
        let mut limits = ServerLimits::default();
        assert_eq!(limits.frame_bytes, FRAME_BYTES);
        assert_eq!(limits.content_resource_bytes, CONTENT_BYTES);
        if matches!(scenario, Scenario::WriterError) {
            limits.cleanup_soft = Duration::from_millis(50);
            limits.cleanup_hard = Duration::from_millis(200);
        }
        if matches!(scenario, Scenario::InsufficientBudget) {
            limits.content_resource_bytes = PIPE_BYTES * 2 - 1;
        }
        let gateway = Gateway::new(
            Arc::new(
                ShellSessionFactory::new(storage.clone())
                    .with_sampler_factory(|| sampler::scripted_handle(Vec::new()).0),
            ),
            AcpServerOptions {
                limits,
                storage,
                workspace: WorkspaceProfile {
                    namespace: "local".into(),
                    writable_roots: vec![],
                },
                shutdown: CancellationToken::new(),
            },
        );
        // This public binding returns the existing gateway's actual budget.
        // It neither creates a second ContentBudget nor manually reserves pipe
        // credit. Drop the unused real binding before taking the baseline.
        let (start, bindings) = gateway.open_inputs(workspace).unwrap();
        let budget = Arc::clone(&bindings.content_budget);
        drop((start, bindings));
        assert_eq!(budget.snapshot().max_bytes, limits.content_resource_bytes);
        assert_eq!(gateway.content_bytes(), budget.snapshot().bytes);
        let baseline_bytes = budget.snapshot().bytes;
        let baseline_blocks = LIVE_PIPE_LAYOUTS.load(Ordering::SeqCst);
        OBSERVED_BUDGET.store(Arc::as_ptr(&budget).cast_mut(), Ordering::SeqCst);
        if matches!(scenario, Scenario::InsufficientBudget) {
            let error = tokio::time::timeout(DEADLINE, gateway.serve_stdio())
                .await
                .unwrap()
                .unwrap_err();
            assert!(error.message.contains("content budget exceeded"));
            assert_eq!(
                live_blocks(baseline_blocks),
                0,
                "failed admission must not allocate even one pipe"
            );
            assert_eq!(
                budget.snapshot().bytes,
                baseline_bytes,
                "atomic admission must leave no partial credit"
            );
            drop(gateway);
            assert_eq!(budget.snapshot().bytes, 0);
            assert_eq!(UNPAID_ALLOCATIONS.load(Ordering::SeqCst), 0);
            OBSERVED_BUDGET.store(std::ptr::null_mut(), Ordering::SeqCst);
            save_snapshot(
                &directory,
                &Snapshot {
                    stage: "final".into(),
                    live_pipe_blocks: 0,
                    live_pipe_bytes: 0,
                    content_bytes: budget.snapshot().bytes,
                    content_items: budget.snapshot().items,
                    baseline_content_bytes: baseline_bytes,
                    max_content_bytes: limits.content_resource_bytes,
                    frame_bytes: limits.frame_bytes,
                    accepted_wire_bytes: None,
                    queued_wire_bytes: None,
                    transport_ended: None,
                    serve_finished: true,
                    unpaid_allocations: UNPAID_ALLOCATIONS.load(Ordering::SeqCst),
                    serve_error: None,
                },
            );
            return;
        }
        if scenario.writes() && !matches!(scenario, Scenario::WriterError) {
            fill_stdout_pipe();
        }
        let control = gateway.control();
        let serving_gateway = gateway.clone();
        // Exactly the production adapter: real std::io stdin/stdout and its
        // blocking::Unblock instances are constructed by serve_stdio itself.
        let serve = tokio::spawn(async move { serving_gateway.serve_stdio().await });
        until(
            || live_blocks(baseline_blocks) == 1,
            "the actual input pipe allocation",
        )
        .await;
        let snapshot = |stage: &str, finished: bool| {
            let live_pipe_blocks = live_blocks(baseline_blocks);
            let state = budget.snapshot();
            assert_eq!(gateway.content_bytes(), state.bytes);
            let wire = control.snapshot();
            Snapshot {
                stage: stage.into(),
                live_pipe_blocks,
                live_pipe_bytes: live_pipe_blocks * PIPE_BYTES,
                content_bytes: state.bytes,
                content_items: state.items,
                baseline_content_bytes: baseline_bytes,
                max_content_bytes: state.max_bytes,
                frame_bytes: limits.frame_bytes,
                accepted_wire_bytes: Some(wire.wrapper_accepted_bytes),
                queued_wire_bytes: Some(wire.internal_queued_bytes),
                transport_ended: Some(control.termination().is_some()),
                serve_finished: finished,
                unpaid_allocations: UNPAID_ALLOCATIONS.load(Ordering::SeqCst),
                serve_error: None,
            }
        };
        save_snapshot(&directory, &snapshot("input-live", serve.is_finished()));
        if scenario.writes() && !matches!(scenario, Scenario::WriterError) {
            until(
                || {
                    live_blocks(baseline_blocks) == 2
                        && control.snapshot().wrapper_accepted_bytes > 0
                },
                "the separate output pipe holding actual initialized response bytes",
            )
            .await;
            assert!(!serve.is_finished());
            assert!(
                control.termination().is_none(),
                "the blocked physical writer has not closed"
            );
            assert!(
                control
                    .response_flush(&agent_client_protocol::response_admit_key(
                        &agent_client_protocol::schema::v1::RequestId::Number(1),
                    ))
                    .is_none(),
                "the full OS pipe cannot confirm the first response"
            );
            save_snapshot(&directory, &snapshot("output-live", false));
        }
        if matches!(scenario, Scenario::WriterError) {
            let error = tokio::time::timeout(DEADLINE, serve)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
            // The parent still holds stdin open. Confirm physical retirement
            // independently of the transport error returned to serve's caller.
            let status = gateway.stdio_cleanup_status().unwrap();
            assert!(status.confirmed(), "{status:?}");
            assert_eq!(live_blocks(baseline_blocks), 0);
            let mut state = snapshot("after-output-error", true);
            state.serve_error = Some(error.message);
            save_snapshot(&directory, &state);
            until(
                || directory.join("release-io").exists(),
                "parent acknowledgement after confirmed retirement",
            )
            .await;
        } else if matches!(scenario, Scenario::WriterFlush) {
            until(
                || directory.join("release-first-output").exists(),
                "first physical flush",
            )
            .await;
            until(
                || {
                    live_blocks(baseline_blocks) == 1
                        && control
                            .response_flush(&agent_client_protocol::response_admit_key(
                                &agent_client_protocol::schema::v1::RequestId::Number(1),
                            ))
                            .is_some()
                },
                "first output pipe retired after real flush",
            )
            .await;
            assert!(!serve.is_finished());
            save_snapshot(&directory, &snapshot("first-flushed", false));
            until(
                || directory.join("first-drain-stopped").exists(),
                "the first stdout reader to stop",
            )
            .await;
            fill_stdout_pipe();
            save_snapshot(&directory, &snapshot("second-ready", false));
            until(
                || {
                    live_blocks(baseline_blocks) == 2
                        && control.snapshot().wrapper_accepted_bytes > 0
                },
                "new output pipe reusing original stdio credit",
            )
            .await;
            assert!(
                control
                    .response_flush(&agent_client_protocol::response_admit_key(
                        &agent_client_protocol::schema::v1::RequestId::Number(2),
                    ))
                    .is_none(),
                "the full OS pipe cannot confirm the second response"
            );
            save_snapshot(&directory, &snapshot("second-output-live", false));
            until(
                || directory.join("stdin-closed").exists(),
                "real stdin EOF for second output",
            )
            .await;
            until(
                || live_blocks(baseline_blocks) == 1,
                "second output blocked after input EOF",
            )
            .await;
            save_snapshot(&directory, &snapshot("after-eof", false));
            until(
                || directory.join("release-io").exists(),
                "second stdout pipe drain",
            )
            .await;
            tokio::time::timeout(DEADLINE, serve)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        } else if scenario.drops_waiter() {
            until(
                || directory.join("drop-serve").exists(),
                "the explicit caller-drop command",
            )
            .await;
            serve.abort();
            assert!(serve.await.unwrap_err().is_cancelled());
            assert!(
                live_blocks(baseline_blocks) >= 1,
                "a real IO worker still owns the pipe after its async caller is dropped"
            );
            if scenario.writes() {
                assert!(
                    control.termination().is_none(),
                    "future Drop cannot fabricate physical completion"
                );
            }
            save_snapshot(&directory, &snapshot("after-drop", true));
            until(
                || directory.join("release-io").exists(),
                "real IO release after caller Drop",
            )
            .await;
            if scenario.writes() {
                // Keep actual stdin open and blocked. The independent output
                // job must retire on the same fair service before input EOF.
                until(
                    || {
                        live_blocks(baseline_blocks) == 1
                            && budget.snapshot().bytes < PIPE_BYTES * 2
                    },
                    "output retirement while the separate input worker stays blocked",
                )
                .await;
                assert!(budget.snapshot().bytes >= PIPE_BYTES);
                save_snapshot(&directory, &snapshot("output-retired-input-blocked", true));
            }
        } else if scenario.writes() {
            until(
                || directory.join("stdin-closed").exists(),
                "the parent closing actual stdin",
            )
            .await;
            // Input Unblock transitions to Idle after real read(0), destroying
            // its pipe. The independent output remains blocked by the full OS pipe.
            until(
                || live_blocks(baseline_blocks) == 1,
                "input EOF while the real output pipe remains owned",
            )
            .await;
            assert!(!serve.is_finished());
            assert!(control.termination().is_none());
            save_snapshot(&directory, &snapshot("after-eof", false));
            until(
                || directory.join("release-io").exists(),
                "the actual stdout pipe drain",
            )
            .await;
            tokio::time::timeout(DEADLINE, serve)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        } else {
            tokio::time::timeout(DEADLINE, serve)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
        until(
            || live_blocks(baseline_blocks) == 0,
            "the actual last pipe deallocation",
        )
        .await;
        drop(control);
        drop(gateway);
        until(
            || budget.snapshot().bytes == 0 && budget.snapshot().items == 0,
            "release after every actual gateway and IO owner is gone",
        )
        .await;
        save_snapshot(
            &directory,
            &Snapshot {
                stage: "final".into(),
                live_pipe_blocks: live_blocks(baseline_blocks),
                live_pipe_bytes: live_blocks(baseline_blocks) * PIPE_BYTES,
                content_bytes: budget.snapshot().bytes,
                content_items: budget.snapshot().items,
                baseline_content_bytes: baseline_bytes,
                max_content_bytes: budget.snapshot().max_bytes,
                frame_bytes: limits.frame_bytes,
                // These owners have been dropped; do not invent final wire
                // counters or a physical termination result for the observer.
                accepted_wire_bytes: None,
                queued_wire_bytes: None,
                transport_ended: None,
                serve_finished: true,
                unpaid_allocations: UNPAID_ALLOCATIONS.load(Ordering::SeqCst),
                serve_error: None,
            },
        );
        OBSERVED_BUDGET.store(std::ptr::null_mut(), Ordering::SeqCst);
    });
}

struct ProbeProcess {
    child: Child,
    input: Option<ChildStdin>,
    output: Option<JoinHandle<Vec<u8>>>,
    partial_output: Option<JoinHandle<(ChildStdout, Vec<u8>)>>,
    raw_output: Option<ChildStdout>,
    errors: Option<JoinHandle<Vec<u8>>>,
    directory: PathBuf,
}

impl Drop for ProbeProcess {
    fn drop(&mut self) {
        drop(self.input.take());
        let _ = std::fs::write(self.directory.join("release-io"), []);
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(output) = self.output.take() {
            let _ = output.join();
        }
        if let Some(output) = self.partial_output.take() {
            let _ = output.join();
        }
        if let Some(errors) = self.errors.take() {
            let _ = errors.join();
        }
    }
}

fn start_output_drain(process: &mut ProbeProcess, mut prefix: Vec<u8>) {
    let mut stdout = process.raw_output.take().expect("stdout reader");
    process.output = Some(std::thread::spawn(move || {
        stdout.read_to_end(&mut prefix).unwrap();
        prefix
    }));
}

fn start_first_output_drain(process: &mut ProbeProcess) {
    let mut stdout = process.raw_output.take().expect("stdout reader");
    process.partial_output = Some(std::thread::spawn(move || {
        let mut seen = Vec::new();
        let mut bytes = [0u8; 4096];
        loop {
            let count = stdout.read(&mut bytes).unwrap();
            if count == 0 {
                break;
            }
            seen.extend_from_slice(&bytes[..count]);
            if let Some(id) = seen
                .windows(b"\"id\":1".len())
                .position(|part| part == b"\"id\":1")
            {
                if seen[id..].contains(&b'\n') {
                    break;
                }
            }
        }
        (stdout, seen)
    }));
}

fn marker(directory: &Path, name: &str) {
    std::fs::write(directory.join(name), []).unwrap();
}

fn receive_snapshot(process: &mut ProbeProcess, name: &str, deadline: Instant) -> Snapshot {
    let path = process.directory.join(format!("{name}.json"));
    loop {
        if path.exists() {
            return serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        }
        if let Some(status) = process.child.try_wait().unwrap() {
            let errors = process.errors.take().unwrap().join().unwrap();
            panic!(
                "stdio probe {} exited {status} before {name}; artifacts={}; stderr={}",
                process.child.id(),
                process.directory.display(),
                String::from_utf8_lossy(&errors)
            );
        }
        assert!(
            Instant::now() < deadline,
            "stdio probe exceeded its hard deadline waiting for {name}; artifacts={}",
            process.directory.display()
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

pub fn run_case(scenario: Scenario) -> Observation {
    let home = tempfile::Builder::new()
        .prefix("acp-stdio-budget-")
        .tempdir()
        .unwrap();
    let directory = home.path().to_path_buf();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "stdio_budget_probe_process",
            "--ignored",
            "--nocapture",
        ])
        .env(CHILD_ENV, scenario.name())
        .env(DIRECTORY_ENV, &directory)
        .env("HOME", &directory)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let input = child.stdin.take();
    // Establish kill/wait ownership before creating capture threads. Even a
    // capture-thread startup panic must not strand a real stdin reader child.
    let mut process = ProbeProcess {
        child,
        input,
        output: None,
        partial_output: None,
        raw_output: None,
        errors: None,
        directory,
    };
    let stdout = process.child.stdout.take().unwrap();
    let mut stderr = process.child.stderr.take().unwrap();
    process.raw_output = Some(stdout);
    if !scenario.writes() {
        start_output_drain(&mut process, Vec::new());
    }
    process.errors = Some(std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).unwrap();
        bytes
    }));
    let deadline = Instant::now() + PROCESS_DEADLINE;
    let mut snapshots = if matches!(scenario, Scenario::InsufficientBudget) {
        Vec::new()
    } else {
        vec![receive_snapshot(&mut process, "input-live", deadline)]
    };
    if matches!(scenario, Scenario::WriterError) {
        drop(process.raw_output.take()); // Close the actual pipe reader: real EPIPE.
    }
    if scenario.writes() {
        process.input.as_mut().unwrap().write_all(br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":2,"info":{"name":"stdio-budget-probe","version":"0"},"capabilities":{}}}
"#).unwrap();
        process.input.as_mut().unwrap().flush().unwrap();
        if !matches!(scenario, Scenario::WriterError) {
            snapshots.push(receive_snapshot(&mut process, "output-live", deadline));
        }
    }
    if matches!(scenario, Scenario::WriterError) {
        snapshots.push(receive_snapshot(
            &mut process,
            "after-output-error",
            deadline,
        ));
        drop(process.input.take());
        marker(&process.directory, "release-io");
    } else if matches!(scenario, Scenario::WriterFlush) {
        marker(&process.directory, "release-first-output");
        start_first_output_drain(&mut process);
        snapshots.push(receive_snapshot(&mut process, "first-flushed", deadline));
        while !process.partial_output.as_ref().unwrap().is_finished() {
            assert!(
                Instant::now() < deadline,
                "first stdout drain did not finish"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        let (stdout, prefix) = process.partial_output.take().unwrap().join().unwrap();
        process.raw_output = Some(stdout);
        marker(&process.directory, "first-drain-stopped");
        snapshots.push(receive_snapshot(&mut process, "second-ready", deadline));
        process
            .input
            .as_mut()
            .unwrap()
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"unknown-after-flush\"}\n")
            .unwrap();
        process.input.as_mut().unwrap().flush().unwrap();
        snapshots.push(receive_snapshot(
            &mut process,
            "second-output-live",
            deadline,
        ));
        drop(process.input.take());
        marker(&process.directory, "stdin-closed");
        snapshots.push(receive_snapshot(&mut process, "after-eof", deadline));
        marker(&process.directory, "release-io");
        start_output_drain(&mut process, prefix);
    } else if scenario.drops_waiter() {
        marker(&process.directory, "drop-serve");
        snapshots.push(receive_snapshot(&mut process, "after-drop", deadline));
        marker(&process.directory, "release-io");
        if scenario.writes() {
            start_output_drain(&mut process, Vec::new());
            snapshots.push(receive_snapshot(
                &mut process,
                "output-retired-input-blocked",
                deadline,
            ));
        }
        drop(process.input.take()); // Only now release the actual blocked input worker.
    } else {
        drop(process.input.take());
        if scenario.writes() {
            marker(&process.directory, "stdin-closed");
            snapshots.push(receive_snapshot(&mut process, "after-eof", deadline));
            marker(&process.directory, "release-io");
            start_output_drain(&mut process, Vec::new());
        }
    }
    snapshots.push(receive_snapshot(&mut process, "final", deadline));
    let status = loop {
        if let Some(status) = process.child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "stdio probe child did not exit after final owner release"
        );
        std::thread::sleep(Duration::from_millis(2));
    };
    let output = process
        .output
        .take()
        .map(|thread| thread.join().unwrap())
        .unwrap_or_default();
    let errors = process.errors.take().unwrap().join().unwrap();
    assert!(
        status.success(),
        "stdio probe child failed: {}",
        String::from_utf8_lossy(&errors)
    );
    if matches!(scenario, Scenario::WriterEof | Scenario::WriterFlush) {
        // Libtest's helper prelude is auxiliary harness output. Validate the
        // actual ACP response separately; this is not a CLI stdout-clean test.
        assert!(
            output
                .split(|byte| *byte == b'\n')
                .filter_map(|line| serde_json::from_slice::<serde_json::Value>(line).ok())
                .any(|value| value["id"] == 1 && value.get("result").is_some()),
            "real initialize response did not reach stdout after the lock release: {}",
            String::from_utf8_lossy(&output)
        );
    }
    if matches!(scenario, Scenario::WriterError) {
        let error = snapshots
            .iter()
            .find(|snapshot| snapshot.stage == "after-output-error")
            .unwrap();
        let message = error
            .serve_error
            .as_deref()
            .expect("stdout EPIPE must surface");
        assert!(!message.is_empty());
        assert_ne!(message, "stdio cleanup unconfirmed");
        assert_eq!(error.live_pipe_blocks, 0);
    }
    if matches!(scenario, Scenario::WriterFlush) {
        assert!(
            output
                .split(|byte| *byte == b'\n')
                .filter_map(|line| serde_json::from_slice::<serde_json::Value>(line).ok())
                .any(|value| value["id"] == 2 && value.get("error").is_some()),
            "second real response must preserve stdout order/flush"
        );
        let first = snapshots
            .iter()
            .find(|snapshot| snapshot.stage == "first-flushed")
            .unwrap();
        let second = snapshots
            .iter()
            .find(|snapshot| snapshot.stage == "second-output-live")
            .unwrap();
        assert_eq!(
            first.content_bytes, second.content_bytes,
            "new real output pipe must reuse the same prepaid IO owner"
        );
    }
    Observation {
        scenario: scenario.name(),
        snapshots,
    }
}

pub fn assert_pipe_credit(observations: &[Observation]) {
    let mut deficits = Vec::new();
    for observation in observations {
        for snapshot in &observation.snapshots {
            assert_eq!(
                snapshot.unpaid_allocations, 0,
                "actual allocation must observe prepaid same-ledger credit"
            );
            let maximum = if observation.scenario == "insufficient-budget" {
                PIPE_BYTES * 2 - 1
            } else {
                CONTENT_BYTES
            };
            assert_eq!(snapshot.max_content_bytes, maximum);
            assert_eq!(snapshot.frame_bytes, FRAME_BYTES);
            if snapshot.live_pipe_bytes == 0 {
                assert_eq!(snapshot.live_pipe_blocks, 0);
                assert_eq!(snapshot.content_items, 0);
                if snapshot.stage == "after-output-error" {
                    // The gateway still owns its receipt until the final snapshot.
                    assert!(snapshot.content_bytes < PIPE_BYTES, "{snapshot:?}");
                    continue;
                }
                assert_eq!(
                    snapshot.content_bytes, 0,
                    "last real owners must release the exact same ledger"
                );
                continue;
            }
            let actual_new_credit = snapshot
                .content_bytes
                .saturating_sub(snapshot.baseline_content_bytes);
            if actual_new_credit < snapshot.live_pipe_bytes {
                deficits.push(format!("{} / {}: actual live pipe={} bytes in {} independent allocation(s), same-ledger additional credit={} bytes; {snapshot:?}",
                    observation.scenario, snapshot.stage, snapshot.live_pipe_bytes, snapshot.live_pipe_blocks, actual_new_credit));
            }
        }
    }
    assert!(
        deficits.is_empty(),
        "production stdio pipes are not prepaid on their real connection ledger:\n{}",
        deficits.join("\n")
    );
}
