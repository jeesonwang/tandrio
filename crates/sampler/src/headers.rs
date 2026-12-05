use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tokio::sync::watch;

/// Default `User-Agent` for Tandrio's sampling and model discovery clients.
pub const DEFAULT_USER_AGENT: &str = concat!("tandrio/", env!("CARGO_PKG_VERSION"));

const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const FAILURE_BACKOFF: Duration = Duration::from_secs(30);
#[cfg(unix)]
const MAX_COMMAND_OUTPUT_BYTES: u64 = 64 * 1024;

/// Controls how header values are interpreted at request resolution time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HeaderValues {
    /// Send non-empty header values verbatim without reading environment
    /// variables or executing shell commands.
    #[default]
    Literal,
    /// Expand `!command` and non-empty environment variable names for trusted
    /// local configuration.
    Config,
}

impl HeaderValues {
    /// Cache metadata is built without evaluating headers. Any non-empty Config
    /// value could expand to a credential that the raw endpoint redactor cannot see.
    pub(crate) fn may_resolve_credentials(self, headers: &[(String, String)]) -> bool {
        self == Self::Config && headers.iter().any(|(_, value)| !value.is_empty())
    }
}

/// Effective request headers resolved for a single logical request or attempt.
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedRequestHeaders {
    pub pairs: Vec<(String, String)>,
    pub has_dynamic_values: bool,
}

impl std::fmt::Debug for ResolvedRequestHeaders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedRequestHeaders")
            .field("pair_count", &self.pairs.len())
            .field("has_dynamic_values", &self.has_dynamic_values)
            .finish()
    }
}

struct HeaderCommandCache {
    inner: Arc<CacheInner>,
}

struct CacheInner {
    timeout: Duration,
    backoff: Duration,
    state: Mutex<CacheState>,
}

struct CacheState {
    generation: u64,
    entries: HashMap<String, CacheEntry>,
    in_flight: HashMap<String, InFlightEntry>,
}

enum CacheEntry {
    Value(String),
    FailedUntil(tokio::time::Instant),
}

struct InFlightEntry {
    rx: watch::Receiver<Option<Option<String>>>,
    waiters: Arc<AtomicUsize>,
}

struct WaiterCountGuard {
    waiters: Arc<AtomicUsize>,
}

impl Drop for WaiterCountGuard {
    fn drop(&mut self) {
        self.waiters.fetch_sub(1, Ordering::SeqCst);
    }
}

struct InFlightDropGuard {
    inner: Arc<CacheInner>,
    generation: u64,
    cmd_text: String,
    tx: watch::Sender<Option<Option<String>>>,
    disarmed: bool,
}

impl InFlightDropGuard {
    fn finish(mut self, outcome: Option<String>) {
        {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.generation == self.generation {
                state.in_flight.remove(&self.cmd_text);
                let entry = match &outcome {
                    Some(value) => CacheEntry::Value(value.clone()),
                    None => {
                        CacheEntry::FailedUntil(tokio::time::Instant::now() + self.inner.backoff)
                    }
                };
                state.entries.insert(self.cmd_text.clone(), entry);
            }
        }
        self.disarmed = true;
        self.tx.send_replace(Some(outcome));
    }
}

impl Drop for InFlightDropGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.generation == self.generation {
                state.in_flight.remove(&self.cmd_text);
            }
        }
        self.tx.send_replace(Some(None));
    }
}

impl HeaderCommandCache {
    fn new(timeout: Duration, backoff: Duration) -> Self {
        Self {
            inner: Arc::new(CacheInner {
                timeout,
                backoff,
                state: Mutex::new(CacheState {
                    generation: 0,
                    entries: HashMap::new(),
                    in_flight: HashMap::new(),
                }),
            }),
        }
    }

    fn invalidate(&self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.generation = state.generation.wrapping_add(1);
        state.entries.clear();
        state.in_flight.clear();
    }

    #[cfg(test)]
    fn in_flight_waiters(&self, cmd_text: &str) -> Option<usize> {
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .in_flight
            .get(cmd_text)
            .map(|entry| entry.waiters.load(Ordering::SeqCst))
    }

