use std::collections::HashMap;
use std::path::{Path, PathBuf};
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

/// Return `true` if `name` is a protected transport/framing/content-type
/// header that must not be configured by user or model overrides.
pub fn is_protected_header_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "content-type"
            | "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "te"
            | "trailer"
            | "upgrade"
            | "expect"
            | "proxy-connection"
            | "proxy-authorization"
    )
}

/// Return `true` if `name` is likely to carry credentials or session secrets.
pub fn is_sensitive_header_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "authorization" | "proxy-authorization" | "x-api-key" | "cookie" | "set-cookie"
    ) || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("key")
        || lower.contains("auth")
        || lower.contains("private")
        || lower.contains("credential")
        || lower.contains("password")
}

/// Effective request headers resolved for a single logical request or attempt.
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedRequestHeaders {
    pub pairs: Vec<(String, String)>,
    pub dynamic_pairs: Vec<(String, String)>,
    pub command_keys: Vec<(Option<PathBuf>, String)>,
    pub has_dynamic_values: bool,
}

impl ResolvedRequestHeaders {
    pub fn requires_same_origin_redirect(&self) -> bool {
        self.has_dynamic_values
            || self
                .pairs
                .iter()
                .any(|(name, value)| !value.is_empty() && is_sensitive_header_name(name))
    }
}

impl std::fmt::Debug for ResolvedRequestHeaders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedRequestHeaders")
            .field("pair_count", &self.pairs.len())
            .field("dynamic_pair_count", &self.dynamic_pairs.len())
            .field("command_key_count", &self.command_keys.len())
            .field("has_dynamic_values", &self.has_dynamic_values)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CommandCacheKey {
    cwd: Option<PathBuf>,
    cmd_text: String,
}

const DEFAULT_COMMAND_CACHE_TTL: Duration = Duration::from_secs(300);
const DEFAULT_COMMAND_CACHE_MAX_ENTRIES: usize = 256;

struct HeaderCommandCache {
    inner: Arc<CacheInner>,
}

struct CacheInner {
    timeout: Duration,
    backoff: Duration,
    ttl: Duration,
    max_entries: usize,
    state: Mutex<CacheState>,
}

struct CacheState {
    generation: u64,
    next_in_flight_id: u64,
    entries: HashMap<CommandCacheKey, CacheEntry>,
    in_flight: HashMap<CommandCacheKey, InFlightEntry>,
}

enum CacheEntry {
    Value {
        value: String,
        expires_at: tokio::time::Instant,
    },
    FailedUntil(tokio::time::Instant),
}

impl CacheEntry {
    fn expiry(&self) -> tokio::time::Instant {
        match self {
            Self::Value { expires_at, .. } | Self::FailedUntil(expires_at) => *expires_at,
        }
    }

    fn is_expired(&self, now: tokio::time::Instant) -> bool {
        now >= self.expiry()
    }
}

struct InFlightEntry {
    id: u64,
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
    id: u64,
    key: CommandCacheKey,
    tx: watch::Sender<Option<Option<String>>>,
    disarmed: bool,
}

impl InFlightDropGuard {
    fn finish(mut self, outcome: Option<String>) {
        {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let still_current = state.generation == self.generation
                && state
                    .in_flight
                    .get(&self.key)
                    .is_some_and(|entry| entry.id == self.id);
            if still_current {
                state.in_flight.remove(&self.key);
                if self.inner.max_entries > 0 {
                    let now = tokio::time::Instant::now();
                    if !state.entries.contains_key(&self.key)
                        && state.entries.len() >= self.inner.max_entries
                    {
                        state.entries.retain(|_, entry| !entry.is_expired(now));
                        while state.entries.len() >= self.inner.max_entries {
                            let Some(evict_key) = state
                                .entries
                                .iter()
                                .min_by_key(|(_, entry)| entry.expiry())
                                .map(|(k, _)| k.clone())
                            else {
                                break;
                            };
                            state.entries.remove(&evict_key);
                        }
                    }
                    let entry = match &outcome {
                        Some(value) => CacheEntry::Value {
                            value: value.clone(),
                            expires_at: now + self.inner.ttl,
                        },
                        None => CacheEntry::FailedUntil(now + self.inner.backoff),
                    };
                    state.entries.insert(self.key.clone(), entry);
                }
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
            if state.generation == self.generation
                && state
                    .in_flight
                    .get(&self.key)
                    .is_some_and(|entry| entry.id == self.id)
            {
                state.in_flight.remove(&self.key);
            }
        }
        self.tx.send_replace(Some(None));
    }
}

impl HeaderCommandCache {
    fn new(timeout: Duration, backoff: Duration) -> Self {
        Self::with_limits(
            timeout,
            backoff,
            DEFAULT_COMMAND_CACHE_TTL,
            DEFAULT_COMMAND_CACHE_MAX_ENTRIES,
        )
    }

