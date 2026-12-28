//! One short-lived process per pattern batch. The JS heap dies with that process.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use protocol::{ContentBudget, ContentReservation, CONNECTION_CONTENT_BYTES};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::process_group::{
    poll_leader_unreaped, set_nonblocking, ChildOwnershipGuard, LeaderExit,
};

const MAX_PATTERN_BYTES: usize = 16 * 1024;
const MAX_BATCH_PATTERN_BYTES: usize = 64 * 1024;
const MAX_INPUT_BYTES: usize = 256 * 1024;
const MAX_OUTPUT_BYTES: usize = 4096;
const POLL_INTERVAL: Duration = Duration::from_millis(5);
const REAP_GRACE: Duration = Duration::from_millis(200);
const HARD_DEADLINE: Duration = Duration::from_secs(2);
const GLOBAL_WORKERS: usize = 4;
const CONNECTION_WORKERS: usize = 2;
const HEAP_RESERVE: usize = 16 * 1024 * 1024;

static PROGRAM: Mutex<Option<PathBuf>> = Mutex::new(None);

struct SlotBook {
    global: usize,
    per_connection: BTreeMap<String, usize>,
}

static SLOTS: Mutex<SlotBook> = Mutex::new(SlotBook {
    global: 0,
    per_connection: BTreeMap::new(),
});

struct PatternScope {
    connection: String,
    budget: Option<Arc<ContentBudget>>,
    cancel: CancellationToken,
}

thread_local! {
    static SCOPE: RefCell<Option<PatternScope>> = const { RefCell::new(None) };
}

#[derive(Debug)]
pub enum PatternError {
    Unavailable,
    Syntax,
    Cancelled,
    Protocol,
    Budget,
}

type BatchResult = Result<Vec<(bool, Vec<bool>)>, PatternError>;

struct WorkerGuard {
    connection: String,
    reservation: Option<ContentReservation>,
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        let _reservation = self.reservation.take();
        let mut slots = SLOTS.lock().expect("pattern workers");
        slots.global = slots.global.saturating_sub(1);
        if let Some(count) = slots.per_connection.get_mut(&self.connection) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                slots.per_connection.remove(&self.connection);
            }
        }
    }
}

fn default_budget() -> Arc<ContentBudget> {
    static BUDGET: OnceLock<Arc<ContentBudget>> = OnceLock::new();
    BUDGET
        .get_or_init(|| ContentBudget::new(1024, CONNECTION_CONTENT_BYTES))
        .clone()
}

/// Run one synchronous pattern check with this connection's budget and cancel.
pub fn with_pattern_scope<T>(
    connection: &str,
    budget: Option<Arc<ContentBudget>>,
    cancel: CancellationToken,
    body: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<PatternScope>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SCOPE.replace(self.0.take());
        }
    }
    let _restore = Restore(SCOPE.replace(Some(PatternScope {
        connection: connection.to_string(),
        budget,
        cancel,
    })));
    body()
}

fn current_scope() -> (String, Option<Arc<ContentBudget>>, CancellationToken) {
    SCOPE.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|scope| {
                (
                    scope.connection.clone(),
                    scope.budget.clone(),
                    scope.cancel.clone(),
                )
            })
            .unwrap_or_else(|| ("unscoped".into(), None, CancellationToken::new()))
    })
}

fn acquire_worker(connection: &str, bytes: usize) -> Result<WorkerGuard, PatternError> {
    {
        let mut slots = SLOTS.lock().expect("pattern workers");
        let count = slots.per_connection.get(connection).copied().unwrap_or(0);
        if slots.global >= GLOBAL_WORKERS || count >= CONNECTION_WORKERS {
            return Err(PatternError::Budget);
        }
        slots.global += 1;
        slots
            .per_connection
            .insert(connection.to_string(), count + 1);
    }
    // Roll back both counters through the same guard if admission fails.
    let mut guard = WorkerGuard {
        connection: connection.to_string(),
        reservation: None,
    };
    let (_, budget, _) = current_scope();
    let budget = budget.unwrap_or_else(default_budget);
    guard.reservation = Some(
        budget
            .try_reserve(1, bytes)
            .map_err(|_| PatternError::Budget)?,
    );
    Ok(guard)
}

pub fn set_pattern_worker(path: impl Into<PathBuf>) {
    *PROGRAM.lock().expect("pattern worker") = Some(path.into());
}