    async fn resolve_command(&self, cmd_text: &str) -> Option<String> {
        let (rx, _waiter_guard) = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = tokio::time::Instant::now();
            if let Some(entry) = state.entries.get(cmd_text) {
                match entry {
                    CacheEntry::Value(value) => return Some(value.clone()),
                    CacheEntry::FailedUntil(until) if now < *until => return None,
                    CacheEntry::FailedUntil(_) => {
                        state.entries.remove(cmd_text);
                    }
                }
            }

            if let Some(in_flight) = state.in_flight.get(cmd_text) {
                in_flight.waiters.fetch_add(1, Ordering::SeqCst);
                (
                    in_flight.rx.clone(),
                    WaiterCountGuard {
                        waiters: Arc::clone(&in_flight.waiters),
                    },
                )
            } else {
                // Register the shared watch entry before spawning so concurrent
                // callers and early cancellations share the same execution.
                let generation = state.generation;
                let (tx, rx) = watch::channel(None);
                let waiters = Arc::new(AtomicUsize::new(1));
                state.in_flight.insert(
                    cmd_text.to_string(),
                    InFlightEntry {
                        rx: rx.clone(),
                        waiters: Arc::clone(&waiters),
                    },
                );
                let guard = InFlightDropGuard {
                    inner: Arc::clone(&self.inner),
                    generation,
                    cmd_text: cmd_text.to_string(),
                    tx,
                    disarmed: false,
                };
                // The future owns the guard even before its first poll. Release
                // the cache lock before spawning so shutdown can drop it immediately.
                drop(state);
                tokio::spawn(async move {
                    let outcome = execute_shell_command(&guard.cmd_text, guard.inner.timeout).await;
                    guard.finish(outcome);
                });
                (rx, WaiterCountGuard { waiters })
            }
        };

        wait_for_result(rx).await
    }
}

async fn wait_for_result(mut rx: watch::Receiver<Option<Option<String>>>) -> Option<String> {
    loop {
        if let Some(result) = rx.borrow_and_update().clone() {
            return result;
        }
        if rx.changed().await.is_err() {
            return rx.borrow().clone().flatten();
        }
    }
}

fn global_cache() -> &'static HeaderCommandCache {
    static CACHE: OnceLock<HeaderCommandCache> = OnceLock::new();
    CACHE.get_or_init(|| HeaderCommandCache::new(COMMAND_TIMEOUT, FAILURE_BACKOFF))
}

/// Resolve raw request headers under `mode`, omitting entries whose resolved
/// values are empty.
pub async fn resolve_request_headers(
    raw: &[(String, String)],
    mode: HeaderValues,
) -> ResolvedRequestHeaders {
    resolve_request_headers_with_cache(raw, mode, global_cache()).await
}

async fn resolve_request_headers_with_cache(
    raw: &[(String, String)],
    mode: HeaderValues,
    cache: &HeaderCommandCache,
) -> ResolvedRequestHeaders {
    // Coalesce case-insensitive duplicate header names before evaluating so
    // an overridden earlier dynamic entry never runs or taints `has_dynamic_values`.
    let effective = coalesce_raw_headers(raw);

    match mode {
        HeaderValues::Literal => {
            let pairs = effective
                .into_iter()
                .filter(|(_, value)| !value.is_empty())
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect();
            ResolvedRequestHeaders {
                pairs,
                has_dynamic_values: false,
            }
        }
        HeaderValues::Config => {
            let resolved_items = futures::future::join_all(
                effective
                    .into_iter()
                    .map(|(name, value)| resolve_config_entry(name, value, cache)),
            )
            .await;

            let mut pairs = Vec::with_capacity(resolved_items.len());
            let mut has_dynamic_values = false;
            for (name, value, is_dynamic) in resolved_items.into_iter().flatten() {
                has_dynamic_values |= is_dynamic;
                pairs.push((name, value));
            }
            ResolvedRequestHeaders {
                pairs,
                has_dynamic_values,
            }
        }
    }
}

fn coalesce_raw_headers(raw: &[(String, String)]) -> Vec<(&str, &str)> {
    let mut effective: Vec<(&str, &str)> = Vec::with_capacity(raw.len());
    for (name, value) in raw {
        if let Some(existing) = effective
            .iter_mut()
            .find(|(existing_name, _)| existing_name.eq_ignore_ascii_case(name))
        {
            *existing = (name.as_str(), value.as_str());
        } else {
            effective.push((name.as_str(), value.as_str()));
        }
    }
    effective
}

async fn resolve_config_entry(
    name: &str,
    value: &str,
    cache: &HeaderCommandCache,
) -> Option<(String, String, bool)> {
    if value.is_empty() {
        return None;
    }
    if let Some(cmd_raw) = value.strip_prefix('!') {
        let cmd_text = cmd_raw.trim();
        let output = cache.resolve_command(cmd_text).await?;
        return Some((name.to_string(), output, true));
    }
    let (resolved, is_dynamic) = resolve_env_or_literal(value);
    Some((name.to_string(), resolved, is_dynamic))
}