    fn with_limits(
        timeout: Duration,
        backoff: Duration,
        ttl: Duration,
        max_entries: usize,
    ) -> Self {
        Self {
            inner: Arc::new(CacheInner {
                timeout,
                backoff,
                ttl,
                max_entries,
                state: Mutex::new(CacheState {
                    generation: 0,
                    next_in_flight_id: 1,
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

    fn invalidate_keys(&self, keys: &[CommandCacheKey]) {
        if keys.is_empty() {
            return;
        }
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        for key in keys {
            state.entries.remove(key);
            state.in_flight.remove(key);
        }
    }

    #[cfg(test)]
    fn in_flight_waiters(&self, cmd_text: &str) -> Option<usize> {
        let key = CommandCacheKey {
            cwd: None,
            cmd_text: cmd_text.to_string(),
        };
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .in_flight
            .get(&key)
            .map(|entry| entry.waiters.load(Ordering::SeqCst))
    }

    async fn resolve_command(&self, cmd_text: &str, cwd: Option<&Path>) -> Option<String> {
        let key = CommandCacheKey {
            cwd: cwd.map(Path::to_path_buf),
            cmd_text: cmd_text.to_string(),
        };
        let (rx, _waiter_guard) = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = tokio::time::Instant::now();
            if let Some(entry) = state.entries.get(&key) {
                match entry {
                    CacheEntry::Value { value, expires_at } if now < *expires_at => {
                        return Some(value.clone())
                    }
                    CacheEntry::FailedUntil(until) if now < *until => return None,
                    CacheEntry::Value { .. } | CacheEntry::FailedUntil(_) => {
                        state.entries.remove(&key);
                    }
                }
            }

            if let Some(in_flight) = state.in_flight.get(&key) {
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
                let id = state.next_in_flight_id;
                state.next_in_flight_id = state.next_in_flight_id.wrapping_add(1);
                let (tx, rx) = watch::channel(None);
                let waiters = Arc::new(AtomicUsize::new(1));
                state.in_flight.insert(
                    key.clone(),
                    InFlightEntry {
                        id,
                        rx: rx.clone(),
                        waiters: Arc::clone(&waiters),
                    },
                );
                let guard = InFlightDropGuard {
                    inner: Arc::clone(&self.inner),
                    generation,
                    id,
                    key,
                    tx,
                    disarmed: false,
                };
                // The future owns the guard even before its first poll. Release
                // the cache lock before spawning so shutdown can drop it immediately.
                drop(state);
                tokio::spawn(async move {
                    let outcome = execute_shell_command(
                        &guard.key.cmd_text,
                        guard.key.cwd.as_deref(),
                        guard.inner.timeout,
                    )
                    .await;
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
    resolve_request_headers_in_dir(raw, mode, None).await
}

/// Resolve raw request headers under `mode` with an explicit command working
/// directory, omitting entries whose resolved values are empty.
pub async fn resolve_request_headers_in_dir(
    raw: &[(String, String)],
    mode: HeaderValues,
    cwd: Option<&Path>,
) -> ResolvedRequestHeaders {
    resolve_request_headers_with_cache(raw, mode, cwd, global_cache()).await
}

async fn resolve_request_headers_with_cache(
    raw: &[(String, String)],
    mode: HeaderValues,
    cwd: Option<&Path>,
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
                dynamic_pairs: Vec::new(),
                command_keys: Vec::new(),
                has_dynamic_values: false,
            }
        }
        HeaderValues::Config => {
            let resolved_items = futures::future::join_all(
                effective
                    .into_iter()
                    .map(|(name, value)| resolve_config_entry(name, value, cwd, cache)),
            )
            .await;

            let mut pairs = Vec::with_capacity(resolved_items.len());
            let mut dynamic_pairs = Vec::new();
            let mut command_keys: Vec<(Option<PathBuf>, String)> = Vec::new();
            let mut has_dynamic_values = false;
            for item in resolved_items {
                if let Some(cmd_key) = item.command_key {
                    let tuple = (cmd_key.cwd, cmd_key.cmd_text);
                    if !command_keys.contains(&tuple) {
                        command_keys.push(tuple);
                    }
                }
                if let Some((name, value, is_dynamic)) = item.resolved {
                    has_dynamic_values |= is_dynamic;
                    if is_dynamic {
                        dynamic_pairs.push((name.clone(), value.clone()));
                    }
                    pairs.push((name, value));
                }
            }
            ResolvedRequestHeaders {
                pairs,
                dynamic_pairs,
                command_keys,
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

struct ResolvedConfigEntry {
    resolved: Option<(String, String, bool)>,
    command_key: Option<CommandCacheKey>,
}

async fn resolve_config_entry(
    name: &str,
    value: &str,
    cwd: Option<&Path>,
    cache: &HeaderCommandCache,
) -> ResolvedConfigEntry {
    if value.is_empty() {
        return ResolvedConfigEntry {
            resolved: None,
            command_key: None,
        };
    }
    if let Some(cmd_raw) = value.strip_prefix('!') {
        let cmd_text = cmd_raw.trim();
        let command_key = if cmd_text.is_empty() {
            None
        } else {
            Some(CommandCacheKey {
                cwd: cwd.map(Path::to_path_buf),
                cmd_text: cmd_text.to_string(),
            })
        };
        let output = cache.resolve_command(cmd_text, cwd).await;
        return ResolvedConfigEntry {
            resolved: output.map(|value| (name.to_string(), value, true)),
            command_key,
        };
    }
    let resolved =
        resolve_template_value(value).map(|(val, is_dynamic)| (name.to_string(), val, is_dynamic));
    ResolvedConfigEntry {
        resolved,
        command_key: None,
    }
}

fn is_valid_env_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_'
}

fn is_valid_env_cont(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn is_valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    is_valid_env_start(first) && chars.all(is_valid_env_cont)
}

fn resolve_template_value(value: &str) -> Option<(String, bool)> {
    let mut out = String::with_capacity(value.len());
    let mut used_env = false;
    let mut idx = 0;

    while idx < value.len() {
        let rest = &value[idx..];
        let Some(dollar_rel) = rest.find('$') else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..dollar_rel]);
        let after_dollar = idx + dollar_rel + 1;
        let tail = &value[after_dollar..];
        if let Some(escaped) = tail.chars().next() {
            if escaped == '$' || escaped == '!' {
                out.push(escaped);
                idx = after_dollar + escaped.len_utf8();
                continue;
            }
            if escaped == '{' {
                if let Some(close_rel) = tail[1..].find('}') {
                    let name = &tail[1..1 + close_rel];
                    if is_valid_env_name(name) {
                        let env_val = std::env::var(name).ok().filter(|v| !v.is_empty())?;
                        out.push_str(&env_val);
                        used_env = true;
                    } else {
                        out.push_str(&value[idx + dollar_rel..after_dollar + 1 + close_rel + 1]);
                    }
                    idx = after_dollar + 1 + close_rel + 1;
                    continue;
                }
                out.push('$');
                idx = after_dollar;
                continue;
            }
            if is_valid_env_start(escaped) {
                let name_len = tail
                    .char_indices()
                    .take_while(|(_, ch)| is_valid_env_cont(*ch))
                    .last()
                    .map(|(offset, ch)| offset + ch.len_utf8())
                    .unwrap_or(0);
                let name = &tail[..name_len];
                let env_val = std::env::var(name).ok().filter(|v| !v.is_empty())?;
                out.push_str(&env_val);
                used_env = true;
                idx = after_dollar + name_len;
                continue;
            }
        }
        out.push('$');
        idx = after_dollar;
    }

    if out.is_empty() {
        None
    } else {
        Some((out, used_env))
    }
}

/// Advance the header command cache generation and clear cached values and
/// failure backoffs.
pub fn invalidate_header_commands() {
    global_cache().invalidate();
}

/// Invalidate only the specified `(cwd, cmd_text)` entries and their failure
/// backoffs, leaving unrelated cached commands intact.
pub fn invalidate_header_command_keys(keys: &[(Option<PathBuf>, String)]) {
    let mapped: Vec<CommandCacheKey> = keys
        .iter()
        .map(|(cwd, cmd_text)| CommandCacheKey {
            cwd: cwd.clone(),
            cmd_text: cmd_text.clone(),
        })
        .collect();
    global_cache().invalidate_keys(&mapped);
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
async fn execute_shell_command(
    cmd_text: &str,
    cwd: Option<&Path>,
    timeout: Duration,
) -> Option<String> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;

    if cmd_text.is_empty() {
        tracing::debug!(category = "empty_command", "header command is empty");
        return None;
    }

    if let Some(dir) = cwd {
        if !std::fs::metadata(dir).is_ok_and(|meta| meta.is_dir()) {
            tracing::warn!(category = "invalid_cwd", "header command failed");
            return None;
        }
    }

    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(cmd_text)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .process_group(0);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }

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
async fn execute_shell_command(
    _cmd_text: &str,
    _cwd: Option<&Path>,
    _timeout: Duration,
) -> Option<String> {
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
                let mut pending = std::pin::pin!(cache.resolve_command(command, None));
                poll_fn(|cx| {
                    assert!(pending.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
            });
        }

        let second = runtime();
        assert_eq!(
            second
                .block_on(cache.resolve_command(command, None))
                .as_deref(),
            Some("restarted")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn headers_regression_rejects_oversized_command_output() {
        let cache = HeaderCommandCache::new(COMMAND_TIMEOUT, FAILURE_BACKOFF);
        let value = "printf '%65537s' x";
        let key = CommandCacheKey {
            cwd: None,
            cmd_text: value.to_string(),
        };
        assert!(cache.resolve_command(value, None).await.is_none());
        assert!(matches!(
            cache.inner.state.lock().unwrap().entries.get(&key),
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

        // Bare names are always literal in Config mode.
        let bare_res = resolve_request_headers(
            &[("X-Bare".to_string(), "TANDRIO_HV_CFG_SET".to_string())],
            HeaderValues::Config,
        )
        .await;
        assert_eq!(
            bare_res.pairs,
            vec![("X-Bare".to_string(), "TANDRIO_HV_CFG_SET".to_string())]
        );
        assert!(!bare_res.has_dynamic_values);
        assert!(bare_res.dynamic_pairs.is_empty());

        // Explicit $NAME and ${NAME} templates expand non-empty variables.
        let set_res = resolve_request_headers(
            &[
                (
                    "Authorization".to_string(),
                    "Bearer $TANDRIO_HV_CFG_SET".to_string(),
                ),
                (
                    "X-Braced".to_string(),
                    "${TANDRIO_HV_CFG_SET}/v1".to_string(),
                ),
            ],
            HeaderValues::Config,
        )
        .await;
        assert_eq!(
            set_res.pairs,
            vec![
                (
                    "Authorization".to_string(),
                    "Bearer resolved-secret".to_string()
                ),
                ("X-Braced".to_string(), "resolved-secret/v1".to_string()),
            ]
        );
        assert!(set_res.has_dynamic_values);
        assert_eq!(set_res.dynamic_pairs.len(), 2);

        let same_res = resolve_request_headers(
            &[("X-Same".to_string(), "$TANDRIO_HV_CFG_SAME".to_string())],
            HeaderValues::Config,
        )
        .await;
        assert_eq!(
            same_res.pairs,
            vec![("X-Same".to_string(), "TANDRIO_HV_CFG_SAME".to_string())]
        );
        assert!(same_res.has_dynamic_values);

        // Missing or empty env vars omit the header completely.
        let missing_res = resolve_request_headers(
            &[
                (
                    "X-Miss".to_string(),
                    "Bearer $TANDRIO_HV_CFG_MISSING".to_string(),
                ),
                ("X-Empty".to_string(), "${TANDRIO_HV_CFG_EMPTY}".to_string()),
            ],
            HeaderValues::Config,
        )
        .await;
        assert!(missing_res.pairs.is_empty());
        assert!(!missing_res.has_dynamic_values);

        // Escapes: $$ -> $, $! -> !, and invalid/unclosed placeholders stay literal.
        let escaped_res = resolve_request_headers(
            &[
                ("X-Dollar".to_string(), "$$100".to_string()),
                ("X-Bang".to_string(), "$!not-a-cmd".to_string()),
                ("X-Unclosed".to_string(), "${UNCLOSED".to_string()),
                ("X-Bad".to_string(), "${bad-name} $123".to_string()),
            ],
            HeaderValues::Config,
        )
        .await;
        assert_eq!(
            escaped_res.pairs,
            vec![
                ("X-Dollar".to_string(), "$100".to_string()),
                ("X-Bang".to_string(), "!not-a-cmd".to_string()),
                ("X-Unclosed".to_string(), "${UNCLOSED".to_string()),
                ("X-Bad".to_string(), "${bad-name} $123".to_string()),
            ]
        );
        assert!(!escaped_res.has_dynamic_values);

        let overridden_res = resolve_request_headers(
            &[
                ("X-Override".to_string(), "$TANDRIO_HV_CFG_SET".to_string()),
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

        let first =
            resolve_request_headers_with_cache(&raw, HeaderValues::Config, None, &cache).await;
        assert_eq!(first.pairs, vec![("X-Dyn".to_string(), "tok".to_string())]);
        assert!(first.has_dynamic_values);
        assert_eq!(runs(&count_file), 1);

        let second =
            resolve_request_headers_with_cache(&raw, HeaderValues::Config, None, &cache).await;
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

        let first =
            resolve_request_headers_with_cache(&raw, HeaderValues::Config, None, &cache).await;
        assert!(first.pairs.is_empty());
        assert!(!first.has_dynamic_values);
        assert_eq!(runs(&count_file), 1);

        let second =
            resolve_request_headers_with_cache(&raw, HeaderValues::Config, None, &cache).await;
        assert!(second.pairs.is_empty());
        assert!(!second.has_dynamic_values);
        assert_eq!(runs(&count_file), 1);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn hv_command_cwd_isolates_cache_and_checks_directory() {
        let cache = HeaderCommandCache::new(Duration::from_secs(10), Duration::from_secs(30));
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        std::fs::write(dir_a.path().join("tok.txt"), "token-a").unwrap();
        std::fs::write(dir_b.path().join("tok.txt"), "token-b").unwrap();

        let raw = vec![("X-Cwd".to_string(), "!cat tok.txt".to_string())];
        let res_a = resolve_request_headers_with_cache(
            &raw,
            HeaderValues::Config,
            Some(dir_a.path()),
            &cache,
        )
        .await;
        let res_b = resolve_request_headers_with_cache(
            &raw,
            HeaderValues::Config,
            Some(dir_b.path()),
            &cache,
        )
        .await;
        assert_eq!(
            res_a.pairs,
            vec![("X-Cwd".to_string(), "token-a".to_string())]
        );
        assert_eq!(
            res_b.pairs,
            vec![("X-Cwd".to_string(), "token-b".to_string())]
        );

        // Invalidate only dir_a's key; dir_b stays cached.
        std::fs::write(dir_a.path().join("tok.txt"), "token-a-2").unwrap();
        std::fs::write(dir_b.path().join("tok.txt"), "token-b-2").unwrap();
        cache.invalidate_keys(&[CommandCacheKey {
            cwd: Some(dir_a.path().to_path_buf()),
            cmd_text: "cat tok.txt".to_string(),
        }]);
        let res_a2 = resolve_request_headers_with_cache(
            &raw,
            HeaderValues::Config,
            Some(dir_a.path()),
            &cache,
        )
        .await;
        let res_b2 = resolve_request_headers_with_cache(
            &raw,
            HeaderValues::Config,
            Some(dir_b.path()),
            &cache,
        )
        .await;
        assert_eq!(
            res_a2.pairs,
            vec![("X-Cwd".to_string(), "token-a-2".to_string())]
        );
        assert_eq!(
            res_b2.pairs,
            vec![("X-Cwd".to_string(), "token-b".to_string())]
        );

        // Missing/non-existent directory omits header cleanly.
        let missing_dir = dir_a.path().join("does-not-exist");
        let res_missing = resolve_request_headers_with_cache(
            &raw,
            HeaderValues::Config,
            Some(&missing_dir),
            &cache,
        )
        .await;
        assert!(res_missing.pairs.is_empty());
    }

    #[test]
    fn hv_protected_and_sensitive_header_classifiers() {
        assert!(is_protected_header_name("Content-Type"));
        assert!(is_protected_header_name("HOST"));
        assert!(is_protected_header_name("Transfer-Encoding"));
        assert!(!is_protected_header_name("Authorization"));
        assert!(!is_protected_header_name("X-Tenant"));

        assert!(is_sensitive_header_name("Authorization"));
        assert!(is_sensitive_header_name("x-api-key"));
        assert!(is_sensitive_header_name("X-Relay-Token"));
        assert!(is_sensitive_header_name("X-Custom-Secret"));
        assert!(is_sensitive_header_name("x-private"));
        assert!(!is_sensitive_header_name("X-Tenant"));
        assert!(!is_sensitive_header_name("User-Agent"));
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
            resolve_request_headers_with_cache(&raw_clone, HeaderValues::Config, None, &cache_clone)
                .await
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
            resolve_request_headers_with_cache(&raw, HeaderValues::Config, None, &cache).await;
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
                resolve_request_headers_with_cache(
                    &raw_clone,
                    HeaderValues::Config,
                    None,
                    &cache_clone,
                )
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
            resolve_request_headers_with_cache(&r1a, HeaderValues::Config, None, &c1a).await
        });
        let c1b = Arc::clone(&cache);
        let r1b = raw1.clone();
        let h2 = tokio::spawn(async move {
            resolve_request_headers_with_cache(&r1b, HeaderValues::Config, None, &c1b).await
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
            resolve_request_headers_with_cache(&r2a, HeaderValues::Config, None, &c2a).await
        });
        let c2b = Arc::clone(&cache);
        let r2b = raw2.clone();
        let w2 = tokio::spawn(async move {
            resolve_request_headers_with_cache(&r2b, HeaderValues::Config, None, &c2b).await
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
            resolve_request_headers_with_cache(&r2c, HeaderValues::Config, None, &c2c).await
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
            resolve_request_headers_with_cache(&r_old, HeaderValues::Config, None, &c_old).await
        });
        wait_for_file(&started1).await;
        wait_for_waiters(&cache, &cmd1_text, 1).await;

        cache.invalidate();

        let c_new = Arc::clone(&cache);
        let r_new = raw1.clone();
        let new_waiter = tokio::spawn(async move {
            resolve_request_headers_with_cache(&r_new, HeaderValues::Config, None, &c_new).await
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

        let follow =
            resolve_request_headers_with_cache(&raw1, HeaderValues::Config, None, &cache).await;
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
            resolve_request_headers_with_cache(&r_fail_old, HeaderValues::Config, None, &c_fail_old)
                .await
        });
        wait_for_file(&fail_started1).await;
        wait_for_waiters(&cache, &fail_cmd_text, 1).await;

        cache.invalidate();

        std::fs::write(&fail_release1, b"").unwrap();
        let old_fail_res = old_fail_waiter.await.unwrap();
        assert!(old_fail_res.pairs.is_empty());
        assert!(!old_fail_res.has_dynamic_values);

        let recovered =
            resolve_request_headers_with_cache(&fail_raw, HeaderValues::Config, None, &cache).await;
        assert_eq!(
            recovered.pairs,
            vec![("X-Fence-Fail".to_string(), "recovered-val".to_string())]
        );
        assert!(recovered.has_dynamic_values);
        assert_eq!(runs(&fail_count), 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn header_command_cache_expires_ttl_and_evicts_over_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let count_file = dir.path().join("ttl-count");
        let cmd = counter_cmd(&count_file, "echo ttl-val");
        let raw = vec![("X-Ttl".to_string(), cmd)];
        let cache = HeaderCommandCache::with_limits(
            COMMAND_TIMEOUT,
            FAILURE_BACKOFF,
            Duration::from_millis(120),
            2,
        );

        let first =
            resolve_request_headers_with_cache(&raw, HeaderValues::Config, None, &cache).await;
        assert_eq!(
            first.pairs,
            vec![("X-Ttl".to_string(), "ttl-val".to_string())]
        );
        assert_eq!(runs(&count_file), 1);

        let second =
            resolve_request_headers_with_cache(&raw, HeaderValues::Config, None, &cache).await;
        assert_eq!(
            second.pairs,
            vec![("X-Ttl".to_string(), "ttl-val".to_string())]
        );
        assert_eq!(runs(&count_file), 1);

        tokio::time::sleep(Duration::from_millis(180)).await;
        let third =
            resolve_request_headers_with_cache(&raw, HeaderValues::Config, None, &cache).await;
        assert_eq!(
            third.pairs,
            vec![("X-Ttl".to_string(), "ttl-val".to_string())]
        );
        assert_eq!(runs(&count_file), 2);

        for i in 0..4 {
            let other = format!("echo v-{i}");
            assert_eq!(
                cache.resolve_command(&other, None).await.as_deref(),
                Some(format!("v-{i}").as_str())
            );
        }
        assert!(cache.inner.state.lock().unwrap().entries.len() <= 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn header_command_cache_in_flight_invalidate_keys_resists_eviction_aba() {
        let dir = tempfile::tempdir().unwrap();
        let started = dir.path().join("started");
        let release = dir.path().join("release");
        let cmd_text = format!(
            "touch {}; while [ ! -f {} ]; do sleep 0.01; done; echo stale-val",
            sh_quote(&started.to_string_lossy()),
            sh_quote(&release.to_string_lossy()),
        );
        let key = CommandCacheKey {
            cwd: None,
            cmd_text: cmd_text.clone(),
        };
        let cache = HeaderCommandCache::with_limits(
            Duration::from_secs(10),
            Duration::from_secs(30),
            DEFAULT_COMMAND_CACHE_TTL,
            1,
        );

        let inflight = tokio::spawn({
            let cache = HeaderCommandCache {
                inner: Arc::clone(&cache.inner),
            };
            let cmd_text = cmd_text.clone();
            async move { cache.resolve_command(&cmd_text, None).await }
        });
        wait_for_file(&started).await;

        // Invalidate the in-flight key, then trigger capacity eviction with unrelated entries.
        cache.invalidate_keys(std::slice::from_ref(&key));
        assert_eq!(
            cache.resolve_command("echo x1", None).await.as_deref(),
            Some("x1")
        );
        assert_eq!(
            cache.resolve_command("echo x2", None).await.as_deref(),
            Some("x2")
        );

        std::fs::write(&release, b"").unwrap();
        assert_eq!(inflight.await.unwrap().as_deref(), Some("stale-val"));
        assert!(
            !cache.inner.state.lock().unwrap().entries.contains_key(&key),
            "invalidated stale command result must never be written back after eviction"
        );
    }
}