pub fn run_pattern_worker() -> i32 {
    let mut stdin = Vec::new();
    let _ = std::io::stdin()
        .take((MAX_BATCH_PATTERN_BYTES + MAX_INPUT_BYTES) as u64)
        .read_to_end(&mut stdin);
    let value: Value = match serde_json::from_slice(&stdin) {
        Ok(value) => value,
        Err(_) => {
            let _ = writeln!(std::io::stdout(), r#"{{"error":"protocol"}}"#);
            return 2;
        }
    };
    let Some(checks) = value.get("checks").and_then(Value::as_array) else {
        let _ = writeln!(std::io::stdout(), r#"{{"error":"protocol"}}"#);
        return 2;
    };
    match evaluate(checks) {
        Ok(body) => {
            let _ = writeln!(std::io::stdout(), "{body}");
            0
        }
        Err(kind) => {
            let _ = writeln!(std::io::stdout(), "{{\"error\":\"{kind}\"}}");
            1
        }
    }
}

pub fn syntax_ok(pattern: &str) -> Result<bool, PatternError> {
    if pattern.len() > MAX_PATTERN_BYTES {
        return Err(PatternError::Syntax);
    }
    let out = batch(&[(pattern, &[] as &[&str])])?;
    if out.len() != 1 {
        return Err(PatternError::Protocol);
    }
    Ok(out[0].0)
}

pub fn is_match(pattern: &str, text: &str) -> Result<bool, PatternError> {
    if pattern.len() > MAX_PATTERN_BYTES || text.len() > MAX_INPUT_BYTES {
        return Err(PatternError::Syntax);
    }
    let out = batch(&[(pattern, &[text])])?;
    let Some((valid, matches)) = out.first() else {
        return Err(PatternError::Protocol);
    };
    if !*valid {
        return Err(PatternError::Syntax);
    }
    let [matched] = matches.as_slice() else {
        return Err(PatternError::Protocol);
    };
    Ok(*matched)
}

fn batch(checks: &[(&str, &[&str])]) -> BatchResult {
    let mut total = 0usize;
    let mut inputs = 0usize;
    let payload = checks
        .iter()
        .map(|(pattern, samples)| {
            total = total.saturating_add(pattern.len());
            for sample in *samples {
                inputs = inputs.saturating_add(sample.len());
            }
            json!({"pattern": pattern, "inputs": samples})
        })
        .collect::<Vec<_>>();
    if total > MAX_BATCH_PATTERN_BYTES || inputs > MAX_INPUT_BYTES {
        return Err(PatternError::Syntax);
    }
    let program = PROGRAM
        .lock()
        .expect("pattern worker")
        .clone()
        .ok_or(PatternError::Unavailable)?;
    run_process(&program, &json!({"checks": payload}))
}

fn run_process(program: &Path, payload: &Value) -> BatchResult {
    let mut command = Command::new(program);
    command.arg("--pattern-worker");
    run_possibly_blocking(|| run_process_inner(command, payload))
}

fn run_possibly_blocking<T>(work: impl FnOnce() -> T) -> T {
    if tokio::runtime::Handle::try_current().ok().is_some_and(|h| {
        matches!(
            h.runtime_flavor(),
            tokio::runtime::RuntimeFlavor::MultiThread
        )
    }) {
        tokio::task::block_in_place(work)
    } else {
        work()
    }
}

fn run_process_inner(command: Command, payload: &Value) -> BatchResult {
    let deadline = Instant::now() + HARD_DEADLINE;
    let (connection, _, cancel) = current_scope();
    check_running(&cancel, deadline)?;
    let body = payload.to_string();
    let reserved = body.len().saturating_mul(2).saturating_add(HEAP_RESERVE);
    let guard = acquire_worker(&connection, reserved)?;
    let stop = cancel.clone();
    run_supervised(guard, &cancel, deadline, move || {
        run_worker(command, body.as_bytes(), &stop, deadline)
    })
}

// Spawn and wait can themselves stall in the kernel. The same bounded
// worker slot owns all IO and the process until physical reap completes.
fn run_supervised(
    guard: WorkerGuard,
    cancel: &CancellationToken,
    deadline: Instant,
    work: impl FnOnce() -> BatchResult + Send + 'static,
) -> BatchResult {
    let (done, result) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("pattern-supervisor".into())
        .spawn(move || {
            let outcome = work();
            drop(guard);
            let _ = done.send(outcome);
        })
        .map_err(|_| PatternError::Unavailable)?;
    loop {
        if check_running(cancel, deadline).is_err() {
            // Normally the supervisor acknowledges SIGKILL immediately. A
            // stalled wait must not extend the caller's deadline indefinitely.
            let _ = result.recv_timeout(REAP_GRACE);
            return Err(PatternError::Cancelled);
        }
        match result.recv_timeout(POLL_INTERVAL) {
            Ok(outcome) => {
                check_running(cancel, deadline)?;
                return outcome;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(PatternError::Unavailable),
        }
    }
}

fn check_running(cancel: &CancellationToken, deadline: Instant) -> Result<(), PatternError> {
    if cancel.is_cancelled() || Instant::now() >= deadline {
        Err(PatternError::Cancelled)
    } else {
        Ok(())
    }
}

fn run_worker(
    mut command: Command,
    body: &[u8],
    cancel: &CancellationToken,
    deadline: Instant,
) -> BatchResult {
    check_running(cancel, deadline)?;
    let mut child = command
        .env_clear()
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| PatternError::Unavailable)?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let mut leader = ChildOwnershipGuard::new(child);
    let exchange = (|| {
        let mut stdin = stdin.ok_or(PatternError::Protocol)?;
        let stdout = stdout.ok_or(PatternError::Protocol)?;
        set_nonblocking(&stdin).map_err(|_| PatternError::Unavailable)?;
        set_nonblocking(&stdout).map_err(|_| PatternError::Unavailable)?;
        let mut remaining = body;
        while !remaining.is_empty() {
            check_running(cancel, deadline)?;
            match stdin.write(remaining) {
                Ok(0) => return Err(PatternError::Protocol),
                Ok(count) => remaining = &remaining[count..],
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(POLL_INTERVAL)
                }
                Err(_) => return Err(PatternError::Protocol),
            }
        }
        drop(stdin);

        let mut stdout = stdout.take(MAX_OUTPUT_BYTES as u64 + 1);
        let mut output = Vec::new();
        loop {
            check_running(cancel, deadline)?;
            let exit = poll_leader_unreaped(&mut leader);
            // A descendant may still hold the pipe open after the leader exits.
            // Drain available bytes without waiting for that descriptor's EOF.
            match stdout.read_to_end(&mut output) {
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => return Err(PatternError::Protocol),
            }
            if output.len() > MAX_OUTPUT_BYTES {
                return Err(PatternError::Protocol);
            }
            match exit {
                Some(LeaderExit::Exited(_)) => return Ok(output),
                Some(_) => return Err(PatternError::Unavailable),
                None => std::thread::sleep(POLL_INTERVAL),
            }
        }
    })();
    let status = leader
        .kill_and_wait_blocking()
        .map_err(|_| PatternError::Unavailable)?;
    let output = exchange?;
    let parsed = parse_output(&output)?;
    if !status.success() {
        return Err(PatternError::Protocol);
    }
    Ok(parsed)
}

fn parse_output(output: &[u8]) -> BatchResult {
    let value: Value = serde_json::from_slice(output).map_err(|_| PatternError::Protocol)?;
    if let Some(error) = value.get("error").and_then(Value::as_str) {
        return Err(match error {
            "syntax" => PatternError::Syntax,
            "interrupted" | "cancelled" => PatternError::Cancelled,
            _ => PatternError::Protocol,
        });
    }
    let results = value
        .get("results")
        .and_then(Value::as_array)
        .ok_or(PatternError::Protocol)?;
    let mut parsed = Vec::new();
    for result in results {
        let syntax = result
            .get("syntax")
            .and_then(Value::as_bool)
            .ok_or(PatternError::Protocol)?;
        let matches = result
            .get("matches")
            .and_then(Value::as_array)
            .ok_or(PatternError::Protocol)?
            .iter()
            .map(|item| item.as_bool().ok_or(PatternError::Protocol))
            .collect::<Result<Vec<_>, _>>()?;
        parsed.push((syntax, matches));
    }
    Ok(parsed)
}

fn evaluate(checks: &[Value]) -> Result<String, &'static str> {
    let runtime = rquickjs::Runtime::new().map_err(|_| "runtime")?;
    runtime.set_memory_limit(16 * 1024 * 1024);
    runtime.set_max_stack_size(256 * 1024);
    let started = Instant::now();
    runtime.set_interrupt_handler(Some(Box::new(move || {
        started.elapsed() > Duration::from_millis(100)
    })));
    let context = rquickjs::Context::full(&runtime).map_err(|_| "context")?;
    let mut results = Vec::new();
    context.with(|ctx| -> Result<(), &'static str> {
        let function: rquickjs::Function = ctx
            .eval(
                "(pattern, inputsJson) => {
                    let re;
                    try { re = new RegExp(pattern, 'u'); }
                    catch (e) { return JSON.stringify({syntax:false, matches:[]}); }
                    const inputs = JSON.parse(inputsJson);
                    return JSON.stringify({syntax:true, matches: inputs.map((item) => re.test(item))});
                }",
            )
            .map_err(|_| "compile")?;
        for check in checks {
            let pattern = check.get("pattern").and_then(Value::as_str).ok_or("protocol")?;
            let inputs = check.get("inputs").cloned().unwrap_or_else(|| json!([]));
            let rendered: String = function
                .call((pattern, inputs.to_string()))
                .map_err(|_| "interrupted")?;
            let parsed: Value = serde_json::from_str(&rendered).map_err(|_| "protocol")?;
            results.push(parsed);
        }
        Ok(())
    })?;
    Ok(json!({"results": results}).to_string())
}