fn resolve_env_or_literal(value: &str) -> (String, bool) {
    if !value.contains(['=', '\0']) {
        if let Ok(env_val) = std::env::var(value) {
            if !env_val.is_empty() {
                return (env_val, true);
            }
        }
    }
    (value.to_string(), false)
}

/// Advance the header command cache generation and clear cached values and
/// failure backoffs.
pub fn invalidate_header_commands() {
    global_cache().invalidate();
}

#[cfg(unix)]
struct ProcessGroupGuard {
    child: Option<tokio::process::Child>,
    pgid: Option<libc::pid_t>,
}

#[cfg(unix)]
impl ProcessGroupGuard {
    fn new(child: tokio::process::Child) -> Self {
        let pgid = child.id().and_then(|id| i32::try_from(id).ok());
        Self {
            child: Some(child),
            pgid,
        }
    }

    fn take_stdout(&mut self) -> Option<tokio::process::ChildStdout> {
        self.child.as_mut().and_then(|child| child.stdout.take())
    }

    async fn wait_child(&mut self) -> std::io::Result<std::process::ExitStatus> {
        match self.child.as_mut() {
            Some(child) => child.wait().await,
            None => Err(std::io::Error::other("child process handle missing")),
        }
    }

    fn mark_reaped(&mut self) {
        // Clear pgid once `child.wait()` has reaped the leader so `Drop` never
        // signals a PID the OS could later recycle.
        self.pgid = None;
        self.child = None;
    }

    fn kill_group(&mut self) {
        if let Some(pgid) = self.pgid {
            // SAFETY: `self.child` has not been reaped yet while `self.pgid` is `Some`,
            // so `pgid` (created via `process_group(0)`) still identifies only this
            // spawned command's process group.
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
        if let Some(child) = self.child.as_mut() {
            let _ = child.start_kill();
        }
    }

    async fn kill_and_reap(&mut self) {
        self.kill_group();
        self.pgid = None;
        if let Some(mut child) = self.child.take() {
            let _ = child.wait().await;
        }
    }
}

#[cfg(unix)]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill_group();
        self.pgid = None;
    }
}

#[cfg(unix)]
async fn execute_shell_command(cmd_text: &str, timeout: Duration) -> Option<String> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;

    if cmd_text.is_empty() {
        tracing::debug!(category = "empty_command", "header command is empty");
        return None;
    }

    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(cmd_text)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .process_group(0);

    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(_) => {
            tracing::warn!(category = "spawn_error", "header command failed");
            return None;
        }
    };

    let mut guard = ProcessGroupGuard::new(child);
    let mut stdout = guard.take_stdout();

    let timed = tokio::time::timeout(timeout, async {
        let mut bytes = Vec::new();
        if let Some(out) = stdout.take() {
            out.take(MAX_COMMAND_OUTPUT_BYTES + 1)
                .read_to_end(&mut bytes)
                .await?;
            if bytes.len() as u64 > MAX_COMMAND_OUTPUT_BYTES {
                return Ok(None);
            }
        }
        let status = guard.wait_child().await?;
        Ok::<_, std::io::Error>(Some((status, bytes)))
    })
    .await;

    match timed {
        Ok(Ok(Some((status, bytes)))) => {
            guard.mark_reaped();
            if !status.success() {
                tracing::warn!(category = "non_zero_exit", "header command failed");
                return None;
            }
            let Ok(text) = String::from_utf8(bytes) else {
                tracing::warn!(category = "invalid_utf8", "header command failed");
                return None;
            };
            let trimmed = text.trim();
            if trimmed.is_empty() {
                tracing::debug!(
                    category = "empty_output",
                    "header command returned empty output"
                );
                return None;
            }
            Some(trimmed.to_string())
        }
        Ok(Ok(None)) => {
            guard.kill_and_reap().await;
            tracing::warn!(category = "output_limit", "header command failed");
            None
        }
        Ok(Err(_)) => {
            guard.kill_and_reap().await;
            tracing::warn!(category = "io_error", "header command failed");
            None
        }
        Err(_) => {
            guard.kill_and_reap().await;
            tracing::warn!(category = "timeout", "header command failed");
            None
        }
    }
}

