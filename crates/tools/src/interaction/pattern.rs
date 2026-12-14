//! One short-lived process per pattern batch. The JS heap dies with that process.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use protocol::{ContentBudget, ContentReservation, CONNECTION_CONTENT_BYTES};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const MAX_PATTERN_BYTES: usize = 16 * 1024;
const MAX_BATCH_PATTERN_BYTES: usize = 64 * 1024;
const MAX_INPUT_BYTES: usize = 256 * 1024;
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
    SCOPE.with(|slot| {
        *slot.borrow_mut() = Some(PatternScope {
            connection: connection.to_string(),
            budget,
            cancel,
        });
    });
    let value = body();
    SCOPE.with(|slot| *slot.borrow_mut() = None);
    value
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
    let (_, budget, _) = current_scope();
    let budget = budget.unwrap_or_else(default_budget);
    match budget.try_reserve(1, bytes) {
        Ok(reservation) => Ok(WorkerGuard {
            connection: connection.to_string(),
            reservation: Some(reservation),
        }),
        Err(_) => {
            let mut slots = SLOTS.lock().expect("pattern workers");
            slots.global = slots.global.saturating_sub(1);
            if let Some(count) = slots.per_connection.get_mut(connection) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    slots.per_connection.remove(connection);
                }
            }
            Err(PatternError::Budget)
        }
    }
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

fn batch(checks: &[(&str, &[&str])]) -> Result<Vec<(bool, Vec<bool>)>, PatternError> {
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

fn run_process(program: &Path, payload: &Value) -> Result<Vec<(bool, Vec<bool>)>, PatternError> {
    run_possibly_blocking(|| run_process_inner(program, payload))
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

fn run_process_inner(
    program: &Path,
    payload: &Value,
) -> Result<Vec<(bool, Vec<bool>)>, PatternError> {
    let (connection, _, cancel) = current_scope();
    if cancel.is_cancelled() {
        return Err(PatternError::Cancelled);
    }
    let body = payload.to_string();
    let reserved = body.len().saturating_mul(2).saturating_add(HEAP_RESERVE);
    let _guard = acquire_worker(&connection, reserved)?;
    let mut child = Command::new(program)
        .arg("--pattern-worker")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| PatternError::Unavailable)?;
    let mut stdin = child.stdin.take().ok_or(PatternError::Protocol)?;
    let write = std::thread::spawn(move || stdin.write_all(body.as_bytes()));
    let started = Instant::now();
    let status = loop {
        if cancel.is_cancelled() || started.elapsed() > HARD_DEADLINE {
            let _ = child.kill();
            let _ = child.wait();
            let _ = write.join();
            return Err(PatternError::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(PatternError::Protocol);
            }
        }
    };
    let _ = write.join();
    if !status.success() && started.elapsed() > Duration::from_millis(1500) {
        return Err(PatternError::Cancelled);
    }
    let stdout = child.stdout.take().ok_or(PatternError::Protocol)?;
    let mut output = Vec::new();
    stdout
        .take(4 * 1024)
        .read_to_end(&mut output)
        .map_err(|_| PatternError::Protocol)?;
    parse_output(&output)
}

fn parse_output(output: &[u8]) -> Result<Vec<(bool, Vec<bool>)>, PatternError> {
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
    use super::{acquire_worker, PatternError};

    #[test]
    fn worker_caps_fail_before_a_match_result() {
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