#[cfg(test)]
mod cap_tests {
    use super::*;

    // The admission caps cover the whole process, including other unit tests.
    static WORKERS: Mutex<()> = Mutex::new(());

    fn fixture(dir: &Path, script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]).arg(dir.join("worker"));
        command
    }

    fn assert_reaped(path: &Path) -> libc::pid_t {
        let pid: libc::pid_t = std::fs::read_to_string(path)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: Only query the fixture leader. A zombie would be returned by waitpid.
        let result = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(result, -1, "worker {pid} still running or unreaped");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        pid
    }

    #[test]
    fn nested_pattern_scopes_restore_the_caller_even_on_unwind() {
        let cancel = CancellationToken::new();
        let budget = ContentBudget::new(2, 1024);
        with_pattern_scope("outer", Some(budget.clone()), cancel.clone(), || {
            with_pattern_scope("inner", None, CancellationToken::new(), || {});
            assert_eq!(current_scope().0, "outer");
            let _ = std::panic::catch_unwind(|| {
                with_pattern_scope("panic", None, CancellationToken::new(), || panic!("probe"))
            });
            cancel.cancel();
            let (name, active, token) = current_scope();
            assert_eq!(name, "outer");
            assert!(Arc::ptr_eq(&active.unwrap(), &budget));
            assert!(token.is_cancelled());
        });
        assert_eq!(current_scope().0, "unscoped");
    }

    #[test]
    fn hard_deadline_reaps_a_worker_that_never_reads_stdin() {
        let _serial = WORKERS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let worker = fixture(
            dir.path(),
            r#"echo $$ > "$0.pid"
exec /bin/sleep 8"#,
        );
        let start = Instant::now();
        let result = run_process_inner(worker, &json!("a".repeat(MAX_INPUT_BYTES)));
        assert!(matches!(result, Err(PatternError::Cancelled)), "{result:?}");
        assert_reaped(&dir.path().join("worker.pid"));
        // The external watchdog includes scheduling and physical reap time.
        assert!(start.elapsed() >= HARD_DEADLINE);
        assert!(start.elapsed() < HARD_DEADLINE + Duration::from_secs(1));
    }

    #[test]
    fn inherited_output_pipe_cannot_hold_the_caller_after_leader_exit() {
        let _serial = WORKERS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let worker = fixture(
            dir.path(),
            r#"echo $$ > "$0.pid"
/bin/cat >/dev/null
/bin/sleep 5 &
printf '{"results":[]}'"#,
        );
        let start = Instant::now();
        let result = run_process_inner(worker, &json!({}));
        let pid = assert_reaped(&dir.path().join("worker.pid"));
        assert!(result.unwrap().is_empty());
        // Also check the sleep process, not just our end of its pipe.
        while crate::pgid_has_live_members(pid, pid).unwrap() {
            assert!(
                start.elapsed() < HARD_DEADLINE,
                "descendant survived the worker"
            );
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    #[test]
    fn stalled_cleanup_retains_admission_after_the_caller_stops_waiting() {
        let _serial = WORKERS.lock().unwrap_or_else(|e| e.into_inner());
        let budget = ContentBudget::new(2, 1024);
        let cancel = CancellationToken::new();
        let guard = with_pattern_scope("slow", Some(budget.clone()), cancel.clone(), || {
            acquire_worker("slow", 100).unwrap()
        });
        let (release, stalled) = mpsc::channel();
        let stop = cancel.clone();
        let start = Instant::now();
        let result = run_supervised(guard, &cancel, start + HARD_DEADLINE, move || {
            stop.cancel();
            // Model a wait that cannot yet confirm physical exit.
            stalled.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(Vec::new())
        });
        assert!(matches!(result, Err(PatternError::Cancelled)));
        assert!(start.elapsed() < HARD_DEADLINE);
        assert_eq!(budget.snapshot().bytes, 100);
        let _other = acquire_worker("slow", 1).unwrap();
        assert!(matches!(
            acquire_worker("slow", 1),
            Err(PatternError::Budget)
        ));
        release.send(()).unwrap();
        while budget.snapshot().items != 0 {
            assert!(start.elapsed() < HARD_DEADLINE, "credit not returned");
            std::thread::sleep(POLL_INTERVAL);
        }
        let _reused = acquire_worker("slow", 1).unwrap();
    }

    #[test]
    fn failed_worker_cannot_publish_a_successful_result() {
        let _serial = WORKERS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let worker = fixture(
            dir.path(),
            r#"/bin/cat >/dev/null
printf '{"results":[]}'
exit 1"#,
        );
        assert!(matches!(
            run_process_inner(worker, &json!({})),
            Err(PatternError::Protocol)
        ));
    }

    #[test]
    fn cancelled_workers_reap_and_return_their_connection_slots_and_credit() {
        let _serial = WORKERS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let worker = || {
            fixture(
                dir.path(),
                r#"echo $$ > "$0.$$.pid"
exec /bin/sleep 8"#,
            )
        };
        let cancel = CancellationToken::new();
        let budget = ContentBudget::new(4, 4 * HEAP_RESERVE);
        std::thread::scope(|scope| {
            let jobs: Vec<_> = (0..CONNECTION_WORKERS)
                .map(|_| {
                    scope.spawn(|| {
                        with_pattern_scope("busy", Some(budget.clone()), cancel.clone(), || {
                            run_process_inner(worker(), &json!("x".repeat(MAX_INPUT_BYTES)))
                        })
                    })
                })
                .collect();
            let start = Instant::now();
            let pids = loop {
                let pids: Vec<_> = std::fs::read_dir(dir.path())
                    .unwrap()
                    .flatten()
                    .map(|e| e.path())
                    .filter(|path| {
                        path.extension().is_some_and(|ext| ext == "pid")
                            && std::fs::metadata(path).is_ok_and(|m| m.len() > 0)
                    })
                    .collect();
                if pids.len() == CONNECTION_WORKERS {
                    break pids;
                }
                assert!(start.elapsed() < HARD_DEADLINE, "workers did not start");
                std::thread::sleep(Duration::from_millis(5));
            };
            assert_eq!(budget.snapshot().items, CONNECTION_WORKERS);
            assert!(matches!(
                acquire_worker("busy", 1),
                Err(PatternError::Budget)
            ));
            let stopped = Instant::now();
            cancel.cancel();
            for job in jobs {
                assert!(matches!(job.join().unwrap(), Err(PatternError::Cancelled)));
            }
            assert!(stopped.elapsed() < Duration::from_secs(1));
            for path in pids {
                assert_reaped(&path);
            }
        });
        assert_eq!(budget.snapshot().bytes, 0);
        assert_eq!(budget.snapshot().items, 0);
        let _first = acquire_worker("busy", 1).unwrap();
        let _second = acquire_worker("busy", 1).unwrap();
    }

    #[test]
    fn worker_caps_fail_before_a_match_result() {
        let _serial = WORKERS.lock().unwrap_or_else(|e| e.into_inner());
        let first = acquire_worker("cap-a", 1).expect("first");
        let second = acquire_worker("cap-a", 1).expect("second");
        assert!(matches!(
            acquire_worker("cap-a", 1),
            Err(PatternError::Budget)
        ));
        let other = acquire_worker("cap-b", 1).expect("other connection");
        let fourth = acquire_worker("cap-c", 1).expect("fourth");
        assert!(matches!(
            acquire_worker("cap-d", 1),
            Err(PatternError::Budget)
        ));
        drop((first, second, other, fourth));
    }

    #[test]
    fn parse_output_rejects_missing_or_non_bool_matches() {
        assert!(matches!(
            super::parse_output(br#"{"results":[{"syntax":true,"matches":["nope"]}]}"#),
            Err(PatternError::Protocol)
        ));
        assert!(matches!(
            super::parse_output(br#"{"results":[{"syntax":true}]}"#),
            Err(PatternError::Protocol)
        ));
        let parsed = super::parse_output(br#"{"results":[]}"#).unwrap();
        assert!(parsed.is_empty());
    }
}