#[cfg(not(unix))]
async fn execute_shell_command(_cmd_text: &str, _timeout: Duration) -> Option<String> {
    tracing::warn!(category = "unsupported_platform", "header command failed");
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    struct EnvGuard {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, previous }
        }

        fn remove(key: &'static str) -> Self {
            let previous = std::env::var_os(key);
            std::env::remove_var(key);
            Self { key, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(val) => std::env::set_var(self.key, val),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[cfg(unix)]
    fn sh_quote(s: &str) -> String {
        format!("'{}'", s.replace('\'', "'\\''"))
    }

    #[cfg(unix)]
    fn counter_cmd(count_file: &Path, body: &str) -> String {
        format!(
            "!printf 'x\\n' >> {}; {}",
            sh_quote(&count_file.to_string_lossy()),
            body
        )
    }

    #[cfg(unix)]
    fn runs(count_file: &Path) -> usize {
        match std::fs::read_to_string(count_file) {
            Ok(content) => content.lines().count(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
            Err(err) => panic!("failed to read count file {}: {err}", count_file.display()),
        }
    }

    #[cfg(unix)]
    fn process_exists(pid: libc::pid_t) -> bool {
        // SAFETY: `kill(pid, 0)` probes process existence without sending a signal.
        unsafe {
            if libc::kill(pid, 0) == 0 {
                true
            } else {
                std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
            }
        }
    }

    #[cfg(unix)]
    async fn wait_for_file(path: &Path) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !path.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {}",
                path.display()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[cfg(unix)]
    async fn wait_for_waiters(cache: &HeaderCommandCache, cmd_text: &str, expected: usize) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while cache
            .in_flight_waiters(cmd_text)
            .is_none_or(|count| count < expected)
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {expected} waiters on in-flight command"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[cfg(unix)]
    #[test]
    fn headers_regression_restarts_command_after_unpolled_task_is_dropped() {
        use std::future::{poll_fn, Future};
        use std::task::Poll;

        let cache = HeaderCommandCache::new(COMMAND_TIMEOUT, FAILURE_BACKOFF);
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        };
        let command = "printf restarted";
        {
            let first = runtime();
            first.block_on(async {
                let mut pending = std::pin::pin!(cache.resolve_command(command));
                poll_fn(|cx| {
                    assert!(pending.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
            });
        }

        let second = runtime();
        assert_eq!(
            second.block_on(cache.resolve_command(command)).as_deref(),
            Some("restarted")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn headers_regression_rejects_oversized_command_output() {
        let cache = HeaderCommandCache::new(COMMAND_TIMEOUT, FAILURE_BACKOFF);
        let value = "printf '%65537s' x";
        assert!(cache.resolve_command(value).await.is_none());
        assert!(matches!(
            cache.inner.state.lock().unwrap().entries.get(value),
            Some(CacheEntry::FailedUntil(_))
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn hv_literal_mode_never_reads_env_or_runs_commands() {
        assert_eq!(HeaderValues::default(), HeaderValues::Literal);
        assert!(DEFAULT_USER_AGENT.starts_with("tandrio/"));
        assert_eq!(
            DEFAULT_USER_AGENT,
            concat!("tandrio/", env!("CARGO_PKG_VERSION"))
        );

        let _env = EnvGuard::set("TANDRIO_HV_LITERAL", "tok");
        let dir = tempfile::tempdir().unwrap();
        let count_file = dir.path().join("count");
        #[cfg(unix)]
        let cmd = counter_cmd(&count_file, "echo dynamic");
        #[cfg(not(unix))]
        let cmd = "!echo dynamic".to_string();

        let raw = vec![
            ("X-Env".to_string(), "TANDRIO_HV_LITERAL".to_string()),
            ("X-Cmd".to_string(), cmd.clone()),
        ];
        let resolved = resolve_request_headers(&raw, HeaderValues::Literal).await;
        assert_eq!(resolved.pairs, raw);
        assert!(!resolved.has_dynamic_values);
        #[cfg(unix)]
        assert_eq!(runs(&count_file), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn hv_config_env_beats_literal_and_falls_back() {
        let _env_set = EnvGuard::set("TANDRIO_HV_CFG_SET", "resolved-secret");
        let _env_same = EnvGuard::set("TANDRIO_HV_CFG_SAME", "TANDRIO_HV_CFG_SAME");
        let _env_missing = EnvGuard::remove("TANDRIO_HV_CFG_MISSING");
        let _env_empty = EnvGuard::set("TANDRIO_HV_CFG_EMPTY", "");

        let set_res = resolve_request_headers(
            &[("X-Tok".to_string(), "TANDRIO_HV_CFG_SET".to_string())],
            HeaderValues::Config,
        )
        .await;
        assert_eq!(
            set_res.pairs,
            vec![("X-Tok".to_string(), "resolved-secret".to_string())]
        );
        assert!(set_res.has_dynamic_values);

        let same_res = resolve_request_headers(
            &[("X-Same".to_string(), "TANDRIO_HV_CFG_SAME".to_string())],
            HeaderValues::Config,
        )
        .await;
        assert_eq!(
            same_res.pairs,
            vec![("X-Same".to_string(), "TANDRIO_HV_CFG_SAME".to_string())]
        );
        assert!(same_res.has_dynamic_values);

        let missing_res = resolve_request_headers(
            &[("X-Miss".to_string(), "TANDRIO_HV_CFG_MISSING".to_string())],
            HeaderValues::Config,
        )
        .await;
        assert_eq!(
            missing_res.pairs,
            vec![("X-Miss".to_string(), "TANDRIO_HV_CFG_MISSING".to_string())]
        );
        assert!(!missing_res.has_dynamic_values);

        let empty_res = resolve_request_headers(
            &[("X-Empty".to_string(), "TANDRIO_HV_CFG_EMPTY".to_string())],
            HeaderValues::Config,
        )
        .await;
        assert_eq!(
            empty_res.pairs,
            vec![("X-Empty".to_string(), "TANDRIO_HV_CFG_EMPTY".to_string())]
        );
        assert!(!empty_res.has_dynamic_values);

        let overridden_res = resolve_request_headers(
            &[
                ("X-Override".to_string(), "TANDRIO_HV_CFG_SET".to_string()),
                ("x-override".to_string(), "static-final".to_string()),
            ],
            HeaderValues::Config,
        )
        .await;
        assert_eq!(
            overridden_res.pairs,
            vec![("x-override".to_string(), "static-final".to_string())]
        );
        assert!(!overridden_res.has_dynamic_values);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn hv_empty_values_are_omitted() {
        let raw = vec![
            ("X-E".to_string(), "".to_string()),
            ("X-F".to_string(), "!true".to_string()),
            ("X-Keep".to_string(), "ok".to_string()),
        ];
        let resolved = resolve_request_headers(&raw, HeaderValues::Config).await;
        assert_eq!(
            resolved.pairs,
            vec![("X-Keep".to_string(), "ok".to_string())]
        );
        assert!(!resolved.has_dynamic_values);

        let literal = resolve_request_headers(
            &[
                ("X-E".to_string(), "".to_string()),
                ("X-Keep".to_string(), "ok".to_string()),
            ],
            HeaderValues::Literal,
        )
        .await;
        assert_eq!(
            literal.pairs,
            vec![("X-Keep".to_string(), "ok".to_string())]
        );
        assert!(!literal.has_dynamic_values);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn hv_command_stdout_is_trimmed_and_cached() {
        let cache = HeaderCommandCache::new(Duration::from_secs(10), Duration::from_secs(30));
        let dir = tempfile::tempdir().unwrap();
        let count_file = dir.path().join("count");
        let cmd = counter_cmd(&count_file, "echo \"  tok  \"");
        let raw = vec![("X-Dyn".to_string(), cmd)];

        let first = resolve_request_headers_with_cache(&raw, HeaderValues::Config, &cache).await;
        assert_eq!(first.pairs, vec![("X-Dyn".to_string(), "tok".to_string())]);
        assert!(first.has_dynamic_values);
        assert_eq!(runs(&count_file), 1);

        let second = resolve_request_headers_with_cache(&raw, HeaderValues::Config, &cache).await;
        assert_eq!(second.pairs, vec![("X-Dyn".to_string(), "tok".to_string())]);
        assert!(second.has_dynamic_values);
        assert_eq!(runs(&count_file), 1);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn hv_command_failure_omits_header_and_backs_off() {
        let cache = HeaderCommandCache::new(Duration::from_secs(10), Duration::from_secs(30));
        let dir = tempfile::tempdir().unwrap();
        let count_file = dir.path().join("count");
        let cmd = counter_cmd(&count_file, "exit 1");
        let raw = vec![("X-Fail".to_string(), cmd)];

        let first = resolve_request_headers_with_cache(&raw, HeaderValues::Config, &cache).await;
        assert!(first.pairs.is_empty());
        assert!(!first.has_dynamic_values);
        assert_eq!(runs(&count_file), 1);

        let second = resolve_request_headers_with_cache(&raw, HeaderValues::Config, &cache).await;
        assert!(second.pairs.is_empty());
        assert!(!second.has_dynamic_values);
        assert_eq!(runs(&count_file), 1);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn hv_command_timeout_omits_header_and_cleans_process_group() {
        let cache = Arc::new(HeaderCommandCache::new(
            Duration::from_millis(500),
            Duration::from_secs(30),
        ));
        let dir = tempfile::tempdir().unwrap();
        let count_file = dir.path().join("count");
        let leader_file = dir.path().join("leader.pid");
        let child_file = dir.path().join("child.pid");
        let ready_file = dir.path().join("ready");
        let body = format!(
            "sleep 30 & child=$!; echo $$ > {}; echo $child > {}; touch {}; wait",
            sh_quote(&leader_file.to_string_lossy()),
            sh_quote(&child_file.to_string_lossy()),
            sh_quote(&ready_file.to_string_lossy()),
        );
        let cmd = counter_cmd(&count_file, &body);
        let raw = vec![("X-Timeout".to_string(), cmd)];

        let cache_clone = Arc::clone(&cache);
        let raw_clone = raw.clone();
        let handle = tokio::spawn(async move {
            resolve_request_headers_with_cache(&raw_clone, HeaderValues::Config, &cache_clone).await
        });

        wait_for_file(&ready_file).await;
        let leader_pid: libc::pid_t = std::fs::read_to_string(&leader_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let child_pid: libc::pid_t = std::fs::read_to_string(&child_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            process_exists(leader_pid),
            "leader should be alive before timeout"
        );
        assert!(
            process_exists(child_pid),
            "child should be alive before timeout"
        );

        let resolved = handle.await.unwrap();
        assert!(resolved.pairs.is_empty());
        assert!(!resolved.has_dynamic_values);
        assert_eq!(runs(&count_file), 1);
        assert!(
            !process_exists(leader_pid),
            "direct child {leader_pid} must be reaped before timeout returns"
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while process_exists(child_pid) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !process_exists(child_pid),
            "group descendant {child_pid} must terminate on timeout"
        );

        // Timed out commands enter backoff without re-running immediately.
        let backed_off =
            resolve_request_headers_with_cache(&raw, HeaderValues::Config, &cache).await;
        assert!(backed_off.pairs.is_empty());
        assert!(!backed_off.has_dynamic_values);
        assert_eq!(runs(&count_file), 1);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn hv_concurrent_same_command_runs_once() {
        let cache = Arc::new(HeaderCommandCache::new(
            Duration::from_secs(10),
            Duration::from_secs(30),
        ));
        let dir = tempfile::tempdir().unwrap();
        let count_file = dir.path().join("count");
        let started = dir.path().join("started");
        let release = dir.path().join("release");
        let body = format!(
            "touch {}; while [ ! -f {} ]; do sleep 0.01; done; echo shared-tok",
            sh_quote(&started.to_string_lossy()),
            sh_quote(&release.to_string_lossy()),
        );
        let cmd = counter_cmd(&count_file, &body);
        let cmd_text = cmd[1..].trim().to_string();
        let raw = vec![("X-Shared".to_string(), cmd)];

        let mut handles = Vec::new();
        for _ in 0..8 {
            let cache_clone = Arc::clone(&cache);
            let raw_clone = raw.clone();
            handles.push(tokio::spawn(async move {
                resolve_request_headers_with_cache(&raw_clone, HeaderValues::Config, &cache_clone)
                    .await
            }));
        }

        wait_for_file(&started).await;
        wait_for_waiters(&cache, &cmd_text, 8).await;
        std::fs::write(&release, b"").unwrap();

        for handle in handles {
            let res = handle.await.unwrap();
            assert_eq!(
                res.pairs,
                vec![("X-Shared".to_string(), "shared-tok".to_string())]
            );
            assert!(res.has_dynamic_values);
        }
        assert_eq!(runs(&count_file), 1);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn hv_invalidate_clears_cache_and_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let ok_count = dir.path().join("ok_count");
        let ok_raw = vec![("X-Ok".to_string(), counter_cmd(&ok_count, "echo ok-val"))];

        let first = resolve_request_headers(&ok_raw, HeaderValues::Config).await;
        assert_eq!(
            first.pairs,
            vec![("X-Ok".to_string(), "ok-val".to_string())]
        );
        assert_eq!(runs(&ok_count), 1);

        let cached = resolve_request_headers(&ok_raw, HeaderValues::Config).await;
        assert_eq!(
            cached.pairs,
            vec![("X-Ok".to_string(), "ok-val".to_string())]
        );
        assert_eq!(runs(&ok_count), 1);

        invalidate_header_commands();

        let after = resolve_request_headers(&ok_raw, HeaderValues::Config).await;
        assert_eq!(
            after.pairs,
            vec![("X-Ok".to_string(), "ok-val".to_string())]
        );
        assert_eq!(runs(&ok_count), 2);

        let fail_count = dir.path().join("fail_count");
        let fail_raw = vec![("X-Fail".to_string(), counter_cmd(&fail_count, "exit 1"))];

        let fail_first = resolve_request_headers(&fail_raw, HeaderValues::Config).await;
        assert!(fail_first.pairs.is_empty());
        assert_eq!(runs(&fail_count), 1);

        let fail_cached = resolve_request_headers(&fail_raw, HeaderValues::Config).await;
        assert!(fail_cached.pairs.is_empty());
        assert_eq!(runs(&fail_count), 1);

        invalidate_header_commands();

        let fail_after = resolve_request_headers(&fail_raw, HeaderValues::Config).await;
        assert!(fail_after.pairs.is_empty());
        assert_eq!(runs(&fail_count), 2);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn hv_cancelled_waiter_leaves_shared_execution_running() {
        let cache = Arc::new(HeaderCommandCache::new(
            Duration::from_secs(10),
            Duration::from_secs(30),
        ));
        let dir = tempfile::tempdir().unwrap();

        // Case 1: two waiters share execution, cancel initiator, second receives value.
        let count1 = dir.path().join("count1");
        let started1 = dir.path().join("started1");
        let release1 = dir.path().join("release1");
        let cmd1 = counter_cmd(
            &count1,
            &format!(
                "touch {}; while [ ! -f {} ]; do sleep 0.01; done; echo ok-1",
                sh_quote(&started1.to_string_lossy()),
                sh_quote(&release1.to_string_lossy()),
            ),
        );
        let cmd1_text = cmd1[1..].trim().to_string();
        let raw1 = vec![("X-S1".to_string(), cmd1)];

        let c1a = Arc::clone(&cache);
        let r1a = raw1.clone();
        let h1 = tokio::spawn(async move {
            resolve_request_headers_with_cache(&r1a, HeaderValues::Config, &c1a).await
        });
        let c1b = Arc::clone(&cache);
        let r1b = raw1.clone();
        let h2 = tokio::spawn(async move {
            resolve_request_headers_with_cache(&r1b, HeaderValues::Config, &c1b).await
        });

        wait_for_file(&started1).await;
        wait_for_waiters(&cache, &cmd1_text, 2).await;
        h1.abort();
        assert!(h1.await.unwrap_err().is_cancelled());

        std::fs::write(&release1, b"").unwrap();
        let res2 = h2.await.unwrap();
        assert_eq!(res2.pairs, vec![("X-S1".to_string(), "ok-1".to_string())]);
        assert!(res2.has_dynamic_values);
        assert_eq!(runs(&count1), 1);

        // Case 2: both waiters cancel, third waiter arrives and receives same execution result.
        let count2 = dir.path().join("count2");
        let started2 = dir.path().join("started2");
        let release2 = dir.path().join("release2");
        let cmd2 = counter_cmd(
            &count2,
            &format!(
                "touch {}; while [ ! -f {} ]; do sleep 0.01; done; echo ok-2",
                sh_quote(&started2.to_string_lossy()),
                sh_quote(&release2.to_string_lossy()),
            ),
        );
        let cmd2_text = cmd2[1..].trim().to_string();
        let raw2 = vec![("X-S2".to_string(), cmd2)];

        let c2a = Arc::clone(&cache);
        let r2a = raw2.clone();
        let w1 = tokio::spawn(async move {
            resolve_request_headers_with_cache(&r2a, HeaderValues::Config, &c2a).await
        });
        let c2b = Arc::clone(&cache);
        let r2b = raw2.clone();
        let w2 = tokio::spawn(async move {
            resolve_request_headers_with_cache(&r2b, HeaderValues::Config, &c2b).await
        });

        wait_for_file(&started2).await;
        wait_for_waiters(&cache, &cmd2_text, 2).await;
        w1.abort();
        w2.abort();
        assert!(w1.await.unwrap_err().is_cancelled());
        assert!(w2.await.unwrap_err().is_cancelled());
        assert_eq!(cache.in_flight_waiters(&cmd2_text), Some(0));

        let c2c = Arc::clone(&cache);
        let r2c = raw2.clone();
        let w3 = tokio::spawn(async move {
            resolve_request_headers_with_cache(&r2c, HeaderValues::Config, &c2c).await
        });
        wait_for_waiters(&cache, &cmd2_text, 1).await;

        std::fs::write(&release2, b"").unwrap();
        let res3 = w3.await.unwrap();
        assert_eq!(res3.pairs, vec![("X-S2".to_string(), "ok-2".to_string())]);
        assert!(res3.has_dynamic_values);
        assert_eq!(runs(&count2), 1);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn hv_invalidation_fences_in_flight_results() {
        let cache = Arc::new(HeaderCommandCache::new(
            Duration::from_secs(10),
            Duration::from_secs(30),
        ));
        let dir = tempfile::tempdir().unwrap();

        // Part 1: old success finishes AFTER new success; old waiter gets old value,
        // cache keeps new value for subsequent requests.
        let count1 = dir.path().join("count1");
        let slot1 = dir.path().join("slot1");
        let started1 = dir.path().join("started1");
        let release1 = dir.path().join("release1");
        let started2 = dir.path().join("started2");
        let release2 = dir.path().join("release2");
        let cmd1 = counter_cmd(
            &count1,
            &format!(
                "if mkdir {} 2>/dev/null; then touch {}; while [ ! -f {} ]; do sleep 0.01; done; echo old-val; else touch {}; while [ ! -f {} ]; do sleep 0.01; done; echo new-val; fi",
                sh_quote(&slot1.to_string_lossy()),
                sh_quote(&started1.to_string_lossy()),
                sh_quote(&release1.to_string_lossy()),
                sh_quote(&started2.to_string_lossy()),
                sh_quote(&release2.to_string_lossy()),
            ),
        );
        let cmd1_text = cmd1[1..].trim().to_string();
        let raw1 = vec![("X-Fence".to_string(), cmd1)];

        let c_old = Arc::clone(&cache);
        let r_old = raw1.clone();
        let old_waiter = tokio::spawn(async move {
            resolve_request_headers_with_cache(&r_old, HeaderValues::Config, &c_old).await
        });
        wait_for_file(&started1).await;
        wait_for_waiters(&cache, &cmd1_text, 1).await;

        cache.invalidate();

        let c_new = Arc::clone(&cache);
        let r_new = raw1.clone();
        let new_waiter = tokio::spawn(async move {
            resolve_request_headers_with_cache(&r_new, HeaderValues::Config, &c_new).await
        });
        wait_for_file(&started2).await;
        wait_for_waiters(&cache, &cmd1_text, 1).await;

        std::fs::write(&release2, b"").unwrap();
        let new_res = new_waiter.await.unwrap();
        assert_eq!(
            new_res.pairs,
            vec![("X-Fence".to_string(), "new-val".to_string())]
        );
        assert!(new_res.has_dynamic_values);

        std::fs::write(&release1, b"").unwrap();
        let old_res = old_waiter.await.unwrap();
        assert_eq!(
            old_res.pairs,
            vec![("X-Fence".to_string(), "old-val".to_string())]
        );
        assert!(old_res.has_dynamic_values);

        let follow = resolve_request_headers_with_cache(&raw1, HeaderValues::Config, &cache).await;
        assert_eq!(
            follow.pairs,
            vec![("X-Fence".to_string(), "new-val".to_string())]
        );
        assert!(follow.has_dynamic_values);
        assert_eq!(runs(&count1), 2);

        // Part 2: old failure finishing after invalidation cannot record backoff for new generation.
        let fail_count = dir.path().join("fail_count");
        let fail_slot1 = dir.path().join("fail_slot1");
        let fail_started1 = dir.path().join("fail_started1");
        let fail_release1 = dir.path().join("fail_release1");
        let fail_cmd = counter_cmd(
            &fail_count,
            &format!(
                "if mkdir {} 2>/dev/null; then touch {}; while [ ! -f {} ]; do sleep 0.01; done; exit 1; else echo recovered-val; fi",
                sh_quote(&fail_slot1.to_string_lossy()),
                sh_quote(&fail_started1.to_string_lossy()),
                sh_quote(&fail_release1.to_string_lossy()),
            ),
        );
        let fail_cmd_text = fail_cmd[1..].trim().to_string();
        let fail_raw = vec![("X-Fence-Fail".to_string(), fail_cmd)];

        let c_fail_old = Arc::clone(&cache);
        let r_fail_old = fail_raw.clone();
        let old_fail_waiter = tokio::spawn(async move {
            resolve_request_headers_with_cache(&r_fail_old, HeaderValues::Config, &c_fail_old).await
        });
        wait_for_file(&fail_started1).await;
        wait_for_waiters(&cache, &fail_cmd_text, 1).await;

        cache.invalidate();

        std::fs::write(&fail_release1, b"").unwrap();
        let old_fail_res = old_fail_waiter.await.unwrap();
        assert!(old_fail_res.pairs.is_empty());
        assert!(!old_fail_res.has_dynamic_values);

        let recovered =
            resolve_request_headers_with_cache(&fail_raw, HeaderValues::Config, &cache).await;
        assert_eq!(
            recovered.pairs,
            vec![("X-Fence-Fail".to_string(), "recovered-val".to_string())]
        );
        assert!(recovered.has_dynamic_values);
        assert_eq!(runs(&fail_count), 2);
    }
}
