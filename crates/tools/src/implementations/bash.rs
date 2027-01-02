use std::ffi::OsStr;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::net::unix::pipe::Receiver;
use tokio::sync::mpsc::Sender;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::backends::{
    command_model_text, BackendShell, ByteStream, CommandBackend, CommandCompletion, CommandExit,
    CommandHandle, CommandOutput, CommandSpec, NativeCommandBackend, RawLogSink, ReadonlyEnvPolicy,
};
use crate::bridge::BashRegistry;
use crate::presentation::{clamp_display_text, ExecuteDisplay, ToolDisplayData, MAX_DISPLAY_BYTES};
use crate::process_group::{
    pgid_has_live_members, poll_leader_unreaped, reap_leader, spawn_tracked_pgid_leader,
    stop_leader, terminate_controlled_pgid, wait_leader_unreaped, ChildOwnershipGuard, LeaderExit,
};
use crate::shell_state::{private_state_file, ShellState, READONLY_STARTUP_ENV_KEYS};
use crate::tasks::{
    CommandLaunch, OutputActivity, TaskRegistry, TaskStatus, TerminationReason, DEFAULT_PIPE_DRAIN,
    SNAPSHOT_INTERVAL, STOP_POST_KILL_DRAIN,
};
use crate::tool::{
    ClassifierProjection, ShellDispatchCheck, Tool, ToolContext, ToolControl, ToolOutputDelta,
    ToolRunResult,
};
use crate::ShellEnvironmentEvidence;

pub const DEFAULT_BACKGROUND_MAX_RUNTIME: Duration = Duration::from_secs(36_000);
pub(super) const MAX_TIMEOUT_MS: u64 = 300_000;

// The shared lenient parser routes integers through i64. Accept the full u64
// range for timeouts before applying the tool's cap, preserving older inputs.
pub(super) fn deserialize_timeout_ms<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    if let Some(ms) = value
        .as_u64()
        .or_else(|| value.as_str()?.trim().parse().ok())
    {
        return Ok(Some(ms));
    }
    crate::serde_lenient::deserialize_lenient_option_u64(value).map_err(serde::de::Error::custom)
}

pub(crate) const ANTI_HANG_DEFAULTS: [(&str, &str); 4] = [
    ("TERM", "dumb"),
    ("GIT_PAGER", "cat"),
    ("PAGER", "cat"),
    ("NO_COLOR", "1"),
];

const OUTPUT_BUDGET: usize = 32 * 1024;
const STREAM_FLUSH: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BashArgs {
    #[schemars(
        description = "The bash command to run (stdin is closed; use non-interactive flags such as -y or --no-pager)."
    )]
    pub command: String,
    #[serde(default, deserialize_with = "deserialize_timeout_ms")]
    #[schemars(
        with = "crate::schema::IntegerSchema",
        description = "Total timeout in ms. Positive values are capped at 300000 ms and the host limit. Omit or pass 0 for the host limit (default 10 hours)."
    )]
    pub timeout: Option<u64>,
    #[schemars(description = "Explain in one sentence why this command is needed.")]
    pub description: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_u64"
    )]
    #[schemars(
        with = "crate::schema::IntegerSchema",
        description = "Foreground wait in ms (default 30000). Use 0 for immediate background execution. Never append '&'."
    )]
    pub block_until_ms: Option<u64>,
}

impl BashArgs {
    /// Foreground-only roles never reserve a background task.
    pub fn effective_block_ms(&self, can_background: bool) -> Option<u64> {
        can_background.then_some(self.block_until_ms.unwrap_or(30_000))
    }

    /// A positive total deadline takes priority over both handoff triggers.
    pub fn guaranteed_foreground(&self, can_background: bool) -> bool {
        self.effective_block_ms(can_background).is_none_or(|block| {
            self.timeout.is_some_and(|ms| {
                ms > 0 && ms <= block && Duration::from_millis(ms) <= crate::tasks::QUIET_INTERVAL
            })
        })
    }

    fn normalized(mut self, can_background: bool) -> Result<Self, &'static str> {
        self.validate(can_background)?;
        self.block_until_ms = self.effective_block_ms(can_background);
        Ok(self)
    }

    fn validate(&self, can_background_bash: bool) -> Result<(), &'static str> {
        if !can_background_bash && self.block_until_ms.is_some() {
            return Err("background bash is disabled for this role");
        }
        Ok(())
    }

    /// Rebuild and validate the exact arguments before approval or reapproval.
    pub fn parse_for_role(
        raw: &serde_json::Value,
        can_background_bash: bool,
    ) -> Result<Self, String> {
        let args = Self::deserialize(raw).map_err(|err| {
            let clean = crate::sanitize_display_text(&err.to_string());
            clean[..crate::floor_char_boundary(&clean, 512)].to_owned()
        })?;
        args.normalized(can_background_bash).map_err(str::to_owned)
    }
}

pub struct BashTool {
    pub registry: Arc<BashRegistry>,
    pub state: Arc<Mutex<ShellState>>,
    pub tasks: Arc<TaskRegistry>,
    pub backend: Arc<dyn CommandBackend>,
    pub pipe_drain_timeout: Duration,
    pub background_max_runtime: Duration,
    pub can_background_bash: bool,
    pub auto_wake: bool,
    pub finish_policy: crate::FinishPolicy,
    pub defaults_seeded: AtomicBool,
}

impl BashTool {
    pub fn new(
        registry: Arc<BashRegistry>,
        state: Arc<Mutex<ShellState>>,
        tasks: Arc<TaskRegistry>,
    ) -> Self {
        Self {
            registry,
            state,
            tasks,
            backend: Arc::new(NativeCommandBackend::new()),
            pipe_drain_timeout: DEFAULT_PIPE_DRAIN,
            background_max_runtime: DEFAULT_BACKGROUND_MAX_RUNTIME,
            can_background_bash: true,
            auto_wake: true,
            finish_policy: crate::FinishPolicy::InteractiveRoot,
            defaults_seeded: AtomicBool::new(false),
        }
    }

    fn default_env_for_run(
        &self,
        evidence: Option<&ShellEnvironmentEvidence>,
    ) -> Vec<(&'static str, &'static str)> {
        if self.defaults_seeded.load(Ordering::Acquire) {
            return Vec::new();
        }
        if let Some(inherited) = evidence.and_then(ShellEnvironmentEvidence::native_inherited) {
            return ANTI_HANG_DEFAULTS
                .into_iter()
                .filter(|(key, _)| !inherited.contains_key(OsStr::new(key)))
                .collect();
        }
        match self.backend.readonly_env_policy() {
            ReadonlyEnvPolicy::Untrusted => Vec::new(),
            ReadonlyEnvPolicy::CleanIsolated => ANTI_HANG_DEFAULTS.to_vec(),
            ReadonlyEnvPolicy::InheritsHostProcess => ANTI_HANG_DEFAULTS
                .into_iter()
                .filter(|(key, _)| std::env::var_os(key).is_none())
                .collect(),
        }
    }

    fn record_native_state_dump(&self, file: Option<tempfile::NamedTempFile>) {
        if let Some(file) = file {
            if apply_state_dump(&self.state, file.path()) {
                self.defaults_seeded.store(true, Ordering::Release);
            }
        }
    }

    pub fn with_backend(mut self, backend: Arc<dyn CommandBackend>) -> Self {
        self.backend = backend;
        self
    }

    fn background_policy(&self) -> crate::BackgroundTaskPolicy {
        crate::BackgroundTaskPolicy {
            can_background_bash: self.can_background_bash,
            auto_wake: self.auto_wake,
            finish_policy: self.finish_policy,
        }
    }

    pub fn with_can_background_bash(mut self, enabled: bool) -> Self {
        self.can_background_bash = enabled;
        self
    }

    pub fn with_background_max_runtime(mut self, timeout: Duration) -> Self {
        self.background_max_runtime = timeout;
        self
    }

    pub fn with_pipe_drain_timeout(mut self, timeout: Duration) -> Self {
        self.pipe_drain_timeout = timeout;
        self
    }
}

pub fn clamp_timeout(ms: Option<u64>) -> u64 {
    match ms {
        None | Some(0) => 120_000,
        Some(ms) => ms.min(MAX_TIMEOUT_MS),
    }
}

pub fn truncate_head_tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let keep = max / 2;
    let head = crate::paths::floor_char_boundary(s, keep);
    let tail_start = crate::paths::ceil_char_boundary(s, s.len() - keep);
    format!(
        "{}\n\n[truncated {} bytes]\n\n{}",
        &s[..head],
        s.len() - max,
        &s[tail_start..]
    )
}

struct Capped {
    text: String,
}

struct CappedAcc {
    head: Vec<u8>,
    tail: Vec<u8>,
    total: usize,
    budget: usize,
}

impl CappedAcc {
    fn new(budget: usize) -> Self {
        Self {
            head: Vec::new(),
            tail: Vec::new(),
            total: 0,
            budget,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        let keep = self.budget / 2;
        self.total += chunk.len();
        if self.head.len() < keep {
            let take = (keep - self.head.len()).min(chunk.len());
            self.head.extend_from_slice(&chunk[..take]);
            if take < chunk.len() {
                push_tail(&mut self.tail, keep, &chunk[take..]);
            }
        } else {
            push_tail(&mut self.tail, keep, chunk);
        }
    }

    fn text(&self) -> String {
        if self.total <= self.budget {
            let mut all = self.head.clone();
            all.extend_from_slice(&self.tail);
            String::from_utf8_lossy(&all).into_owned()
        } else {
            let head_s = String::from_utf8_lossy(&self.head);
            let tail_s = String::from_utf8_lossy(&self.tail);
            format!(
                "{head_s}\n\n[truncated {} bytes]\n\n{tail_s}",
                self.total.saturating_sub(self.budget)
            )
        }
    }
}

struct LiveParts {
    stdout: String,
    stderr: String,
}

struct LivePublish {
    combined: Arc<Mutex<String>>,
    parts: Arc<Mutex<LiveParts>>,
    is_stderr: bool,
}

impl LivePublish {
    fn set(&self, text: String) {
        let formatted = {
            let mut parts = self.parts.lock().expect("live parts");
            if self.is_stderr {
                parts.stderr = text;
            } else {
                parts.stdout = text;
            }
            combined_output(&parts.stdout, &parts.stderr)
        };
        *self.combined.lock().expect("task output") = formatted;
    }
}

fn summary(args: &BashArgs) -> String {
    match args.description.as_deref() {
        Some(desc) if !desc.is_empty() => format!("{desc}\n$ {}", args.command),
        _ => args.command.clone(),
    }
}

fn push_tail(tail: &mut Vec<u8>, keep: usize, data: &[u8]) {
    tail.extend_from_slice(data);
    if tail.len() > keep {
        let excess = tail.len() - keep;
        tail.drain(..excess);
    }
}

fn complete_utf8_prefix(bytes: &[u8]) -> usize {
    let mut offset = 0;
    while offset < bytes.len() {
        match std::str::from_utf8(&bytes[offset..]) {
            Ok(_) => return bytes.len(),
            Err(error) => match error.error_len() {
                Some(invalid) => offset += error.valid_up_to() + invalid,
                None => return offset + error.valid_up_to(),
            },
        }
    }
    bytes.len()
}

fn flush_stream(pending: &mut Vec<u8>, emit_len: usize, output: Option<&Sender<ToolOutputDelta>>) {
    if emit_len == 0 {
        return;
    }
    if let Some(tx) = output {
        let text = String::from_utf8_lossy(&pending[..emit_len]).into_owned();
        let _ = tx.try_send(ToolOutputDelta { text, bytes: None });
    }
    pending.drain(..emit_len);
}

fn push_stream(pending: &mut Vec<u8>, chunk: &[u8], output: Option<&Sender<ToolOutputDelta>>) {
    if output.is_none() {
        return;
    }
    let mut start = 0;
    for (i, byte) in chunk.iter().copied().enumerate() {
        if byte == b'\n' {
            pending.extend_from_slice(&chunk[start..=i]);
            let emit_len = pending.len();
            flush_stream(pending, emit_len, output);
            start = i + 1;
        }
    }
    if start < chunk.len() {
        pending.extend_from_slice(&chunk[start..]);
    }
    while pending.len() >= STREAM_FLUSH {
        let emit_len = complete_utf8_prefix(&pending[..STREAM_FLUSH]);
        if emit_len == 0 {
            break;
        }
        flush_stream(pending, emit_len, output);
    }
}

const MAX_PRE_PROMOTE_LOG_BUF: usize = 4 * 1024 * 1024;
const FOREGROUND_ROLLING_TAIL_BYTES: usize = MAX_DISPLAY_BYTES * 2;

enum LogSink {
    Buffer {
        bytes: Vec<u8>,
        dropped: u64,
        spill_store: Option<Arc<crate::task_logs::TaskLogStore>>,
        spill_threshold: usize,
    },
    ForegroundSpilled {
        store: Arc<crate::task_logs::TaskLogStore>,
        id: String,
    },
    Attached(Arc<TaskRegistry>, String),
}

struct ForegroundOutputSink {
    activity: Option<OutputActivity>,
    total_bytes: u64,
    completed_lines: usize,
    last_line_bytes: usize,
    last_completed_line_bytes: usize,
    tail: Vec<u8>,
    tail_dropped: bool,
    tail_starts_at_line_boundary: bool,
    sink: LogSink,
}

impl ForegroundOutputSink {
    fn new_attached(tasks: Arc<TaskRegistry>, id: String) -> Self {
        Self {
            activity: None,
            total_bytes: 0,
            completed_lines: 0,
            last_line_bytes: 0,
            last_completed_line_bytes: 0,
            tail: Vec::new(),
            tail_dropped: false,
            tail_starts_at_line_boundary: true,
            sink: LogSink::Attached(tasks, id),
        }
    }

    fn new_foreground(
        spill_store: Option<Arc<crate::task_logs::TaskLogStore>>,
        allow_streaming_spill: bool,
    ) -> Self {
        let (spill_store, spill_threshold) = if allow_streaming_spill {
            match spill_store {
                Some(store) if store.is_persistent() => (Some(store), MAX_DISPLAY_BYTES),
                _ => (None, usize::MAX),
            }
        } else {
            (None, usize::MAX)
        };
        Self {
            activity: None,
            total_bytes: 0,
            completed_lines: 0,
            last_line_bytes: 0,
            last_completed_line_bytes: 0,
            tail: Vec::new(),
            tail_dropped: false,
            tail_starts_at_line_boundary: true,
            sink: LogSink::Buffer {
                bytes: Vec::new(),
                dropped: 0,
                spill_store,
                spill_threshold,
            },
        }
    }

    // Some backends can call the stream sink before returning the handle.
    // Keep those byte timestamps rather than replaying them at registration.
    fn start_external(
        &mut self,
        handle: &dyn CommandHandle,
        dispatched: tokio::time::Instant,
    ) -> tokio::time::Instant {
        let received = tokio::time::Instant::now();
        let trusted = handle.started_at().map(|at| at.min(received));
        // Dispatch consumes the wait and runtime budgets, but is not evidence
        // that a remote process was already running silently.
        let observable = trusted.unwrap_or(received);
        let observable = self
            .activity
            .as_mut()
            .map_or(observable, |a| a.include_start(observable));
        if self.activity.is_none() || handle.output_monitoring() != crate::OutputMonitoring::Stream
        {
            self.activity = Some(OutputActivity::for_handle(handle, observable));
        }
        trusted.unwrap_or(dispatched)
    }

    fn push(&mut self, chunk: &[u8]) {
        if !chunk.is_empty() && !matches!(self.sink, LogSink::Attached(..)) {
            self.activity
                .get_or_insert_with(|| OutputActivity::at(tokio::time::Instant::now()))
                .append(chunk.len());
        }
        self.total_bytes = self.total_bytes.saturating_add(chunk.len() as u64);
        for &b in chunk {
            if b == b'\n' {
                self.completed_lines += 1;
                self.last_completed_line_bytes = self.last_line_bytes;
                self.last_line_bytes = 0;
            } else {
                self.last_line_bytes += 1;
            }
        }
        self.tail.extend_from_slice(chunk);
        if self.tail.len() > FOREGROUND_ROLLING_TAIL_BYTES {
            let excess = self.tail.len() - FOREGROUND_ROLLING_TAIL_BYTES;
            self.tail_starts_at_line_boundary = self.tail[excess - 1] == b'\n';
            self.tail_dropped = true;
            self.tail.drain(..excess);
        }

        match &mut self.sink {
            LogSink::Buffer {
                bytes,
                dropped,
                spill_store,
                spill_threshold,
            } => {
                if let Some(store) = spill_store.as_ref() {
                    if bytes.len().saturating_add(chunk.len()) > *spill_threshold {
                        if let Some(id) = store.begin_foreground_log() {
                            let existing = std::mem::take(bytes);
                            if !existing.is_empty() {
                                store.append_chunk(&id, &existing);
                            }
                            store.append_chunk(&id, chunk);
                            let store = Arc::clone(store);
                            self.sink = LogSink::ForegroundSpilled { store, id };
                            return;
                        }
                        *spill_store = None;
                    }
                }
                let take = MAX_PRE_PROMOTE_LOG_BUF
                    .saturating_sub(bytes.len())
                    .min(chunk.len());
                bytes.extend_from_slice(&chunk[..take]);
                *dropped += (chunk.len() - take) as u64;
            }
            LogSink::ForegroundSpilled { store, id } => {
                store.append_chunk(id, chunk);
            }
            LogSink::Attached(registry, id) => {
                registry.append_log_chunk(id, chunk);
            }
        }
    }

    fn attach_background(&mut self, tasks: &Arc<TaskRegistry>, bg_id: &str) {
        let prev = std::mem::replace(
            &mut self.sink,
            LogSink::Attached(Arc::clone(tasks), bg_id.to_string()),
        );
        match prev {
            LogSink::Buffer { bytes, dropped, .. } => {
                if !bytes.is_empty() {
                    if let Some(store) = tasks.log_store() {
                        store.append_chunk(bg_id, &bytes);
                    }
                }
                if dropped > 0 {
                    tasks.mark_log_truncated(bg_id, dropped);
                }
            }
            LogSink::ForegroundSpilled { store, id } => {
                store.promote_foreground_log(&id, bg_id);
            }
            LogSink::Attached(..) => {}
        }
    }

    fn total_lines(&self) -> usize {
        self.completed_lines + usize::from(self.last_line_bytes > 0)
    }

    fn is_spilled(&self) -> bool {
        matches!(self.sink, LogSink::ForegroundSpilled { .. })
    }

    fn has_dropped(&self) -> bool {
        matches!(self.sink, LogSink::Buffer { dropped, .. } if dropped > 0)
    }
}

async fn read_pipe<R: AsyncRead + Unpin>(
    mut reader: R,
    budget: usize,
    live: Option<LivePublish>,
    output: Option<Sender<ToolOutputDelta>>,
    log_sink: Arc<Mutex<ForegroundOutputSink>>,
) -> Capped {
    let mut acc = CappedAcc::new(budget);
    let mut buf = vec![0u8; 8192];
    let mut pending = Vec::new();

    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                let chunk = &buf[..n];
                acc.push(chunk);
                if let Some(ref live) = live {
                    live.set(acc.text());
                }
                push_stream(&mut pending, chunk, output.as_ref());
                let mut sink = log_sink.lock().unwrap();
                sink.push(chunk);
            }
            Err(_) => break,
        }
    }

    let emit_len = pending.len();
    flush_stream(&mut pending, emit_len, output.as_ref());

    let text = acc.text();
    if let Some(ref live) = live {
        live.set(text.clone());
    }
    Capped { text }
}

fn combined_output(stdout: &str, stderr: &str) -> String {
    let mut body = String::new();
    if !stdout.is_empty() {
        body.push_str(stdout);
        if !stdout.ends_with('\n') {
            body.push('\n');
        }
    }
    if !stderr.is_empty() {
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(stderr);
        if !stderr.ends_with('\n') {
            body.push('\n');
        }
    }
    body
}

fn prompt_text_from_combined(mut combined: String, outcome: impl std::fmt::Display) -> String {
    if !combined.is_empty() && !combined.ends_with('\n') {
        combined.push('\n');
    }
    use std::fmt::Write;
    let _ = write!(combined, "{outcome}");
    combined
}

fn format_byte_size(bytes: usize) -> String {
    if bytes >= 1024 && bytes.is_multiple_of(1024) {
        format!("{}KB", bytes / 1024)
    } else if bytes >= 1024 {
        format!("{:.1}KB ({bytes} bytes)", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} bytes")
    }
}

enum ForegroundLogOutcome {
    Full(std::path::PathBuf),
    Incomplete {
        path: std::path::PathBuf,
        reason: String,
    },
    Unavailable(String),
}

fn foreground_footer_multiline(
    start_line: usize,
    end_line: usize,
    log: &ForegroundLogOutcome,
) -> String {
    match log {
        ForegroundLogOutcome::Full(path) => format!(
            "[Showing lines {start_line}-{end_line} of {end_line} (output truncated at 16KB). Full output: {}. Use read_file with offset/limit to paginate.]",
            path.display()
        ),
        ForegroundLogOutcome::Incomplete { path, reason } => format!(
            "[Showing lines {start_line}-{end_line} of {end_line} (output truncated at 16KB). Partial output ({reason}): {}. Use read_file with offset/limit to read captured lines.]",
            path.display()
        ),
        ForegroundLogOutcome::Unavailable(reason) => format!(
            "[Showing lines {start_line}-{end_line} of {end_line} (output truncated at 16KB). Full output unavailable ({reason}). Only rerun with narrower output if safe to repeat.]"
        ),
    }
}

fn foreground_footer_single_line(
    shown_bytes: usize,
    line_no: usize,
    line_bytes: usize,
    log: &ForegroundLogOutcome,
) -> String {
    let shown = format_byte_size(shown_bytes);
    let line_size = format_byte_size(line_bytes);
    match log {
        ForegroundLogOutcome::Full(path) => format!(
            "[Showing last {shown} of line {line_no} (line is {line_size}, output truncated at 16KB). Full output: {}. Use read_file with offset/limit to inspect.]",
            path.display()
        ),
        ForegroundLogOutcome::Incomplete { path, reason } => format!(
            "[Showing last {shown} of line {line_no} (line is {line_size}, output truncated at 16KB). Partial output ({reason}): {}. Use read_file with offset/limit to inspect.]",
            path.display()
        ),
        ForegroundLogOutcome::Unavailable(reason) => format!(
            "[Showing last {shown} of line {line_no} (line is {line_size}, output truncated at 16KB). Full output unavailable ({reason}). Only rerun with narrower output if safe to repeat.]"
        ),
    }
}

fn render_truncated_foreground_prompt(
    sink: &ForegroundOutputSink,
    outcome: &str,
    log: &ForegroundLogOutcome,
) -> String {
    let mut skipped = 0usize;
    if sink.tail_dropped {
        while skipped < sink.tail.len() && (sink.tail[skipped] & 0b1100_0000) == 0b1000_0000 {
            skipped += 1;
        }
    }
    let decoded = String::from_utf8_lossy(&sink.tail[skipped..]);
    let trimmed_decoded = decoded.strip_suffix('\n').unwrap_or(decoded.as_ref());
    let lines: Vec<&str> = if trimmed_decoded.is_empty() {
        Vec::new()
    } else {
        trimmed_decoded.split('\n').collect()
    };
    let first_line_partial =
        sink.tail_dropped && (!sink.tail_starts_at_line_boundary || skipped > 0);
    let usable_start = usize::from(first_line_partial && lines.len() > 1);
    let total_lines = sink.total_lines().max(lines.len()).max(1);

    let outcome_tail = if outcome.is_empty() {
        String::new()
    } else {
        format!("\n{outcome}")
    };

    // Reserve enough space for the largest multiline notice before packing lines.
    let probe_footer = foreground_footer_multiline(total_lines, total_lines, log);
    let fixed_overhead = 1usize
        .saturating_add(probe_footer.len())
        .saturating_add(outcome_tail.len());
    let content_budget = MAX_DISPLAY_BYTES.saturating_sub(fixed_overhead);

    let mut chosen: Vec<&str> = Vec::new();
    let mut used_bytes = 0usize;
    for &line in lines[usable_start..].iter().rev() {
        let extra = line.len() + usize::from(!chosen.is_empty());
        if used_bytes + extra > content_budget {
            break;
        }
        chosen.push(line);
        used_bytes += extra;
    }
    chosen.reverse();

    let (body, footer) = if !chosen.is_empty() {
        let shown = chosen.len();
        let end_line = total_lines.max(shown);
        let start_line = end_line - shown + 1;
        (
            chosen.join("\n"),
            foreground_footer_multiline(start_line, end_line, log),
        )
    } else if let Some(&last_line) = lines.last() {
        let line_no = total_lines.max(1);
        let raw_last_line_bytes = if sink.last_line_bytes > 0 {
            sink.last_line_bytes
        } else {
            sink.last_completed_line_bytes
        };
        let line_bytes = raw_last_line_bytes.max(last_line.len());
        let single_probe = foreground_footer_single_line(
            MAX_DISPLAY_BYTES.saturating_sub(1),
            line_no,
            line_bytes,
            log,
        );
        let single_budget = MAX_DISPLAY_BYTES.saturating_sub(
            1usize
                .saturating_add(single_probe.len())
                .saturating_add(outcome_tail.len()),
        );
        let slice = if last_line.len() > single_budget {
            let start = crate::paths::ceil_char_boundary(
                last_line,
                last_line.len().saturating_sub(single_budget),
            );
            &last_line[start..]
        } else {
            last_line
        };
        (
            slice.to_string(),
            foreground_footer_single_line(slice.len(), line_no, line_bytes, log),
        )
    } else {
        (
            String::new(),
            foreground_footer_multiline(total_lines, total_lines, log),
        )
    };

    let mut assembled = if body.is_empty() {
        format!("{footer}{outcome_tail}")
    } else {
        format!("{body}\n{footer}{outcome_tail}")
    };
    if assembled.len() > MAX_DISPLAY_BYTES {
        let excess = assembled.len() - MAX_DISPLAY_BYTES;
        if body.len() > excess {
            let keep = body.len() - excess;
            let trimmed = &body[..crate::paths::floor_char_boundary(&body, keep)];
            assembled = if trimmed.is_empty() {
                format!("{footer}{outcome_tail}")
            } else {
                format!("{trimmed}\n{footer}{outcome_tail}")
            };
        }
        if assembled.len() > MAX_DISPLAY_BYTES {
            let end = crate::paths::floor_char_boundary(&assembled, MAX_DISPLAY_BYTES);
            assembled.truncate(end);
        }
    }
    assembled
}

enum Handoff {
    Limit,
    Stall,
}

impl Handoff {
    // Hold this guard through registration and attachment. A byte that
    // invalidates a candidate before this point keeps the command foreground.
    fn claim(
        self,
        sink: &Mutex<ForegroundOutputSink>,
    ) -> Option<std::sync::MutexGuard<'_, ForegroundOutputSink>> {
        let mut guard = sink.lock().unwrap();
        if matches!(self, Self::Stall) {
            guard
                .activity
                .as_mut()?
                .raise_if_due(tokio::time::Instant::now())?;
        }
        Some(guard)
    }
}

// Keep exit, cancellation and the total deadline armed while sampling.
async fn foreground_stall(sink: &Mutex<ForegroundOutputSink>, handle: Option<&dyn CommandHandle>) {
    let snapshot = handle.filter(|h| h.output_monitoring() == crate::OutputMonitoring::Snapshot);
    loop {
        let next = sink
            .lock()
            .unwrap()
            .activity
            .as_ref()
            .and_then(OutputActivity::next_stall_at);
        let wake = match (next, snapshot) {
            (Some(at), None) => at,
            (at, Some(_)) => {
                let poll = tokio::time::Instant::now() + SNAPSHOT_INTERVAL;
                at.map_or(poll, |at| at.min(poll))
            }
            (None, None) => return std::future::pending().await,
        };
        tokio::time::sleep_until(wake).await;
        if let Some(handle) = snapshot {
            let sample = OutputActivity::sample(handle).await;
            sink.lock()
                .unwrap()
                .activity
                .as_mut()
                .expect("foreground")
                .update_sample(sample);
        }
        if sink
            .lock()
            .unwrap()
            .activity
            .as_ref()
            .and_then(OutputActivity::next_stall_at)
            .is_some_and(|at| at <= tokio::time::Instant::now())
        {
            return;
        }
    }
}

fn background_prompt(
    tasks: &TaskRegistry,
    output: &str,
    id: &str,
    output_file: Option<&std::path::Path>,
    policy: crate::BackgroundTaskPolicy,
    deferred: bool,
    summary: String,
) -> ToolRunResult {
    let guidance = policy.finish_guidance();
    let example = format!(
            "Use get_task_output for {id} with a positive timeout suited to expected duration or timeout:0 for a snapshot. \
             On suspected_stall, inspect output, logs or source. Silence and query deadlines alone cannot prove a hang. \
             To stop a confirmed hang or close a service you own, call kill_task with only task_id and verify the final status and cleanup."
        );
    let pending = deferred
        .then(|| tasks.stall(id))
        .flatten()
        .filter(|(_, _, new)| *new);
    let progress = if deferred {
        pending.as_ref().map(|(_, p, _)| *p)
    } else {
        tasks.take_handoff_stall(id)
    };
    let alert = progress.map_or_else(String::new, |p| {
        format!(
            "wait_reason: suspected_stall\nidle_ms: {}\nstall_count: {}\n",
            p.idle_ms, p.stall_count
        )
    });
    let empty_tail = if deferred && pending.is_some() && output.is_empty() {
        "output_tail: \"\"\n"
    } else {
        ""
    };
    let id_line = format!("task_id: {id}\n");
    let launch = format!("{id_line}auto_wake: {}\n", policy.auto_wake);
    let suffix = format!(
        "{launch}{alert}{empty_tail}{} {guidance}\n\
         {example} Tool success does not imply a successful command exit.\n",
        policy.wake_guidance()
    );
    let (text, offset, tail_len) = render_background(output, output_file, &suffix);
    let mut result = ToolRunResult::new(true, text, summary);
    if let (Some((e, _, _)), Some(offset)) = (pending, offset) {
        let text = &result.prompt_text;
        let end = offset + suffix.len();
        let task_id_line = Some(crate::TaskVisibleProof {
            offset,
            line: id_line,
        });
        let alert_offset = offset + launch.len();
        // The log location follows the host suffix on spill. Otherwise
        // certify the actual rendered tail, never the truncation notice.
        let material = if end < text.len() {
            Some(crate::TaskVisibleProof {
                offset: end,
                line: text[end..].into(),
            })
        } else if tail_len > 0 {
            let start = crate::paths::ceil_char_boundary(text, tail_len.saturating_sub(512));
            Some(crate::TaskVisibleProof {
                offset: start,
                line: text[start..tail_len].into(),
            })
        } else if !empty_tail.is_empty() {
            Some(crate::TaskVisibleProof {
                offset: alert_offset + alert.len(),
                line: empty_tail.into(),
            })
        } else {
            None
        };
        // Only these three lines depend on the alert still being current.
        let alert = crate::TaskVisibleProof {
            offset: alert_offset,
            line: alert,
        };
        result.stalls.push((
            e,
            crate::StallDiagnostic {
                task_id_line,
                alert,
                material,
            },
        ));
    }
    result
}

fn render_background(
    output: &str,
    output_file: Option<&std::path::Path>,
    suffix: &str,
) -> (String, Option<usize>, usize) {
    let full_sep = if !output.is_empty() && !output.ends_with('\n') {
        "\n"
    } else {
        ""
    };
    if output.len() + full_sep.len() + suffix.len() <= MAX_DISPLAY_BYTES {
        return (
            format!("{output}{full_sep}{suffix}"),
            Some(output.len() + full_sep.len()),
            output.len(),
        );
    }
    let notice = match output_file {
        Some(path) => format!(
            "[truncated - use read_file on output_file for full content]\n{suffix}output_file: {}\n",
            path.display()
        ),
        None => format!("[truncated - full output file unavailable]\n{suffix}"),
    };
    let budget = MAX_DISPLAY_BYTES.saturating_sub(notice.len().saturating_add(1));
    if budget == 0 {
        return (
            notice[..crate::paths::floor_char_boundary(&notice, MAX_DISPLAY_BYTES)].to_string(),
            None,
            0,
        );
    }
    let start = crate::paths::ceil_char_boundary(output, output.len().saturating_sub(budget));
    let tail = &output[start..];
    let sep = if tail.is_empty() || tail.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    // Only the host notice is searched, never the untrusted command output.
    let offset = notice.find(suffix).map(|i| tail.len() + sep.len() + i);
    (format!("{tail}{sep}{notice}"), offset, tail.len())
}

fn backend_failure(summary: String, phase: &str, err: crate::BackendError) -> ToolRunResult {
    use crate::BackendErrorKind;
    let outcome = if err.kind() == BackendErrorKind::Cancelled {
        protocol::InvocationOutcome::Cancelled
    } else {
        protocol::InvocationOutcome::Failed
    };
    // Backend messages can contain client responses, environment values or
    // command output. Only controlled categories reach model-visible history.
    let detail = match err.kind() {
        BackendErrorKind::NotFound => "resource not found",
        BackendErrorKind::Denied
            if err.message == "sandbox required but no OS sandbox is available" =>
        {
            "sandbox required but no OS sandbox is available"
        }
        BackendErrorKind::Denied => "permission denied",
        BackendErrorKind::Unsupported => "operation unsupported",
        BackendErrorKind::Conflict => "operation conflict",
        BackendErrorKind::CommitUnknown => "operation outcome unconfirmed",
        BackendErrorKind::Cancelled => "cancelled",
        BackendErrorKind::Io => "backend I/O error",
    };
    ToolRunResult::from_outcome(
        outcome,
        format!("failed to {phase} command: {detail}"),
        summary,
    )
}

fn backend_spawn_failed(summary: String, err: crate::BackendError) -> ToolRunResult {
    backend_failure(summary, "spawn", err)
}

fn split_live(live: Option<Arc<Mutex<String>>>) -> (Option<LivePublish>, Option<LivePublish>) {
    let combined = match live {
        Some(combined) => combined,
        None => return (None, None),
    };
    let parts = Arc::new(Mutex::new(LiveParts {
        stdout: String::new(),
        stderr: String::new(),
    }));
    (
        Some(LivePublish {
            combined: combined.clone(),
            parts: parts.clone(),
            is_stderr: false,
        }),
        Some(LivePublish {
            combined,
            parts,
            is_stderr: true,
        }),
    )
}

fn take_pipes(
    rx_stdout: tokio::net::unix::pipe::Receiver,
    rx_stderr: tokio::net::unix::pipe::Receiver,
    live: Option<Arc<Mutex<String>>>,
    output: Option<Sender<ToolOutputDelta>>,
    log_sink: Arc<Mutex<ForegroundOutputSink>>,
) -> (JoinHandle<Capped>, JoinHandle<Capped>) {
    let (stdout_live, stderr_live) = split_live(live);
    let stdout_output = output.clone();
    let stderr_output = output;
    let stdout_sink = log_sink.clone();
    let stderr_sink = log_sink;

    let stdout_task = tokio::spawn(read_pipe(
        rx_stdout,
        OUTPUT_BUDGET / 2,
        stdout_live,
        stdout_output,
        stdout_sink,
    ));
    let stderr_task = tokio::spawn(read_pipe(
        rx_stderr,
        OUTPUT_BUDGET / 2,
        stderr_live,
        stderr_output,
        stderr_sink,
    ));
    (stdout_task, stderr_task)
}

fn foreground_leader_reason(exit: &LeaderExit) -> TerminationReason {
    match exit {
        LeaderExit::Exited(code) => TerminationReason::Exited(*code),
        LeaderExit::Signaled(signal) => TerminationReason::Signaled(*signal),
        LeaderExit::OwnershipLost => TerminationReason::Unknown,
        LeaderExit::WaitError(error) => TerminationReason::WaitError(error.clone()),
    }
}

async fn stop_foreground(
    guard: &mut ChildOwnershipGuard,
    stdout: JoinHandle<Capped>,
    stderr: JoinHandle<Capped>,
    output: &Mutex<String>,
    mut outcome: String,
    (launch, stop_reason): (CommandLaunch, TerminationReason),
) -> (String, String) {
    let prior_exit = if guard.term_sent() {
        None
    } else {
        poll_leader_unreaped(guard)
    };
    let exit = stop_leader(guard).await;
    let reason = match prior_exit {
        Some(natural) => foreground_leader_reason(&natural),
        None if matches!(exit, LeaderExit::Signaled(libc::SIGTERM | libc::SIGKILL)) => stop_reason,
        None => foreground_leader_reason(&exit),
    };
    launch.record_foreground_exit(reason.clone(), true);
    let (drain_incomplete, stdout, stderr) =
        drain_pipes_bounded(stdout, stderr, STOP_POST_KILL_DRAIN).await;
    launch.record_foreground_exit(reason.clone(), drain_incomplete);
    let cleanup = terminate_controlled_pgid(guard, true).await;
    let cleanup_unconfirmed = reap_leader(guard).is_err() || cleanup.cleanup_unconfirmed;
    launch.finish_foreground(reason, cleanup_unconfirmed, drain_incomplete);
    if cleanup_unconfirmed {
        outcome.push_str("\ncleanup_unconfirmed: the command may still be running");
    }
    let combined = match (stdout, stderr) {
        (Some(out), Some(err)) => combined_output(&out, &err),
        _ => output.lock().expect("task output").clone(),
    };
    (combined, outcome)
}

async fn drain_pipes_bounded(
    stdout_task: JoinHandle<Capped>,
    stderr_task: JoinHandle<Capped>,
    drain_timeout: Duration,
) -> (bool, Option<String>, Option<String>) {
    let mut stdout_handle = stdout_task;
    let mut stderr_handle = stderr_task;

    let drain_fut = async {
        let (out_res, err_res) = tokio::join!(&mut stdout_handle, &mut stderr_handle);
        (out_res.ok().map(|c| c.text), err_res.ok().map(|c| c.text))
    };

    match tokio::time::timeout(drain_timeout, drain_fut).await {
        Ok((out, err)) => (false, out, err),
        Err(_) => {
            stdout_handle.abort();
            stderr_handle.abort();
            (true, None, None)
        }
    }
}

async fn drain_background_pipes(
    mut stdout: JoinHandle<Capped>,
    mut stderr: JoinHandle<Capped>,
    timeout: Duration,
    stop: Option<&tokio::sync::Notify>,
) -> (bool, Option<String>, Option<String>, bool) {
    let (result, stopped) = {
        let drain = async {
            let (out, err) = tokio::join!(&mut stdout, &mut stderr);
            (out.ok().map(|c| c.text), err.ok().map(|c| c.text))
        };
        tokio::select! {
            biased;
            result = drain => (Some(result), false),
            _ = async {
                match stop {
                    Some(notify) => notify.notified().await,
                    None => std::future::pending().await,
                }
            } => (None, true),
            _ = tokio::time::sleep(timeout) => (None, false),
        }
    };
    match result {
        Some((out, err)) => (false, out, err, false),
        None => {
            stdout.abort();
            stderr.abort();
            (true, None, None, stopped)
        }
    }
}

async fn drain_foreground_pipes(
    mut stdout: JoinHandle<Capped>,
    mut stderr: JoinHandle<Capped>,
    timeout: Duration,
    tasks: &TaskRegistry,
    cancel: &tokio_util::sync::CancellationToken,
) -> (bool, Option<String>, Option<String>, bool) {
    let (result, cancelled) = {
        let drain = async {
            let (out, err) = tokio::join!(&mut stdout, &mut stderr);
            (out.ok().map(|c| c.text), err.ok().map(|c| c.text))
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => (None, true),
            _ = tasks.native_shutdown_requested() => (None, true),
            result = drain => (Some(result), false),
            _ = tokio::time::sleep(timeout) => (None, false),
        }
    };
    match result {
        Some((out, err)) => (false, out, err, false),
        None => {
            stdout.abort();
            stderr.abort();
            (true, None, None, cancelled)
        }
    }
}

async fn cleanup_with_deadline(
    guard: &mut ChildOwnershipGuard,
    deadline: Option<tokio::time::Instant>,
    tasks: &TaskRegistry,
    cancel: &tokio_util::sync::CancellationToken,
) -> (crate::process_group::PgidCleanupOutcome, bool, bool) {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => (terminate_controlled_pgid(guard, true).await, false, true),
        _ = tasks.native_shutdown_requested() => (terminate_controlled_pgid(guard, true).await, false, true),
        outcome = terminate_controlled_pgid(guard, false) => (outcome, false, false),
        _ = async {
            if let Some(at) = deadline { tokio::time::sleep_until(at).await }
            else { std::future::pending().await }
        } => (terminate_controlled_pgid(guard, true).await, true, false),
    }
}

fn spawn_failed(summary: String, err: impl std::fmt::Display) -> ToolRunResult {
    ToolRunResult::new(false, format!("failed to spawn command: {err}"), summary)
}

fn execute_display(
    command: &str,
    task_id: Option<String>,
    terminal_id: Option<String>,
) -> ToolDisplayData {
    ToolDisplayData::Execute(ExecuteDisplay {
        command: clamp_display_text(command, MAX_DISPLAY_BYTES),
        task_id,
        terminal_id,
    })
}

fn foreground_result(
    ok: bool,
    prompt_text: String,
    summary: String,
    command: &str,
    terminal_id: Option<String>,
) -> ToolRunResult {
    let result = ToolRunResult::new(ok, prompt_text, summary);
    if ok {
        result.with_display(execute_display(command, None, terminal_id))
    } else {
        result
    }
}

enum ShellLaunchError {
    StateChanged,
    Cancelled,
    Native(std::io::Error),
    Backend(Box<crate::BackendError>),
}

impl From<crate::BackendError> for ShellLaunchError {
    fn from(err: crate::BackendError) -> Self {
        if err.is_shell_dispatch_recheck() {
            Self::StateChanged
        } else {
            Self::Backend(Box::new(err))
        }
    }
}

impl ShellLaunchError {
    fn check(decision: ShellDispatchCheck) -> Result<(), Self> {
        match decision {
            ShellDispatchCheck::Proceed => Ok(()),
            ShellDispatchCheck::Recheck => Err(Self::StateChanged),
            ShellDispatchCheck::Cancelled => Err(Self::Cancelled),
        }
    }

    fn into_result(self, summary: String) -> ToolRunResult {
        match self {
            Self::StateChanged => {
                ToolRunResult::new(false, "", summary).with_control(ToolControl::ShellStateChanged)
            }
            Self::Cancelled => ToolRunResult::from_outcome(
                protocol::InvocationOutcome::Cancelled,
                "cancelled",
                summary,
            ),
            Self::Native(err) => spawn_failed(summary, err),
            Self::Backend(err) => backend_spawn_failed(summary, *err),
        }
    }
}

fn check_shell_dispatch(ctx: &ToolContext) -> ShellDispatchCheck {
    if ctx.cancel.is_cancelled() {
        return ShellDispatchCheck::Cancelled;
    }
    ctx.shell_dispatch_check
        .as_ref()
        .map_or(ShellDispatchCheck::Proceed, |check| check())
}

fn check_approved_shell_state(
    state: &ShellState,
    backend: &dyn CommandBackend,
    ctx: &ToolContext,
) -> ShellDispatchCheck {
    if ctx.cancel.is_cancelled() {
        return ShellDispatchCheck::Cancelled;
    }
    if ctx
        .approved_shell_state
        .as_ref()
        .is_some_and(|approved| approved.cwd != state.cwd || approved.exports != state.exports)
    {
        return ShellDispatchCheck::Recheck;
    }
    if let Some(approved) = &ctx.approved_shell_environment {
        let current = ShellEnvironmentEvidence::capture_for_exports(
            backend,
            &state.exports,
            ctx.read_only_bash,
        );
        if ctx.cancel.is_cancelled() {
            return ShellDispatchCheck::Cancelled;
        }
        if **approved != current {
            return ShellDispatchCheck::Recheck;
        }
    }
    ShellDispatchCheck::Proceed
}

fn apply_snapshot(state: &Mutex<ShellState>, snapshot: &crate::ShellStateSnapshot) {
    let mut guard = state.lock().expect("shell state");
    guard.cwd = snapshot.cwd.clone();
    guard.exports = snapshot.exports.clone();
}

fn apply_state_dump(state: &Mutex<ShellState>, path: &Path) -> bool {
    let Some(bytes) = crate::shell_state::read_state_dump_bounded(path) else {
        return false;
    };
    let mut guard = state.lock().expect("shell state");
    guard.apply_dump(&bytes)
}

fn foreground_exit_reason(exit: &CommandExit) -> TerminationReason {
    if exit.timed_out {
        TerminationReason::TimedOut
    } else if exit.cancelled {
        TerminationReason::SessionClosed
    } else if let Some(signal) = exit.signal {
        TerminationReason::Signaled(signal)
    } else if let Some(code) = exit.code {
        TerminationReason::Exited(code)
    } else {
        TerminationReason::Unknown
    }
}

fn fg_result(exit: &CommandExit) -> (bool, String) {
    if exit.timed_out {
        return (false, String::new());
    }
    if exit.cancelled {
        return (false, "cancelled".into());
    }
    match exit.code {
        Some(0) => (true, "exit: 0".into()),
        Some(code) => (false, format!("exit: {code}")),
        None => (false, "exit: signal".into()),
    }
}

fn stream_sink(ctx: &ToolContext) -> Option<Arc<dyn Fn(String) + Send + Sync>> {
    let tx = ctx.output.clone()?;
    Some(Arc::new(move |text: String| {
        let _ = tx.try_send(ToolOutputDelta { text, bytes: None });
    }))
}

fn byte_stream_sink(ctx: &ToolContext) -> Option<ByteStream> {
    let tx = ctx.output.clone()?;
    Some(Arc::new(move |bytes: Vec<u8>, text: String| {
        let _ = tx.try_send(ToolOutputDelta {
            text,
            bytes: Some(bytes),
        });
    }))
}

struct ForegroundGuard {
    registry: Arc<BashRegistry>,
    generation: u64,
    link: JoinHandle<()>,
}

impl Drop for ForegroundGuard {
    fn drop(&mut self) {
        self.link.abort();
        self.registry.disarm(self.generation);
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_external_waiter(
    id: String,
    handle: Arc<dyn CommandHandle>,
    output: Arc<Mutex<String>>,
    deadline_at: Option<tokio::time::Instant>,
    tasks: Arc<TaskRegistry>,
    pump_handle: Option<JoinHandle<()>>,
    out_tx: Option<tokio::sync::mpsc::Sender<ToolOutputDelta>>,
    fg_sink: Arc<Mutex<ForegroundOutputSink>>,
) -> JoinHandle<()> {
    let stop_notify = tasks.stop_notify(&id);
    // Returning on a failed confirmation or release must not detach a pump
    // whose sender may still be held by the unresolved backend.
    let pump_handle = pump_handle.map(tokio_util::task::AbortOnDropHandle::new);
    tokio::spawn(async move {
        enum WaiterOutcome {
            Completed(Result<CommandCompletion, crate::BackendError>),
            Stopped,
            TimedOut,
        }
        let completion = handle.wait_completion();
        tokio::pin!(completion);
        let waited = tokio::select! {
            biased;
            res = &mut completion => WaiterOutcome::Completed(res),
            _ = async {
                if let Some(ref notify) = stop_notify {
                    notify.notified().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => WaiterOutcome::Stopped,
            _ = async {
                if let Some(at) = deadline_at {
                    tokio::time::sleep_until(at).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => WaiterOutcome::TimedOut,
        };
        let deadline = tasks.begin_external_settlement(&id);
        let flush_deadline = || deadline.min(tokio::time::Instant::now() + Duration::from_secs(1));
        let stopping =
            !matches!(waited, WaiterOutcome::Completed(_)) || tasks.stop_reason(&id).is_some();
        let (completion, stopped, timed_out) = match waited {
            WaiterOutcome::Completed(res) => (res.ok(), false, false),
            WaiterOutcome::Stopped | WaiterOutcome::TimedOut => {
                let timed_out = matches!(waited, WaiterOutcome::TimedOut);
                if timed_out {
                    tasks.transition_to_draining(&id, TerminationReason::TimedOut);
                }
                handle.request_kill();
                let result = tokio::time::timeout_at(deadline, completion).await;
                (result.ok().and_then(Result::ok), !timed_out, timed_out)
            }
        };
        let streamed = fg_sink.lock().unwrap().total_bytes > 0;
        let completion = match completion {
            Some(completion) => completion,
            None => {
                let final_text = {
                    let mut text = output.lock().expect("task output");
                    if !text.is_empty() && !text.ends_with('\n') {
                        text.push('\n');
                    }
                    text.push_str("command completion unconfirmed");
                    text.clone()
                };
                if !streamed && !final_text.is_empty() {
                    if let Some(store) = tasks.execution_log_store(&id) {
                        store.append_chunk(&id, final_text.as_bytes());
                    }
                }
                if let Some(store) = tasks.execution_log_store(&id) {
                    store.mark_incomplete(&id, "completion_unconfirmed");
                    if !matches!(
                        tokio::time::timeout_at(flush_deadline(), store.flush()).await,
                        Ok(Ok(()))
                    ) {
                        store.mark_incomplete(&id, "writer_flush_unconfirmed");
                    }
                }
                drop(out_tx);
                tasks.mark_external_unconfirmed(&id);
                return;
            }
        };
        // A kill request is only an intent. The backend may have reaped
        // a natural exit between the last wait poll and the request.
        let timed_out = completion.exit.timed_out || (timed_out && completion.exit.cancelled);
        let reason = if timed_out {
            TerminationReason::TimedOut
        } else if completion.exit.cancelled && stopped {
            tasks
                .stop_reason(&id)
                .unwrap_or(TerminationReason::UserStopped)
        } else if completion.exit.cancelled {
            TerminationReason::ModelStopped
        } else if let Some(sig) = completion.exit.signal {
            TerminationReason::Signaled(sig)
        } else if let Some(code) = completion.exit.code {
            TerminationReason::Exited(code)
        } else {
            TerminationReason::Unknown
        };
        tasks.transition_to_draining(&id, reason.clone());
        // Bound the read separately so a stuck output RPC cannot prevent
        // release. Keep the single release owner even if the turn times out.
        let snapshot = tokio::time::timeout_at(
            deadline,
            crate::tasks::OutputActivity::sample(handle.as_ref()),
        )
        .await
        .ok()
        .flatten();
        let snapshot_failed = snapshot.is_none();
        let output_failed = completion.output_failed || snapshot_failed;
        let (mut text, out_truncated) = match snapshot {
            Some(out) => (command_model_text(&out), out.truncated),
            None => (output.lock().expect("task output").clone(), false),
        };
        if output_failed {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str("command output delivery failed");
        }
        *output.lock().expect("task output") = text.clone();
        // Natural exits retain the existing late release publisher. A stop
        // shares one budget across confirmation, output, release and drain.
        let cleanup_unconfirmed = if stopping {
            !matches!(
                tokio::time::timeout_at(deadline, handle.release()).await,
                Ok(Ok(()))
            )
        } else {
            handle.release().await.is_err()
        };
        if cleanup_unconfirmed {
            let final_text = {
                let mut text = output.lock().expect("task output");
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str("command cleanup unconfirmed");
                text.clone()
            };
            if !streamed && !final_text.is_empty() {
                if let Some(store) = tasks.execution_log_store(&id) {
                    store.append_chunk(&id, final_text.as_bytes());
                }
            }
            if let Some(store) = tasks.execution_log_store(&id) {
                if !streamed && out_truncated {
                    store.mark_incomplete(&id, "backend_capture_limit");
                } else {
                    store.mark_incomplete(&id, "cleanup_unconfirmed");
                }
                if !matches!(
                    tokio::time::timeout_at(flush_deadline(), store.flush()).await,
                    Ok(Ok(()))
                ) {
                    store.mark_incomplete(&id, "writer_flush_unconfirmed");
                }
            }
            drop(out_tx);
            tasks.mark_external_cleanup_unconfirmed(
                &id,
                TaskStatus::CleanupUnconfirmed {
                    code: completion.exit.code,
                    signal: completion.exit.signal,
                    timed_out,
                    cancelled: completion.exit.cancelled,
                    output_failed: output_failed
                        || pump_handle.as_ref().is_some_and(|pump| !pump.is_finished()),
                },
            );
            return;
        }
        if !streamed && !text.is_empty() {
            if let Some(store) = tasks.execution_log_store(&id) {
                store.append_chunk(&id, text.as_bytes());
            }
        }
        if let Some(store) = tasks.execution_log_store(&id) {
            if !streamed {
                if out_truncated {
                    store.mark_incomplete(&id, "backend_capture_limit");
                } else if snapshot_failed {
                    store.mark_incomplete(&id, "output_snapshot_unavailable");
                } else if output_failed {
                    store.mark_incomplete(&id, "output_delivery_failed");
                }
            } else if output_failed {
                store.mark_incomplete(&id, "output_delivery_failed");
            }
            if !matches!(
                tokio::time::timeout_at(flush_deadline(), store.flush()).await,
                Ok(Ok(()))
            ) {
                store.mark_incomplete(&id, "writer_flush_unconfirmed");
            }
        }
        let status_override = output_failed.then(|| {
            crate::tasks::finished_status(
                completion.exit.code,
                completion.exit.signal,
                timed_out,
                completion.exit.cancelled,
                true,
            )
        });
        drop(out_tx);
        if let Some(pump) = pump_handle {
            let drained = if stopping {
                matches!(tokio::time::timeout_at(deadline, pump).await, Ok(Ok(())))
            } else {
                pump.await.is_ok()
            };
            if !drained {
                tasks.commit_terminal_with_status(&id, reason, status_override, false, true, None);
                return;
            }
        }
        tasks.commit_terminal_with_status(&id, reason, status_override, false, output_failed, None);
    })
}

fn announce_terminal(
    ctx: &ToolContext,
    handle: &Arc<dyn CommandHandle>,
) -> Result<(), Box<crate::BackendError>> {
    if let Some(observer) = &ctx.terminal_observer {
        handle.announce_terminal(observer.as_ref())?;
    }
    Ok(())
}

impl BashTool {
    fn retain_task(
        &self,
        handle: Arc<dyn CommandHandle>,
        output: Arc<Mutex<String>>,
        command: &str,
        ctx: &ToolContext,
        status: TaskStatus,
        reservation: CommandLaunch,
    ) -> Option<String> {
        let reservation = match reservation {
            CommandLaunch::Reserved(res) => res,
            CommandLaunch::ForegroundOnly(receipt) => {
                receipt.retain_failure(handle, status);
                return None;
            }
        };
        Some(self.tasks.retain_external_task_for_call(
            command.to_string(),
            handle,
            output,
            status,
            Some(ctx),
            Some(reservation),
        ))
    }

    // This failure path must keep the original reservation and handle
    // together with the tool result and its diagnostic.
    #[allow(clippy::too_many_arguments)]
    fn retain_unconfirmed(
        &self,
        handle: Arc<dyn CommandHandle>,
        output: Option<Arc<Mutex<String>>>,
        command: &str,
        ctx: &ToolContext,
        summary: String,
        error: crate::BackendError,
        reservation: CommandLaunch,
    ) -> ToolRunResult {
        let output = output.unwrap_or_else(|| Arc::new(Mutex::new(String::new())));
        {
            let mut text = output.lock().expect("task output");
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str("command completion unconfirmed");
        }
        let id = self.retain_task(
            handle,
            output,
            command,
            ctx,
            TaskStatus::Unconfirmed,
            reservation,
        );
        let mut result = backend_failure(summary, "wait for", error);
        result
            .prompt_text
            .push_str("\ncommand completion unconfirmed");
        if let Some(id) = id {
            result.prompt_text.push_str(&format!("\ntask_id: {id}"));
        }
        result
    }

    // Install the waiter first so an unsuccessful registration can stop the
    // command through its owner. Never publish a task ID as durable before the
    // writer has acknowledged a snapshot containing the registration.
    async fn confirm_background(&self, id: &str) -> Result<(), String> {
        let Some(store) = self
            .tasks
            .log_store()
            .filter(|s| s.session_path().is_some())
        else {
            return Ok(());
        };
        let error =
            match tokio::time::timeout(crate::tasks::SHUTDOWN_BUDGET, store.sync_meta()).await {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(e)) => e.to_string(),
                Err(_) => "metadata write timed out".to_owned(),
            };
        let stopped = match self.tasks.kill(id).await {
            crate::tasks::KillOutcome::Killed | crate::tasks::KillOutcome::AlreadyExited => {
                "The command stopped or finished. Check its effects before retrying."
            }
            _ => "The command may still be running. Check before retrying.",
        };
        Err(format!(
            "Failed to save background task {id}: {error}. {stopped}"
        ))
    }

    fn register_external_background(
        &self,
        mut reservation: crate::tasks::TaskReservation,
        ctx: &ToolContext,
        args: &BashArgs,
        handle: &Arc<dyn CommandHandle>,
        output: &Arc<Mutex<String>>,
        sink: &mut ForegroundOutputSink,
    ) -> String {
        reservation.activity = sink.activity.take();
        let id = self.tasks.register_external_reserved(
            reservation,
            args.command.clone(),
            Arc::clone(handle),
            output.clone(),
            args.description.clone(),
            ctx.call_id.clone(),
            Some(ctx.cwd.to_string_lossy().to_string()),
            crate::TaskRegistration::background(false),
        );
        sink.attach_background(&self.tasks, &id);
        id
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_external_handoff(
        &self,
        id: String,
        ctx: &ToolContext,
        args: &BashArgs,
        summary: String,
        handle: Arc<dyn CommandHandle>,
        output: Arc<Mutex<String>>,
        fg_sink: Arc<Mutex<ForegroundOutputSink>>,
        deadline_at: Option<tokio::time::Instant>,
    ) -> ToolRunResult {
        let terminal_id = handle.terminal_label();
        let pump_handle = ctx
            .output_pump_slot
            .as_ref()
            .and_then(|slot| slot.lock().ok()?.take());
        let out_tx = ctx.output.clone();
        let waiter = spawn_external_waiter(
            id.clone(),
            handle,
            output,
            deadline_at,
            self.tasks.clone(),
            pump_handle,
            out_tx,
            fg_sink,
        );
        self.tasks.attach_waiter(&id, waiter);
        if let Err(error) = self.confirm_background(&id).await {
            return ToolRunResult::new(false, error, summary);
        }
        let existing = self
            .tasks
            .snapshot(&id)
            .map_or_else(String::new, |s| s.output);
        let output_file = self.tasks.log_path(&id).filter(|p| p.is_file());
        background_prompt(
            &self.tasks,
            &existing,
            &id,
            output_file.as_deref(),
            self.background_policy(),
            ctx.sampling_request_id.is_some(),
            summary,
        )
        .with_display(execute_display(&args.command, Some(id), terminal_id))
    }

    async fn finalize_foreground_prompt(
        &self,
        sink: &Arc<Mutex<ForegroundOutputSink>>,
        combined: String,
        outcome: &str,
        backend_truncated: bool,
    ) -> String {
        let plain = prompt_text_from_combined(combined.clone(), outcome);
        let streamed = sink.lock().unwrap().total_bytes > 0;
        let effective_backend_truncated = !streamed && backend_truncated;
        let needs_truncation = {
            let guard = sink.lock().unwrap();
            guard.is_spilled()
                || guard.has_dropped()
                || effective_backend_truncated
                || plain.len() > MAX_DISPLAY_BYTES
        };
        if !needs_truncation {
            return plain;
        }

        let persisted = {
            let mut guard = sink.lock().unwrap();
            if guard.total_bytes == 0 && !combined.is_empty() {
                guard.push(combined.as_bytes());
            }
            match std::mem::replace(
                &mut guard.sink,
                LogSink::Buffer {
                    bytes: Vec::new(),
                    dropped: 0,
                    spill_store: None,
                    spill_threshold: usize::MAX,
                },
            ) {
                LogSink::ForegroundSpilled { store, id } => {
                    if effective_backend_truncated {
                        store.mark_incomplete(&id, "backend_capture_limit");
                    }
                    Some((store, id))
                }
                LogSink::Buffer { bytes, dropped, .. } => self
                    .tasks
                    .log_store()
                    .filter(|s| s.is_persistent())
                    .and_then(|store| {
                        let id = store.begin_foreground_log()?;
                        if !bytes.is_empty() {
                            store.append_chunk(&id, &bytes);
                        }
                        if dropped > 0 {
                            store.mark_pre_promotion_loss(&id, dropped);
                        } else if effective_backend_truncated {
                            store.mark_incomplete(&id, "backend_capture_limit");
                        }
                        Some((store, id))
                    }),
                LogSink::Attached(..) => None,
            }
        };

        let log_outcome = match persisted {
            Some((store, id)) => {
                if !matches!(
                    tokio::time::timeout(Duration::from_secs(1), store.flush()).await,
                    Ok(Ok(()))
                ) {
                    store.mark_incomplete(&id, "writer_flush_unconfirmed");
                }
                match store.finish_foreground_log(&id) {
                    Some((path, crate::tasks::LogAvailability::Available)) if path.is_file() => {
                        ForegroundLogOutcome::Full(path)
                    }
                    Some((path, crate::tasks::LogAvailability::Incomplete(reason)))
                        if path.is_file() =>
                    {
                        ForegroundLogOutcome::Incomplete { path, reason }
                    }
                    Some((_, crate::tasks::LogAvailability::Incomplete(reason))) => {
                        ForegroundLogOutcome::Unavailable(reason)
                    }
                    Some((_, crate::tasks::LogAvailability::Evicted)) => {
                        ForegroundLogOutcome::Unavailable("evicted".to_string())
                    }
                    Some((_, crate::tasks::LogAvailability::Available))
                    | Some((_, crate::tasks::LogAvailability::Unavailable))
                    | None => ForegroundLogOutcome::Unavailable("log unavailable".to_string()),
                }
            }
            None => ForegroundLogOutcome::Unavailable("no persistent log storage".to_string()),
        };

        let guard = sink.lock().unwrap();
        render_truncated_foreground_prompt(&guard, outcome, &log_outcome)
    }

    // The host can accept cancellation while either the output snapshot or
    // release is in flight. Keep the reservation until both have settled.
    async fn release_foreground_command(
        &self,
        handle: Arc<dyn CommandHandle>,
        ctx: &ToolContext,
        command: &str,
        reservation: CommandLaunch,
        completion: Option<&CommandCompletion>,
        output: Option<&CommandOutput>,
    ) -> Option<String> {
        if let Some(completion) = completion {
            reservation.record_foreground_exit(
                foreground_exit_reason(&completion.exit),
                completion.output_failed || output.is_none(),
            );
        }
        // A failed wait does not authorize releasing a still-running
        // foreground-only handle. The host can retry it on shutdown.
        let released = (completion.is_some() || matches!(reservation, CommandLaunch::Reserved(_)))
            && handle.release().await.is_ok();
        let status = if let Some(completion) = completion {
            let exit = &completion.exit;
            let output_failed = completion.output_failed || output.is_none();
            if released {
                let reason = foreground_exit_reason(exit);
                reservation.finish_foreground(reason, false, output_failed);
                return None;
            }
            TaskStatus::CleanupUnconfirmed {
                code: exit.code,
                signal: exit.signal,
                timed_out: exit.timed_out,
                cancelled: exit.cancelled,
                output_failed,
            }
        } else {
            TaskStatus::Unconfirmed
        };
        let id = self.retain_task(
            handle,
            Arc::new(Mutex::new(
                output.map(command_model_text).unwrap_or_default(),
            )),
            command,
            ctx,
            status,
            reservation,
        );
        let mut detail = String::from("command cleanup unconfirmed");
        if let Some(id) = id {
            detail.push_str(&format!("\ntask_id: {id}"));
        }
        Some(detail)
    }

    async fn failed_announcement(
        &self,
        handle: Arc<dyn CommandHandle>,
        ctx: &ToolContext,
        command: &str,
        reservation: CommandLaunch,
        mut failure: ToolRunResult,
    ) -> ToolRunResult {
        handle.request_kill();
        let completion = handle.wait_completion().await.ok();
        if let Some(detail) = self
            .release_foreground_command(
                handle,
                ctx,
                command,
                reservation,
                completion.as_ref(),
                None,
            )
            .await
        {
            failure.prompt_text.push('\n');
            failure.prompt_text.push_str(&detail);
        }
        failure
    }

    async fn finish_foreground(
        &self,
        handle: Arc<dyn CommandHandle>,
        completion: CommandCompletion,
        summary: String,
        opts: ForegroundFinish<'_>,
    ) -> ToolRunResult {
        let exit = &completion.exit;
        if !opts.read_only_bash && !exit.timed_out && !exit.cancelled {
            if let Some(shell) = &exit.shell {
                apply_snapshot(&self.state, shell);
                self.defaults_seeded.store(true, Ordering::Release);
            }
        }
        opts.reservation
            .record_foreground_exit(foreground_exit_reason(exit), true);
        let output = handle.output(None).await.ok();
        let cleanup_failure = self
            .release_foreground_command(
                handle,
                opts.ctx,
                opts.command,
                opts.reservation,
                Some(&completion),
                output.as_ref(),
            )
            .await;
        let snapshot_failed = output.is_none();
        let output = output.unwrap_or_else(|| CommandOutput::empty(crate::OutputView::Snapshot));
        let (mut ok, mut outcome) = if exit.timed_out {
            (
                false,
                format!("timeout after {}ms", opts.timeout_ms.unwrap_or(0)),
            )
        } else {
            fg_result(exit)
        };
        if completion.output_failed {
            ok = false;
            if !outcome.is_empty() {
                outcome.push_str("; ");
            }
            outcome.push_str("command output delivery failed");
        }
        let mut summary = summary;
        if snapshot_failed {
            ok = false;
            let detail = "command output snapshot unavailable";
            if !outcome.is_empty() {
                outcome.push_str("; ");
            }
            outcome.push_str(detail);
            // The V1 failure content takes its reason from the tool summary.
            summary.push('\n');
            summary.push_str(detail);
        }
        if let Some(detail) = cleanup_failure {
            ok = false;
            if !outcome.is_empty() {
                outcome.push_str("; ");
            }
            outcome.push_str(&detail);
        }
        let sink = opts.fg_sink.unwrap_or_else(|| {
            Arc::new(Mutex::new(ForegroundOutputSink::new_foreground(
                None, false,
            )))
        });
        let combined = combined_output(&output.stdout_text(), &output.stderr_text());
        let prompt = self
            .finalize_foreground_prompt(&sink, combined, &outcome, output.truncated)
            .await;
        let mut result = foreground_result(
            ok,
            prompt,
            summary,
            opts.command,
            // A successful foreground result follows a confirmed release.
            // Reusing the released reference would publish a stale terminal.
            None,
        );
        if exit.cancelled && !exit.timed_out {
            result.outcome = protocol::InvocationOutcome::Cancelled;
        }
        result
    }

    // No await may hold this guard. Local launches run synchronously under it.
    // Other backends receive the checked snapshot as their dispatch input.
    fn with_launch_state<T>(
        &self,
        ctx: &ToolContext,
        launch: impl FnOnce(&ShellState) -> Result<T, ShellLaunchError>,
    ) -> Result<T, ShellLaunchError> {
        let mut state = self.state.lock().expect("shell state");
        if state.cwd.as_os_str().is_empty() {
            state.cwd = ctx.cwd.clone();
        }
        ShellLaunchError::check(check_approved_shell_state(
            &state,
            self.backend.as_ref(),
            ctx,
        ))?;
        launch(&state)
    }

    fn spawn_native(
        &self,
        ctx: &ToolContext,
        command: &str,
        state_path: Option<&Path>,
    ) -> Result<(ChildOwnershipGuard, Receiver, Receiver), ShellLaunchError> {
        self.with_launch_state(ctx, |state| {
            let wrapped = match state_path {
                Some(path) => state.wrap_command(command, path),
                None => state.wrap_restore_only(command),
            };
            let shell = crate::shell_state::resolve_posix_shell();
            let mut cmd = std::process::Command::new(shell.binary_path());
            cmd.arg("-c")
                .arg(wrapped)
                .current_dir(&ctx.cwd)
                .stdin(Stdio::null());
            let evidence = ctx.approved_shell_environment.as_deref();
            if let Some(inherited) = evidence.and_then(ShellEnvironmentEvidence::native_inherited) {
                cmd.env_clear().envs(
                    inherited
                        .iter()
                        .filter(|(k, _)| !crate::shell_state::is_internal_env_key(k)),
                );
            } else {
                for (key, _) in std::env::vars_os() {
                    if crate::shell_state::is_internal_env_key(&key) {
                        cmd.env_remove(key);
                    }
                }
            }
            cmd.envs(self.default_env_for_run(evidence));
            if ctx.read_only_bash {
                for key in READONLY_STARTUP_ENV_KEYS {
                    cmd.env_remove(key);
                }
            }
            ShellLaunchError::check(check_shell_dispatch(ctx))?;
            let (pending, group) = self
                .tasks
                .track_spawn()
                .ok_or(ShellLaunchError::Cancelled)?;
            let spawned =
                spawn_tracked_pgid_leader(cmd, pending).map_err(ShellLaunchError::Native)?;
            group.store(spawned.0.pgid(), std::sync::atomic::Ordering::Release);
            Ok(spawned)
        })
    }

    async fn spawn_external(
        &self,
        ctx: &ToolContext,
        cancel: CancellationToken,
        build_spec: impl FnOnce(&ShellState) -> CommandSpec,
    ) -> Result<(Arc<dyn CommandHandle>, tokio::time::Instant), ShellLaunchError> {
        if let Some(native) = self.backend.native_shell_environment_backend() {
            return self.with_launch_state(ctx, |state| {
                let spec = build_spec(state);
                let dispatched = tokio::time::Instant::now();
                native
                    .spawn_local(spec, cancel, || {
                        ShellLaunchError::check(check_shell_dispatch(ctx))
                    })
                    .map(|handle| (handle, dispatched))
            });
        }
        let mut spec = self.with_launch_state(ctx, |state| Ok(build_spec(state)))?;
        if self.backend.checks_shell_dispatch_at_start() {
            let ctx = ctx.clone();
            let state = self.state.clone();
            let backend = self.backend.clone();
            spec.shell_dispatch_check = Some(Arc::new(move || {
                let state = state.lock().expect("shell state");
                match check_approved_shell_state(&state, backend.as_ref(), &ctx) {
                    ShellDispatchCheck::Proceed => check_shell_dispatch(&ctx),
                    stopped => stopped,
                }
            }));
        } else {
            ShellLaunchError::check(check_shell_dispatch(ctx))?;
        }
        let dispatched = tokio::time::Instant::now();
        self.backend
            .spawn(spec, cancel)
            .await
            .map(|handle| (handle, dispatched))
            .map_err(ShellLaunchError::from)
    }

    async fn run_external(
        &self,
        ctx: &ToolContext,
        args: &BashArgs,
        summary: String,
        immediate_bg: bool,
        reservation: CommandLaunch,
        timeout_ms: u64,
    ) -> ToolRunResult {
        let block_ms = args.block_until_ms.filter(|&ms| ms > 0);
        let live = if immediate_bg || block_ms.is_some() {
            Some(Arc::new(Mutex::new(String::new())))
        } else {
            None
        };
        let fg_sink = Arc::new(Mutex::new(ForegroundOutputSink::new_foreground(
            self.tasks.log_store(),
            true,
        )));
        let raw_log_sink = {
            let sink = Arc::clone(&fg_sink);
            Some(Arc::new(move |chunk: &[u8]| {
                sink.lock().unwrap().push(chunk);
            }) as RawLogSink)
        };
        let build_spec = |state: &ShellState| {
            let command = if self.backend.accepts_shell_wrapper() {
                state.wrap_restore_only(&args.command)
            } else {
                args.command.clone()
            };
            let env = self
                .default_env_for_run(ctx.approved_shell_environment.as_deref())
                .into_iter()
                .map(|(key, value)| (key.into(), value.into()))
                .collect();
            let mut spec = CommandSpec::new(
                command,
                ctx.cwd.clone(),
                env,
                Duration::from_millis(timeout_ms),
                ctx.execution_owner.clone(),
                ctx.sandbox,
            );
            spec.restored_shell = Some(state.snapshot());
            spec.approved_shell_environment = ctx.approved_shell_environment.clone();
            // ACP confirmation must not downgrade RequireSandbox.
            spec.acp_confirmed = ctx.acp_confirmed;
            spec.capture_shell_state = !immediate_bg && !ctx.read_only_bash;
            spec.clean_readonly_env = ctx.read_only_bash;
            spec.stream = stream_sink(ctx);
            spec.byte_stream = byte_stream_sink(ctx);
            spec.raw_log_sink = raw_log_sink.clone();
            spec.output_observer = ctx.output_observer.clone();
            spec.live_output = live.clone();
            spec
        };

        if !immediate_bg {
            let (generation, bash_cancel) = self.registry.arm();
            let parent = ctx.cancel.clone();
            let linked = bash_cancel.clone();
            // Same token the supervisor selects on. The link task can lag a poll.
            let supervisor_cancel = bash_cancel.clone();
            let link = tokio::spawn(async move {
                parent.cancelled().await;
                linked.cancel();
            });
            let _guard = ForegroundGuard {
                registry: Arc::clone(&self.registry),
                generation,
                link,
            };
            let (spawned, dispatched) =
                match self.spawn_external(ctx, bash_cancel, build_spec).await {
                    Ok(handle) => handle,
                    Err(err) => {
                        return err.into_result(summary);
                    }
                };
            reservation.foreground_started();
            let budget_start = fg_sink
                .lock()
                .unwrap()
                .start_external(spawned.as_ref(), dispatched);
            if let Err(err) = announce_terminal(ctx, &spawned) {
                return self
                    .failed_announcement(
                        spawned,
                        ctx,
                        &args.command,
                        reservation,
                        backend_spawn_failed(summary, *err),
                    )
                    .await;
            }
            if let Some(block_ms) = block_ms {
                let deadline_at = budget_start + Duration::from_millis(timeout_ms);
                let block_at = budget_start + Duration::from_millis(block_ms.min(timeout_ms));
                let mut reservation = Some(reservation);
                let step = {
                    let completion = spawned.wait_completion();
                    tokio::pin!(completion);
                    loop {
                        let mut trigger = tokio::select! {
                            biased;
                            exit = &mut completion => break BlockStep::Exited(exit),
                            _ = ctx.cancel.cancelled() => break BlockStep::Cancelled,
                            _ = tokio::time::sleep_until(deadline_at) => break BlockStep::Deadline,
                            _ = foreground_stall(&fg_sink, Some(spawned.as_ref())) => Handoff::Stall,
                            _ = tokio::time::sleep_until(block_at) => Handoff::Limit,
                        };
                        // Poll completion first, then confirm an alert against the
                        // remote output. The sink lock cannot serialize remote writes.
                        let confirm_snapshot = matches!(trigger, Handoff::Stall)
                            && spawned.output_monitoring() == crate::OutputMonitoring::Snapshot;
                        tokio::select! {
                            biased;
                            exit = &mut completion => break BlockStep::Exited(exit),
                            _ = ctx.cancel.cancelled() => break BlockStep::Cancelled,
                            _ = tokio::time::sleep_until(deadline_at) => break BlockStep::Deadline,
                            sample = OutputActivity::sample(spawned.as_ref()), if confirm_snapshot => {
                                fg_sink.lock().unwrap().activity.as_mut().expect("foreground").update_sample(sample);
                                // The snapshot itself may have made completion ready.
                                tokio::select! {
                                    biased;
                                    exit = &mut completion => break BlockStep::Exited(exit),
                                    _ = std::future::ready(()) => {}
                                }
                            }
                            _ = tokio::time::sleep_until(block_at), if confirm_snapshot => trigger = Handoff::Limit,
                            _ = std::future::ready(()), if !confirm_snapshot => {}
                        }
                        if ctx.cancel.is_cancelled() {
                            break BlockStep::Cancelled;
                        }
                        if deadline_at <= tokio::time::Instant::now() {
                            break BlockStep::Deadline;
                        }
                        let Some(mut sink) = trigger.claim(&fg_sink) else {
                            continue;
                        };
                        let id = self.register_external_background(
                            reservation
                                .take()
                                .expect("block_ms reserves capacity")
                                .into_background(),
                            ctx,
                            args,
                            &spawned,
                            live.as_ref().expect("foreground wait captures output"),
                            &mut sink,
                        );
                        break BlockStep::Background(id);
                    }
                };
                let exit_result = match step {
                    BlockStep::Exited(result) => result,
                    BlockStep::Cancelled => {
                        supervisor_cancel.cancel();
                        spawned.wait_completion().await
                    }
                    BlockStep::Deadline => {
                        spawned.request_kill();
                        spawned.wait_completion().await.map(|mut result| {
                            result.exit.timed_out = true;
                            result
                        })
                    }
                    BlockStep::Background(id) => {
                        let output = live.unwrap_or_else(|| Arc::new(Mutex::new(String::new())));
                        return self
                            .finish_external_handoff(
                                id,
                                ctx,
                                args,
                                summary,
                                spawned,
                                output,
                                fg_sink,
                                Some(deadline_at),
                            )
                            .await;
                    }
                };
                let reservation = reservation.expect("foreground launch");
                return match exit_result {
                    Ok(exit) => {
                        self.finish_foreground(
                            spawned,
                            exit,
                            summary,
                            ForegroundFinish {
                                ctx,
                                command: &args.command,
                                timeout_ms: Some(timeout_ms),
                                read_only_bash: ctx.read_only_bash,
                                fg_sink: Some(fg_sink),
                                reservation,
                            },
                        )
                        .await
                    }
                    Err(err) => self.retain_unconfirmed(
                        spawned,
                        live.clone(),
                        &args.command,
                        ctx,
                        summary,
                        err,
                        reservation,
                    ),
                };
            }
            let exit = match spawned.wait_completion().await {
                Ok(exit) => exit,
                Err(err) => {
                    // An inconclusive wait leaves the foreground supervisor
                    // responsible for stopping the command. Cancellation is idempotent.
                    supervisor_cancel.cancel();
                    return self.retain_unconfirmed(
                        spawned,
                        live.clone(),
                        &args.command,
                        ctx,
                        summary,
                        err,
                        reservation,
                    );
                }
            };
            return self
                .finish_foreground(
                    spawned,
                    exit,
                    summary,
                    ForegroundFinish {
                        ctx,
                        command: &args.command,
                        timeout_ms: Some(timeout_ms),
                        read_only_bash: ctx.read_only_bash,
                        fg_sink: Some(fg_sink),
                        reservation,
                    },
                )
                .await;
        }

        let (handle, dispatched) = match self
            .spawn_external(ctx, CancellationToken::new(), build_spec)
            .await
        {
            Ok(handle) => handle,
            Err(err) => {
                return err.into_result(summary);
            }
        };
        let budget_start = fg_sink
            .lock()
            .unwrap()
            .start_external(handle.as_ref(), dispatched);
        if let Err(err) = announce_terminal(ctx, &handle) {
            reservation.foreground_started();
            return self
                .failed_announcement(
                    handle,
                    ctx,
                    &args.command,
                    reservation,
                    backend_spawn_failed(summary, *err),
                )
                .await;
        }
        let output = live.unwrap_or_else(|| Arc::new(Mutex::new(String::new())));
        let id = self.register_external_background(
            reservation.into_background(),
            ctx,
            args,
            &handle,
            &output,
            &mut fg_sink.lock().unwrap(),
        );
        self.finish_external_handoff(
            id,
            ctx,
            args,
            summary,
            handle,
            output,
            fg_sink,
            Some(budget_start + Duration::from_millis(timeout_ms)),
        )
        .await
    }
}

struct ForegroundFinish<'a> {
    ctx: &'a ToolContext,
    command: &'a str,
    timeout_ms: Option<u64>,
    read_only_bash: bool,
    fg_sink: Option<Arc<Mutex<ForegroundOutputSink>>>,
    reservation: CommandLaunch,
}

enum ForegroundExit {
    Leader(LeaderExit),
    TimedOut,
    Cancelled,
}

#[allow(clippy::too_many_arguments)]
async fn run_background_waiter(
    id: String,
    mut guard: ChildOwnershipGuard,
    stdout_task: JoinHandle<Capped>,
    stderr_task: JoinHandle<Capped>,
    output: Arc<Mutex<String>>,
    deadline_at: Option<tokio::time::Instant>,
    tasks: Arc<TaskRegistry>,
    pipe_drain_timeout: Duration,
    pump_handle: Option<tokio::task::JoinHandle<()>>,
    out_tx: Option<tokio::sync::mpsc::Sender<ToolOutputDelta>>,
    state_file: Option<tempfile::NamedTempFile>,
) {
    let stop_notify = tasks.stop_notify(&id);
    let pgid = guard.pgid();

    enum WaiterExit {
        Leader(LeaderExit),
        TimedOut,
        Stopped,
    }

    let mut exit = tokio::select! {
        biased;
        _ = async {
            if let Some(ref notify) = stop_notify {
                notify.notified().await;
            } else {
                std::future::pending::<()>().await;
            }
        } => WaiterExit::Stopped,
        _ = async {
            if let Some(at) = deadline_at {
                tokio::time::sleep_until(at).await;
            } else {
                std::future::pending::<()>().await;
            }
        } => WaiterExit::TimedOut,
        res = wait_leader_unreaped(&mut guard, None) => WaiterExit::Leader(res),
    };

    // A stop or deadline can arrive after the leader has already exited but
    // before this waiter was scheduled. Preserve its natural result when no
    // output or controlled descendants remain to be interrupted.
    if matches!(exit, WaiterExit::Stopped | WaiterExit::TimedOut) {
        if let Some(natural @ (LeaderExit::Exited(_) | LeaderExit::Signaled(_))) =
            poll_leader_unreaped(&mut guard)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
            if stdout_task.is_finished()
                && stderr_task.is_finished()
                && matches!(pgid_has_live_members(pgid, guard.leader_pid()), Ok(false))
            {
                exit = WaiterExit::Leader(natural);
            }
        }
    }

    let (candidate_reason, grace_already_elapsed, drain_cap) = match exit {
        WaiterExit::Leader(LeaderExit::Exited(c)) => {
            let remaining = deadline_at
                .map(|at| at.saturating_duration_since(tokio::time::Instant::now()))
                .unwrap_or(pipe_drain_timeout);
            (
                TerminationReason::Exited(c),
                false,
                pipe_drain_timeout.min(remaining),
            )
        }
        WaiterExit::Leader(LeaderExit::Signaled(s)) => {
            let remaining = deadline_at
                .map(|at| at.saturating_duration_since(tokio::time::Instant::now()))
                .unwrap_or(pipe_drain_timeout);
            (
                TerminationReason::Signaled(s),
                false,
                pipe_drain_timeout.min(remaining),
            )
        }
        WaiterExit::Leader(LeaderExit::OwnershipLost) => {
            (TerminationReason::Unknown, false, STOP_POST_KILL_DRAIN)
        }
        WaiterExit::Leader(LeaderExit::WaitError(e)) => {
            (TerminationReason::WaitError(e), false, STOP_POST_KILL_DRAIN)
        }
        WaiterExit::TimedOut => {
            tasks.transition_to_draining(&id, TerminationReason::TimedOut);
            let _ = stop_leader(&mut guard).await;
            (TerminationReason::TimedOut, true, STOP_POST_KILL_DRAIN)
        }
        WaiterExit::Stopped => {
            let candidate = tasks
                .stop_reason(&id)
                .unwrap_or(TerminationReason::UserStopped);
            tasks.transition_to_draining(&id, candidate.clone());
            let _ = stop_leader(&mut guard).await;
            (candidate, true, STOP_POST_KILL_DRAIN)
        }
    };

    tasks.transition_to_draining(&id, candidate_reason.clone());

    // Bounded pipe drain
    let (output_drain_incomplete, stdout_opt, stderr_opt, stopped_during_drain) =
        drain_background_pipes(stdout_task, stderr_task, drain_cap, stop_notify.as_deref()).await;

    // Cleanup controlled pgid
    let mut reason = if stopped_during_drain {
        tasks.stop_reason(&id).unwrap_or(candidate_reason.clone())
    } else {
        candidate_reason.clone()
    };
    let cleanup_outcome = if stopped_during_drain {
        terminate_controlled_pgid(&mut guard, true).await
    } else {
        tokio::select! {
            biased;
            outcome = terminate_controlled_pgid(&mut guard, grace_already_elapsed) => outcome,
            _ = async { if let Some(notify) = &stop_notify { notify.notified().await } else { std::future::pending().await } } => {
                reason = tasks.stop_reason(&id).unwrap_or(reason);
                terminate_controlled_pgid(&mut guard, true).await
            }
            _ = async { if let Some(at) = deadline_at { tokio::time::sleep_until(at).await } else { std::future::pending().await } } => {
                reason = TerminationReason::TimedOut;
                terminate_controlled_pgid(&mut guard, true).await
            }
        }
    };

    // Reap leader
    let _ = reap_leader(&mut guard);

    if let (Some(stdout), Some(stderr)) = (stdout_opt, stderr_opt) {
        *output.lock().expect("task output") = combined_output(&stdout, &stderr);
    }

    // Drop out_tx so stream channel closes, then await output pump task
    drop(out_tx);
    if let Some(pump) = pump_handle {
        let _ = pump.await;
    }

    // Observe asynchronous writer failures before publishing the completion event.
    if let Some(store) = tasks.execution_log_store(&id) {
        if !matches!(
            tokio::time::timeout(Duration::from_secs(1), store.flush()).await,
            Ok(Ok(()))
        ) {
            store.mark_incomplete(&id, "writer_flush_unconfirmed");
        }
    }

    let timed_out_during_drain = !stopped_during_drain
        && output_drain_incomplete
        && deadline_at.is_some_and(|at| at <= tokio::time::Instant::now());
    let final_candidate = if timed_out_during_drain {
        TerminationReason::TimedOut
    } else {
        reason
    };

    // Single converge/commit terminal point
    tasks.commit_terminal(
        &id,
        final_candidate,
        cleanup_outcome.cleanup_unconfirmed,
        output_drain_incomplete,
        None,
    );

    drop(state_file);
}

#[async_trait]
impl Tool for BashTool {
    type Args = BashArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "bash"
    }

    fn search_hint(&self) -> &'static str {
        "bash shell command terminal execute run"
    }

    fn description(&self) -> &'static str {
        if self.can_background_bash {
            "Run a shell command in a stateful session and return its output."
        } else {
            "Run a foreground shell command and return its output."
        }
    }

    fn dynamic_description(&self) -> std::borrow::Cow<'static, str> {
        let runs_line = match self.backend.shell_capability() {
            BackendShell::Bash { program } => {
                format!("Runs non-interactively via {program} -c with stdin closed")
            }
            BackendShell::PosixSh { program } => format!(
                "Runs non-interactively via POSIX {program} with stdin closed (avoid bash-only syntax)"
            ),
            BackendShell::Unknown => {
                "Runs non-interactively in host shell with stdin closed (prefer portable POSIX sh syntax)"
                    .to_string()
            }
        };
        let guidance = self.background_policy().guidance();
        let scope_hint = "Prefer built-in file tools. Use explicit workspace paths and avoid redundant cd or shell wrappers.";
        if self.can_background_bash {
            format!(
                "Run a shell command in a stateful session and return its output.\n\n\
                 Usage notes:\n\
                 - {scope_hint}\n\
                 - {runs_line}. Avoid prompts and TUIs.\n\
                 - timeout covers foreground, background and output drain. Positive values are capped at 300000 ms and the host limit (default 10 hours). Timeout takes priority over backgrounding. The process group gets SIGTERM then SIGKILL after ~200ms.\n\
                 - Foreground output limit is 16KB (16384 bytes). See the log path when truncated and log storage is available (up to 64MB). Use read_file with offset/limit.\n\
                 - After block_until_ms (default 30000) or an earlier stall alert, a running command returns a task ID. Check get_task_output and read_file on output_file when available. {guidance}\n\
                 - AST-verified read-only commands without unsafe startup overrides (BASH_ENV/ENV) may run concurrently without changing shell state. Background tasks release the execution lock."
            )
            .into()
        } else {
            format!(
                "Run a foreground shell command and return its output.\n\n\
                 Usage notes:\n\
                 - {scope_hint}\n\
                 - {runs_line} (avoid interactive prompts). {guidance}\n\
                 - Optional timeout in milliseconds, capped at 300000. Omit or pass 0 for 120000ms.\n\
                 - Process group termination on timeout: SIGTERM, escalated to SIGKILL after ~200ms.\n\
                 - Model-visible output is truncated to 16KB (16384 bytes); when truncated and log storage is available, output is saved (up to 64MB) to a log file whose path is shown in the truncation notice (if available, use read_file with offset/limit)."
            )
            .into()
        }
    }

    fn validate_preflight(&self, args: &serde_json::Value) -> Result<(), String> {
        BashArgs::parse_for_role(args, self.can_background_bash).map(|_| ())
    }

    fn parameters_schema(&self) -> serde_json::Value {
        let mut schema = crate::schema::generate_schema::<Self::Args>();
        let command_desc = match self.backend.shell_capability() {
            BackendShell::Bash { .. } => {
                "The bash command to run (stdin is closed; use non-interactive flags such as -y or --no-pager)."
            }
            BackendShell::PosixSh { .. } | BackendShell::Unknown => {
                "The portable POSIX shell command to run (stdin is closed; use non-interactive flags such as -y or --no-pager and avoid bash-only syntax)."
            }
        };
        if let Some(props) = schema
            .get_mut("properties")
            .and_then(serde_json::Value::as_object_mut)
        {
            if let Some(cmd) = props
                .get_mut("command")
                .and_then(serde_json::Value::as_object_mut)
            {
                cmd.insert(
                    "description".to_string(),
                    serde_json::Value::String(command_desc.to_string()),
                );
            }
        }
        if self.can_background_bash {
            schema["properties"]["block_until_ms"]["default"] = serde_json::json!(30_000);
        } else {
            if let Some(props) = schema
                .get_mut("properties")
                .and_then(serde_json::Value::as_object_mut)
            {
                props.remove("block_until_ms");
                if let Some(timeout) = props
                    .get_mut("timeout")
                    .and_then(serde_json::Value::as_object_mut)
                {
                    timeout.insert("default".to_string(), serde_json::json!(120_000));
                    timeout.insert(
                        "description".to_string(),
                        serde_json::Value::String(
                            "Optional timeout in milliseconds (max 300000). Default: 120000 (2 min)."
                                .to_string(),
                        ),
                    );
                }
            }
            if let Some(required) = schema
                .get_mut("required")
                .and_then(serde_json::Value::as_array_mut)
            {
                required.retain(|item| !matches!(item.as_str(), Some("block_until_ms")));
            }
        }
        schema
    }

    fn classifier_input(&self, args: &Self::Args) -> String {
        self.classifier_projection(args).text
    }

    fn classifier_projection(&self, args: &Self::Args) -> ClassifierProjection {
        // Review the entire command subject to the classifier's context budget.
        let command =
            crate::classifier_input::redact_and_bound_multiline(&args.command, usize::MAX);
        let mut obj = serde_json::Map::new();
        obj.insert("command".into(), serde_json::Value::String(command.text));
        if let Some(timeout) = args.timeout {
            obj.insert("timeout".into(), serde_json::json!(timeout));
        }
        if let Some(block_until_ms) = args.effective_block_ms(self.can_background_bash) {
            obj.insert("block_until_ms".into(), serde_json::json!(block_until_ms));
        }
        ClassifierProjection {
            text: serde_json::Value::Object(obj).to_string(),
            truncated: command.truncated,
        }
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let summary = summary(&args);
        let args = match args.normalized(self.can_background_bash) {
            Ok(args) => args,
            Err(message) => return ToolRunResult::new(false, message, summary),
        };
        let immediate_bg = args.block_until_ms == Some(0);
        let has_wait = args.block_until_ms.is_some_and(|ms| ms > 0);
        let timeout_ms = if self.can_background_bash {
            let cap = self
                .background_max_runtime
                .as_millis()
                .min(u64::MAX as u128) as u64;
            args.timeout
                .filter(|&ms| ms > 0)
                .map_or(cap, |ms| ms.min(MAX_TIMEOUT_MS).min(cap))
        } else {
            clamp_timeout(args.timeout)
        };
        // Cover both backends, including foreground-only roles and the gap
        // before a process has a registered handle or background reservation.
        let Some(admission) = self.tasks.admit_command() else {
            return ShellLaunchError::Cancelled.into_result(summary);
        };
        if ctx.cancel.is_cancelled() {
            return ShellLaunchError::Cancelled.into_result(summary);
        }
        let reservation = if immediate_bg || has_wait {
            match admission.reserve_task(ctx) {
                Ok(res) => CommandLaunch::Reserved(res),
                Err(err) => {
                    return ToolRunResult::new(
                        false,
                        format!("failed to reserve background task capacity: {err}"),
                        summary,
                    );
                }
            }
        } else {
            let Ok(receipt) = admission.track_foreground(ctx) else {
                return ShellLaunchError::Cancelled.into_result(summary);
            };
            CommandLaunch::ForegroundOnly(receipt)
        };

        if !self.backend.is_native()
            || (ctx.approved_shell_environment.is_some()
                && self.backend.native_shell_environment_backend().is_none())
            || ctx.output_observer.is_some()
            || ctx.terminal_observer.is_some()
            || ctx.sandbox == crate::SandboxRequirement::Required
        {
            return self
                .run_external(ctx, &args, summary, immediate_bg, reservation, timeout_ms)
                .await;
        }

        if immediate_bg {
            let reservation = reservation.into_background();
            let (guard, rx_stdout, rx_stderr) = match self.spawn_native(ctx, &args.command, None) {
                Ok(tuple) => tuple,
                Err(err) => {
                    reservation.release_start_failed();
                    return err.into_result(summary);
                }
            };

            let pgid = guard.pgid();
            let spawned_at = tokio::time::Instant::now();
            let deadline_at = Some(spawned_at + Duration::from_millis(timeout_ms));
            let output = Arc::new(Mutex::new(String::new()));
            let pump_handle = ctx
                .output_pump_slot
                .as_ref()
                .and_then(|slot| slot.lock().ok()?.take());
            let mut reservation = reservation;
            reservation.activity = Some(OutputActivity::at(spawned_at));
            let id = self.tasks.register_reserved_full(
                reservation,
                args.command.clone(),
                pgid,
                output.clone(),
                args.description.clone(),
                ctx.call_id.clone(),
                Some(ctx.cwd.to_string_lossy().to_string()),
                crate::TaskRegistration::background(false),
            );
            let log_sink = Arc::new(Mutex::new(ForegroundOutputSink::new_attached(
                self.tasks.clone(),
                id.clone(),
            )));
            let (stdout_task, stderr_task) = take_pipes(
                rx_stdout,
                rx_stderr,
                Some(output.clone()),
                ctx.output.clone(),
                log_sink,
            );

            let tasks_clone = self.tasks.clone();
            let pipe_drain_timeout = self.pipe_drain_timeout;
            let out_tx = ctx.output.clone();
            let waiter_id = id.clone();
            let waiter_output = output.clone();
            tokio::spawn(async move {
                run_background_waiter(
                    waiter_id,
                    guard,
                    stdout_task,
                    stderr_task,
                    waiter_output,
                    deadline_at,
                    tasks_clone,
                    pipe_drain_timeout,
                    pump_handle,
                    out_tx,
                    None,
                )
                .await;
            });

            let existing = output.lock().expect("task output").clone();
            let output_file = self.tasks.log_path(&id).filter(|p| p.is_file());
            if let Err(error) = self.confirm_background(&id).await {
                return ToolRunResult::new(false, error, summary);
            }
            return background_prompt(
                &self.tasks,
                &existing,
                &id,
                output_file.as_deref(),
                self.background_policy(),
                ctx.sampling_request_id.is_some(),
                summary,
            )
            .with_display(execute_display(&args.command, Some(id), None));
        }

        let mut state_file = if ctx.read_only_bash {
            None
        } else {
            match private_state_file() {
                Ok(file) => Some(file),
                Err(err) => {
                    return ToolRunResult::new(
                        false,
                        format!("failed to create shell state file: {err}"),
                        summary,
                    );
                }
            }
        };
        let state_path = state_file.as_ref().map(|file| file.path());
        let (mut guard, rx_stdout, rx_stderr) =
            match self.spawn_native(ctx, &args.command, state_path) {
                Ok(tuple) => tuple,
                Err(err) => {
                    return err.into_result(summary);
                }
            };

        let spawned_at = tokio::time::Instant::now();
        reservation.foreground_started();
        let pgid = guard.pgid();
        let call_id = ctx
            .call_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
        let foreground_guard = self.registry.register_foreground(call_id, pgid);

        let deadline_at = Some(spawned_at + Duration::from_millis(timeout_ms));
        let output = Arc::new(Mutex::new(String::new()));
        let log_sink = Arc::new(Mutex::new(ForegroundOutputSink::new_foreground(
            self.tasks.log_store(),
            true,
        )));
        log_sink.lock().unwrap().activity = Some(OutputActivity::at(spawned_at));
        let (stdout_task, stderr_task) = take_pipes(
            rx_stdout,
            rx_stderr,
            Some(output.clone()),
            ctx.output.clone(),
            log_sink.clone(),
        );

        let deadline_sleep = async {
            if let Some(at) = deadline_at {
                tokio::time::sleep_until(at).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::pin!(deadline_sleep);

        let exit = if has_wait {
            let block_at =
                spawned_at + Duration::from_millis(args.block_until_ms.unwrap().min(timeout_ms));
            loop {
                let trigger = tokio::select! {
                    biased;
                    _ = ctx.cancel.cancelled() => break ForegroundExit::Cancelled,
                    _ = self.tasks.native_shutdown_requested() => break ForegroundExit::Cancelled,
                    _ = &mut deadline_sleep => break ForegroundExit::TimedOut,
                    res = wait_leader_unreaped(&mut guard, None) => break ForegroundExit::Leader(res),
                    _ = foreground_stall(&log_sink, None) => Handoff::Stall,
                    _ = tokio::time::sleep_until(block_at) => Handoff::Limit,
                };
                if let Some(exit) = crate::process_group::poll_leader_unreaped(&mut guard) {
                    break ForegroundExit::Leader(exit);
                }
                if deadline_at.is_some_and(|at| at <= tokio::time::Instant::now()) {
                    break ForegroundExit::TimedOut;
                }
                #[cfg(test)]
                tests::handoff_term::checkpoint(false).await;
                let id = {
                    let Some(mut sink) = trigger.claim(&log_sink) else {
                        continue;
                    };
                    let mut reserved = reservation.into_background();
                    reserved.activity = sink.activity.take();
                    let id = self.tasks.register_reserved_full(
                        reserved,
                        args.command.clone(),
                        pgid,
                        output.clone(),
                        args.description.clone(),
                        ctx.call_id.clone(),
                        Some(ctx.cwd.to_string_lossy().to_string()),
                        crate::TaskRegistration::background(false),
                    );
                    sink.attach_background(&self.tasks, &id);
                    id
                };
                #[cfg(test)]
                tests::handoff_term::checkpoint(true).await;
                // Unregister under the signal lock before moving the same
                // group owner to the waiter. A late stop may still be pending.
                guard.inherit_foreground_term(foreground_guard.unregister());
                let pump_handle = ctx
                    .output_pump_slot
                    .as_ref()
                    .and_then(|slot| slot.lock().ok()?.take());
                let existing = output.lock().expect("task output").clone();
                let output_file = self.tasks.log_path(&id).filter(|p| p.is_file());

                let tasks_clone = self.tasks.clone();
                let pipe_drain_timeout = self.pipe_drain_timeout;
                let out_tx = ctx.output.clone();
                let waiter_id = id.clone();
                let waiter_output = output.clone();
                tokio::spawn(async move {
                    run_background_waiter(
                        waiter_id,
                        guard,
                        stdout_task,
                        stderr_task,
                        waiter_output,
                        deadline_at,
                        tasks_clone,
                        pipe_drain_timeout,
                        pump_handle,
                        out_tx,
                        state_file,
                    )
                    .await;
                });

                if let Err(error) = self.confirm_background(&id).await {
                    return ToolRunResult::new(false, error, summary);
                }
                return background_prompt(
                    &self.tasks,
                    &existing,
                    &id,
                    output_file.as_deref(),
                    self.background_policy(),
                    ctx.sampling_request_id.is_some(),
                    summary,
                )
                .with_display(execute_display(&args.command, Some(id), None));
            }
        } else {
            tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => ForegroundExit::Cancelled,
                _ = self.tasks.native_shutdown_requested() => ForegroundExit::Cancelled,
                _ = &mut deadline_sleep => ForegroundExit::TimedOut,
                res = wait_leader_unreaped(&mut guard, None) => ForegroundExit::Leader(res),
            }
        };
        guard.inherit_foreground_term(foreground_guard.unregister());

        match exit {
            ForegroundExit::Leader(leader_exit) => {
                reservation.record_foreground_exit(foreground_leader_reason(&leader_exit), true);
                let drain_cap = self.pipe_drain_timeout;
                let remaining = deadline_at
                    .map(|at| at.saturating_duration_since(tokio::time::Instant::now()))
                    .unwrap_or(drain_cap);
                let drain_timeout = drain_cap.min(remaining);
                let (drain_incomplete, stdout_opt, stderr_opt, drain_cancelled) =
                    drain_foreground_pipes(
                        stdout_task,
                        stderr_task,
                        drain_timeout,
                        &self.tasks,
                        &ctx.cancel,
                    )
                    .await;

                reservation.record_foreground_exit(
                    foreground_leader_reason(&leader_exit),
                    drain_incomplete,
                );
                let (cleanup, cleanup_timed_out, cleanup_cancelled) = if drain_cancelled {
                    (
                        terminate_controlled_pgid(&mut guard, true).await,
                        false,
                        true,
                    )
                } else {
                    cleanup_with_deadline(&mut guard, deadline_at, &self.tasks, &ctx.cancel).await
                };
                let reap_failed = reap_leader(&mut guard).is_err();
                reservation.finish_foreground(
                    foreground_leader_reason(&leader_exit),
                    reap_failed || cleanup.cleanup_unconfirmed,
                    drain_incomplete,
                );

                let combined = match (stdout_opt, stderr_opt) {
                    (Some(out), Some(err)) => combined_output(&out, &err),
                    _ => output.lock().expect("task output").clone(),
                };
                let mut notes = Vec::new();
                if drain_incomplete {
                    notes.push("output_drain_incomplete: output may be missing");
                }
                if cleanup.cleanup_unconfirmed {
                    notes.push("cleanup_unconfirmed: descendant cleanup could not be confirmed");
                }
                let with_notes = |base: String| {
                    if notes.is_empty() {
                        base
                    } else {
                        format!("{}\n{base}", notes.join("\n"))
                    }
                };

                if cleanup_cancelled {
                    drop(state_file);
                    let prompt = self
                        .finalize_foreground_prompt(
                            &log_sink,
                            combined,
                            &with_notes("cancelled".into()),
                            false,
                        )
                        .await;
                    return ToolRunResult::from_outcome(
                        protocol::InvocationOutcome::Cancelled,
                        prompt,
                        summary,
                    );
                }

                let timed_out_during_drain = cleanup_timed_out
                    || drain_incomplete
                        && deadline_at.is_some_and(|at| at <= tokio::time::Instant::now());

                if timed_out_during_drain {
                    drop(state_file);
                    let prompt = self
                        .finalize_foreground_prompt(
                            &log_sink,
                            combined,
                            &with_notes(format!("timeout after {timeout_ms}ms")),
                            false,
                        )
                        .await;
                    return ToolRunResult::new(false, prompt, summary);
                }

                match leader_exit {
                    LeaderExit::Exited(0) => {
                        self.record_native_state_dump(state_file.take());
                        let prompt = self
                            .finalize_foreground_prompt(
                                &log_sink,
                                combined,
                                &with_notes("exit: 0".into()),
                                false,
                            )
                            .await;
                        foreground_result(
                            !cleanup.cleanup_unconfirmed,
                            prompt,
                            summary,
                            &args.command,
                            None,
                        )
                    }
                    LeaderExit::Exited(code) => {
                        self.record_native_state_dump(state_file.take());
                        let prompt = self
                            .finalize_foreground_prompt(
                                &log_sink,
                                combined,
                                &with_notes(format!("exit: {code}")),
                                false,
                            )
                            .await;
                        foreground_result(false, prompt, summary, &args.command, None)
                    }
                    LeaderExit::Signaled(sig) => {
                        self.record_native_state_dump(state_file.take());
                        let prompt = self
                            .finalize_foreground_prompt(
                                &log_sink,
                                combined,
                                &with_notes(format!("signal: {sig}")),
                                false,
                            )
                            .await;
                        foreground_result(false, prompt, summary, &args.command, None)
                    }
                    LeaderExit::OwnershipLost | LeaderExit::WaitError(_) => {
                        drop(state_file);
                        let prompt = self
                            .finalize_foreground_prompt(
                                &log_sink,
                                combined,
                                &with_notes("exit: error".into()),
                                false,
                            )
                            .await;
                        ToolRunResult::new(false, prompt, summary)
                    }
                }
            }
            ForegroundExit::TimedOut => {
                let (combined, outcome) = stop_foreground(
                    &mut guard,
                    stdout_task,
                    stderr_task,
                    &output,
                    format!("timeout after {timeout_ms}ms"),
                    (reservation, TerminationReason::TimedOut),
                )
                .await;
                drop(state_file);
                let prompt = self
                    .finalize_foreground_prompt(&log_sink, combined, &outcome, false)
                    .await;
                ToolRunResult::new(false, prompt, summary)
            }
            ForegroundExit::Cancelled => {
                let (combined, outcome) = stop_foreground(
                    &mut guard,
                    stdout_task,
                    stderr_task,
                    &output,
                    "cancelled".into(),
                    (reservation, TerminationReason::SessionClosed),
                )
                .await;
                drop(state_file);
                let prompt = self
                    .finalize_foreground_prompt(&log_sink, combined, &outcome, false)
                    .await;
                ToolRunResult::from_outcome(protocol::InvocationOutcome::Cancelled, prompt, summary)
            }
        }
    }
}

enum BlockStep {
    Exited(crate::BackendResult<CommandCompletion>),
    Cancelled,
    Deadline,
    Background(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) mod handoff_term {
        use super::*;
        use tokio::sync::Notify;
        use tokio::time::{timeout, Instant};

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Order {
            BeforeRegister,
            AfterRegister,
            AfterUnregister,
            Deadline,
            ExitSeven,
            NaturalExit,
            Descendant,
        }

        struct Gate {
            registered: bool,
            reached: Notify,
            resume: Notify,
        }

        tokio::task_local! {
            static HANDOFF: Arc<Gate>;
        }

        // Suspend only the selected command, outside the log and registry locks.
        pub(in crate::implementations::bash) async fn checkpoint(registered: bool) {
            if let Ok(gate) = HANDOFF.try_with(Arc::clone) {
                if gate.registered == registered {
                    gate.reached.notify_one();
                    gate.resume.notified().await;
                }
            }
        }

        async fn until(mut condition: impl FnMut() -> bool) {
            timeout(Duration::from_secs(3), async {
                while !condition() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("native handoff barrier");
        }

        async fn check(order: Order) {
            let dir = tempfile::tempdir().unwrap();
            let leader = dir.path().join("leader");
            let terms = dir.path().join("terms");
            let registry = Arc::new(BashRegistry::new());
            let tasks = Arc::new(TaskRegistry::new());
            tasks.set_owner_session_id("worker");
            let mut ctx = ToolContext::new(dir.path().into(), CancellationToken::new())
                .with_call_id("handoff");
            ctx.task_origin = Some(crate::TaskOriginRef {
                origin_session_id: "worker".into(),
                origin_agent_path: "/root/worker".into(),
                started_turn_id: "turn".into(),
                generation: 3,
            });
            let tool = BashTool::new(
                registry.clone(),
                Arc::new(Mutex::new(ShellState::new(dir.path().into()))),
                tasks.clone(),
            );
            let gate = Arc::new(Gate {
                registered: order != Order::BeforeRegister,
                reached: Notify::new(),
                resume: Notify::new(),
            });
            // TERM is recorded but does not end the process. Only the original
            // grace-period escalation can finish the non-cooperative cases.
            let command = match order {
                Order::Descendant => r#"
                    trap 'exit 7' TERM
                    sh -c 'trap "echo TERM >> terms" TERM; touch child_ready; while :; do sleep 0.02; done' >/dev/null 2>&1 &
                    while [ ! -f child_ready ]; do sleep 0.02; done
                    echo output; echo $$ > leader
                    while :; do sleep 0.02; done"#,
                Order::NaturalExit => "trap 'echo TERM >> terms' TERM; echo output; echo $$ > leader; while [ ! -f finish ]; do sleep 0.02; done; exit 7",
                Order::ExitSeven => "trap 'echo TERM >> terms; exit 7' TERM; echo output; echo $$ > leader; while :; do sleep 0.02; done",
                _ => "trap 'echo TERM >> terms' TERM; echo output; echo $$ > leader; while :; do sleep 0.02; done",
            };
            let args = BashArgs {
                command: command.into(),
                block_until_ms: Some(1),
                timeout: Some(60_000),
                description: None,
            };
            let mut run = Box::pin(HANDOFF.scope(gate.clone(), tool.run(&ctx, args)));
            tokio::select! {
                result = &mut run => panic!("no handoff: {result:?}"),
                _ = gate.reached.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("handoff blocked"),
            }
            until(|| {
                std::fs::read_to_string(&leader).is_ok_and(|s| s.trim().parse::<i32>().is_ok())
            })
            .await;
            let pid: i32 = std::fs::read_to_string(leader)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert!(pid > 1);
            assert_eq!(registry.active_calls(), ["handoff"]);
            assert_eq!(tasks.known_ids().len(), usize::from(gate.registered));
            let exited = || async {
                // SAFETY: inspect only this fixture's leader, leaving the
                // actual wait and reap to the background owner.
                until(|| unsafe {
                    let mut info = std::mem::zeroed::<libc::siginfo_t>();
                    libc::waitid(
                        libc::P_PID,
                        pid as libc::id_t,
                        &mut info,
                        libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
                    ) == 0
                        && info.si_pid() == pid
                        && info.si_code == libc::CLD_EXITED
                        && info.si_status() == 7
                })
                .await;
            };
            if order == Order::NaturalExit {
                std::fs::write(dir.path().join("finish"), "").unwrap();
                exited().await;
            }
            let mut receipt = None;
            if !matches!(order, Order::AfterUnregister | Order::Deadline) {
                let pause = tasks.pause_for_cancel();
                let deadline = Instant::now() + crate::tasks::SHUTDOWN_BUDGET;
                ctx.cancel.cancel();
                let mut cleanup =
                    Box::pin(async move { pause.cancel_owner_until("worker", deadline).await });
                if gate.registered && order != Order::Descendant {
                    let id = tasks.known_ids().pop().unwrap();
                    tokio::select! {
                        items = &mut cleanup => panic!("early receipt: {items:?}"),
                        _ = until(|| tasks.stop_reason(&id) == Some(TerminationReason::SessionClosed)) => {}
                    }
                }
                receipt = Some(cleanup);
            }
            if order != Order::AfterUnregister {
                registry.kill();
                // Do not let the waiter run until the first signal was handled.
                // Two TERM signals pending at once might otherwise coalesce.
                if order != Order::NaturalExit {
                    until(|| std::fs::read_to_string(&terms).is_ok_and(|s| s == "TERM\n")).await;
                }
                if matches!(order, Order::ExitSeven | Order::Descendant) {
                    exited().await;
                }
                if order == Order::Deadline {
                    // Cross the original total deadline before the waiter starts.
                    tokio::time::pause();
                    tokio::time::advance(Duration::from_secs(61)).await;
                    tokio::time::resume();
                }
            }
            gate.resume.notify_one();
            let result = timeout(Duration::from_secs(3), run).await.unwrap();
            assert!(registry.active_calls().is_empty());
            let ids = tasks.known_ids();
            let [id] = ids.as_slice() else {
                panic!("expected one registration: {ids:?}")
            };
            assert!(result.prompt_text.contains(id), "{result:?}");
            if order == Order::AfterUnregister {
                registry.kill();
                assert!(!terms.exists());
                assert_eq!(tasks.kill(id).await, crate::KillOutcome::Killed);
            }
            let reason = match order {
                Order::ExitSeven | Order::NaturalExit | Order::Descendant => {
                    TerminationReason::Exited(7)
                }
                Order::Deadline => TerminationReason::TimedOut,
                Order::AfterUnregister => TerminationReason::UserStopped,
                _ => TerminationReason::SessionClosed,
            };
            if let Some(receipt) = receipt {
                if order == Order::Descendant {
                    // The host has accepted cancellation and issued TERM,
                    // but the cleanup worker has not taken its first poll.
                    until(|| {
                        tasks
                            .record_snapshot(id)
                            .unwrap()
                            .confirmed_termination()
                            .is_some()
                    })
                    .await;
                }
                let items = timeout(Duration::from_secs(4), receipt).await.unwrap();
                let [item] = items.as_slice() else {
                    panic!("missing or duplicate receipt: {items:?}")
                };
                assert_eq!(&item.id, id);
                assert_eq!(item.confirmed_termination(), Some(&reason));
                assert!(!item.output_drain_incomplete && !item.cleanup_unconfirmed);
            }
            until(|| {
                tasks
                    .record_snapshot(id)
                    .unwrap()
                    .confirmed_termination()
                    .is_some()
            })
            .await;
            let item = tasks.record_snapshot(id).unwrap();
            assert_eq!(item.owner_session_id.as_deref(), Some("worker"));
            assert_eq!(item.provenance, ctx.task_origin);
            assert_eq!(item.tool_call_id, ctx.call_id);
            assert_eq!(item.confirmed_termination(), Some(&reason));
            assert!(!item.output_drain_incomplete && !item.cleanup_unconfirmed);
            assert!(tasks.snapshot(id).unwrap().output.contains("output"));
            assert!(item.needs_model_delivery && item.delivery.is_none());
            // SAFETY: signal zero probes only the process group of our command.
            assert_eq!(unsafe { libc::kill(-pid, 0) }, -1);
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ESRCH)
            );
            if order == Order::NaturalExit {
                assert!(!terms.exists());
            } else {
                assert_eq!(std::fs::read_to_string(terms).unwrap(), "TERM\n");
            }
        }

        #[tokio::test]
        async fn bg_p1_native_handoff_term_natural_exit_before_cancel() {
            check(Order::NaturalExit).await;
        }

        #[tokio::test]
        async fn bg_p1_native_handoff_term_descendant_after_leader_exit() {
            check(Order::Descendant).await;
        }

        #[tokio::test]
        async fn bg_p1_native_handoff_term_before_registration() {
            check(Order::BeforeRegister).await;
        }

        #[tokio::test]
        async fn bg_p1_native_handoff_term_after_registration() {
            check(Order::AfterRegister).await;
        }

        #[tokio::test]
        async fn bg_p1_native_handoff_term_first_stop_after_unregister() {
            check(Order::AfterUnregister).await;
        }

        #[tokio::test]
        async fn bg_p1_native_handoff_term_original_deadline() {
            check(Order::Deadline).await;
        }

        #[tokio::test]
        async fn bg_p1_native_handoff_term_exit_seven() {
            check(Order::ExitSeven).await;
        }
    }

    mod restricted_foreground {
        use super::*;
        use crate::tasks::{MAX_ACTIVE_TASKS, MAX_UNDELIVERED_TASKS, SHUTDOWN_BUDGET};
        use crate::{TaskOrigin, TaskPhase, ToolBridge};
        use std::sync::atomic::AtomicUsize;
        use tokio::sync::Notify;
        use tokio::time::{timeout, timeout_at, Instant};

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Case {
            Starting,
            Running,
            Exited,
            OutputFailed,
            ReleaseFailed,
            WaitFailed,
            LateRelease,
            LateStart,
            Success,
        }

        #[derive(Default)]
        struct Gates {
            spawning: Notify,
            start: Notify,
            waiting: Notify,
            exit: Notify,
            releasing: Notify,
            release: Notify,
            spawns: AtomicUsize,
            waits: AtomicUsize,
            stops: AtomicUsize,
            outputs: AtomicUsize,
            releases: AtomicUsize,
        }

        struct Backend(Case, Arc<Gates>);
        struct Handle(Case, Arc<Gates>, CancellationToken);

        #[async_trait]
        impl CommandBackend for Backend {
            async fn spawn(
                &self,
                spec: CommandSpec,
                cancel: CancellationToken,
            ) -> crate::BackendResult<Arc<dyn CommandHandle>> {
                assert_eq!(spec.owner.session_id, "worker");
                assert_eq!(spec.deadline, Duration::from_secs(120));
                assert!(spec.live_output.is_none());
                assert_eq!(self.1.spawns.fetch_add(1, Ordering::SeqCst), 0);
                self.1.spawning.notify_one();
                // Admission succeeded, but the backend has not returned the handle.
                self.1.start.notified().await;
                Ok(Arc::new(Handle(self.0, self.1.clone(), cancel)))
            }
        }

        #[async_trait]
        impl CommandHandle for Handle {
            async fn wait(&self) -> crate::BackendResult<CommandExit> {
                self.1.waiting.notify_one();
                let natural = matches!(self.0, Case::Exited | Case::Success);
                if natural {
                    self.1.exit.notified().await;
                } else {
                    self.2.cancelled().await;
                    if self.1.waits.fetch_add(1, Ordering::SeqCst) == 0 {
                        assert_eq!(self.1.stops.fetch_add(1, Ordering::SeqCst), 0);
                        if self.0 == Case::WaitFailed {
                            return Err(crate::BackendError::io("wait failed"));
                        }
                    } else {
                        assert!(self.0 == Case::WaitFailed);
                    }
                }
                Ok(CommandExit {
                    code: natural.then_some(if self.0 == Case::Exited { 7 } else { 0 }),
                    signal: None,
                    timed_out: false,
                    cancelled: !natural,
                    shell: None,
                })
            }

            async fn output(
                &self,
                _: Option<crate::OutputCursor>,
            ) -> crate::BackendResult<CommandOutput> {
                assert_eq!(self.1.outputs.fetch_add(1, Ordering::SeqCst), 0);
                if self.0 == Case::OutputFailed {
                    return Err(crate::BackendError::io("snapshot failed"));
                }
                let mut output = CommandOutput::empty(crate::OutputView::Snapshot);
                output.stdout = b"compile output".to_vec();
                output.stdout_total = output.stdout.len();
                output.budget = 1024;
                Ok(output)
            }

            fn request_kill(&self) {
                panic!("the foreground cancellation token already owns the stop");
            }

            async fn kill(&self) -> crate::BackendResult<()> {
                panic!("duplicate foreground signal");
            }

            async fn release(&self) -> crate::BackendResult<()> {
                let attempt = self.1.releases.fetch_add(1, Ordering::SeqCst);
                if attempt == 1 && self.0 == Case::ReleaseFailed {
                    // An explicit host shutdown retries only the failed release.
                    return Ok(());
                }
                assert_eq!(attempt, 0);
                self.1.releasing.notify_one();
                self.1.release.notified().await;
                if self.0 == Case::ReleaseFailed {
                    return Err(crate::BackendError::io("release failed"));
                }
                Ok(())
            }
        }

        fn fixture(case: Case) -> (ToolBridge, ToolContext, Arc<Gates>) {
            let gates = Arc::new(Gates::default());
            let bridge = ToolBridge::mvp_with(
                None,
                Arc::new(Backend(case, gates.clone())),
                crate::FileOpLock::new(),
            )
            .with_can_background_bash(false);
            bridge.bind_owner_session_id("worker");
            assert!(!bridge.can_background_bash());
            assert!(!bridge.contains("get_task_output") && !bridge.contains("kill_task"));
            let mut ctx = ToolContext::new(std::env::temp_dir(), CancellationToken::new());
            ctx.execution_owner.session_id = "worker".into();
            ctx.task_origin = Some(crate::TaskOriginRef {
                origin_session_id: "worker".into(),
                origin_agent_path: "/root/worker".into(),
                started_turn_id: "active".into(),
                generation: 3,
            });
            (bridge, ctx, gates)
        }

        async fn run(bridge: &ToolBridge, ctx: &ToolContext) -> ToolRunResult {
            bridge
                .call(
                    ctx.clone(),
                    "bash",
                    serde_json::json!({"command":"compile"}),
                    "fg",
                )
                .await
        }

        async fn cancel(case: Case) {
            let (bridge, ctx, gates) = fixture(case);
            let tasks = &bridge.tasks;
            let (sink, mut events) = crate::TaskEventSink::channel();
            tasks.set_event_sink(sink);
            let mut command = Box::pin(run(&bridge, &ctx));
            let starting = matches!(case, Case::Starting | Case::LateStart);
            let late = matches!(case, Case::LateStart | Case::LateRelease);
            let stage = if starting {
                &gates.spawning
            } else {
                gates.start.notify_one();
                if case == Case::Exited {
                    // Exit 7 and the output snapshot win before cancellation.
                    gates.exit.notify_one();
                    &gates.releasing
                } else {
                    &gates.waiting
                }
            };
            tokio::select! {
                result = &mut command => panic!("premature foreground return: {result:?}"),
                _ = stage.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(1)) => panic!("backend not reached"),
            }
            assert_eq!(gates.spawns.load(Ordering::SeqCst), 1);
            assert!(!tasks.has_active_tasks());
            assert_eq!(tasks.undelivered_count(), 0);
            assert!(tasks.known_ids().is_empty());
            let pause = tasks.pause_for_cancel();
            let deadline = Instant::now() + SHUTDOWN_BUDGET;
            let mut receipt = Box::pin(pause.cancel_owner_until("worker", deadline));
            ctx.cancel.cancel();
            if starting {
                tokio::select! {
                    biased;
                    rows = &mut receipt => panic!("receipt skipped pending start: {rows:?}"),
                    _ = std::future::ready(()) => {}
                }
                if !late {
                    gates.start.notify_one();
                }
            }
            if !matches!(case, Case::Exited | Case::LateStart) {
                tokio::select! {
                    result = &mut command => panic!("command returned before release: {result:?}"),
                    _ = gates.releasing.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(1)) => panic!("stop not observed"),
                }
            }
            if case != Case::Exited {
                // Hold cleanup long enough to distinguish a pending receipt
                // from one issued immediately at cancellation.
                assert!(timeout(Duration::from_millis(100), &mut receipt)
                    .await
                    .is_err());
            }
            assert!(!tasks.has_active_tasks());
            assert_eq!(tasks.undelivered_count(), 0);
            let (items, result) = if late {
                let items = timeout_at(deadline + Duration::from_millis(5), &mut receipt)
                    .await
                    .expect("cancellation budget was extended");
                assert!(Instant::now() >= deadline);
                drop(receipt);
                drop(pause);
                if starting {
                    gates.start.notify_one();
                }
                gates.release.notify_one();
                let result = timeout(Duration::from_secs(1), &mut command).await.unwrap();
                (items, result)
            } else {
                gates.release.notify_one();
                let result = timeout(Duration::from_secs(1), &mut command).await.unwrap();
                let items = timeout_at(deadline, &mut receipt).await.unwrap();
                assert!(Instant::now() < deadline);
                (items, result)
            };
            let [item] = items.as_slice() else {
                panic!("expected exactly one restricted foreground receipt: {items:?}");
            };
            assert_eq!(item.owner_session_id.as_deref(), Some("worker"));
            assert_eq!(item.tool_call_id.as_deref(), Some("fg"));
            assert_eq!(item.provenance, ctx.task_origin);
            assert_eq!(item.origin, TaskOrigin::CleanupOnly);
            assert!(!item.id.is_empty() && !item.detached);
            assert!(!item.needs_model_delivery && item.delivery.is_none());
            assert_eq!(
                item.cleanup_unconfirmed,
                late || case == Case::ReleaseFailed
            );
            assert_eq!(item.output_drain_incomplete, case == Case::OutputFailed);
            if late {
                assert_eq!(
                    item.phase,
                    if starting {
                        TaskPhase::Starting
                    } else {
                        TaskPhase::Draining
                    }
                );
                assert_eq!(
                    item.termination,
                    (!starting).then_some(TerminationReason::SessionClosed)
                );
                assert!(item.confirmed_termination().is_none());
                assert!(item.finished_at_ms.is_none());
            } else {
                let reason = if case == Case::Exited {
                    TerminationReason::Exited(7)
                } else {
                    TerminationReason::SessionClosed
                };
                assert_eq!(item.phase, TaskPhase::Terminal);
                assert_eq!(item.termination.as_ref(), Some(&reason));
                assert!(item.finished_at_ms.is_some());
                assert_eq!(
                    item.confirmed_termination(),
                    (!item.cleanup_unconfirmed).then_some(&reason)
                );
            }
            assert!(!result.ok);
            if case == Case::Exited {
                assert!(result.prompt_text.contains("exit: 7"));
            } else {
                assert_eq!(result.outcome, protocol::InvocationOutcome::Cancelled);
            }
            assert_eq!(
                result.prompt_text.contains("compile output"),
                case != Case::OutputFailed
            );
            assert_eq!(
                gates.stops.load(Ordering::SeqCst),
                usize::from(case != Case::Exited)
            );
            assert_eq!(gates.outputs.load(Ordering::SeqCst), 1);
            assert_eq!(gates.releases.load(Ordering::SeqCst), 1);
            assert!(!tasks.has_active_tasks());
            assert_eq!(tasks.undelivered_count(), 0);
            assert!(tasks.known_ids().is_empty());
            assert!(!result.prompt_text.contains(&item.id));
            assert!(!result.prompt_text.contains("task_id:"));
            assert!(tasks.snapshot(&item.id).is_none() && tasks.stop_notify(&item.id).is_none());
            if case == Case::ReleaseFailed {
                let cleanup = tasks.shutdown_all_bounded(SHUTDOWN_BUDGET).await;
                assert!(cleanup.cleanup_unconfirmed_task_ids.is_empty() && !cleanup.timed_out);
                assert_eq!(gates.releases.load(Ordering::SeqCst), 2);
                assert_eq!(gates.stops.load(Ordering::SeqCst), 1);
                assert!(item.cleanup_unconfirmed && item.confirmed_termination().is_none());
                assert!(tasks.known_ids().is_empty());
            }
            assert!(!tasks.retainable(&item.id) && !tasks.received_service(&item.id));
            assert!(tasks.incoming_handoffs("worker").handoffs.is_empty());
            assert!(tasks.stall_round(&item.id).is_none());
            assert!(
                events.try_recv().is_err(),
                "foreground receipt emitted a task event"
            );
            assert!(!bridge.contains("get_task_output") && !bridge.contains("kill_task"));
        }

        #[tokio::test]
        async fn bg_p1_restricted_fg_native_sends_term_once() {
            let dir = tempfile::tempdir().unwrap();
            let started = dir.path().join("ready");
            let terms = dir.path().join("terms");
            let registry = Arc::new(BashRegistry::new());
            let tasks = Arc::new(TaskRegistry::new());
            tasks.set_owner_session_id("worker");
            let ctx =
                ToolContext::new(dir.path().into(), CancellationToken::new()).with_call_id("fg");
            let tool = BashTool::new(
                registry.clone(),
                Arc::new(Mutex::new(ShellState::new(dir.path().into()))),
                tasks.clone(),
            )
            .with_can_background_bash(false);
            // Ignore TERM until the supervisor escalates. Hold the Rust waiter
            // between the host's first TERM and its own cancellation branch
            // so two TERM deliveries cannot coalesce in the kernel.
            let mut run = Box::pin(tool.run(&ctx, BashArgs {
                command: "trap 'echo TERM >> terms' TERM; touch ready; while :; do sleep 0.02; done".into(),
                block_until_ms: None, timeout: None, description: None,
            }));
            let marker = |path: std::path::PathBuf| async move {
                timeout(Duration::from_secs(5), async {
                    while !path.exists() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .expect("missing shell barrier");
            };
            tokio::select! {
                result = &mut run => panic!("early exit {result:?}"),
                _ = marker(started) => {}
            }
            assert_eq!(registry.active_calls(), ["fg"]);
            let pause = tasks.pause_for_cancel();
            let deadline = Instant::now() + SHUTDOWN_BUDGET;
            ctx.cancel.cancel();
            registry.kill();
            marker(terms.clone()).await;
            registry.kill(); // Redelivery must reuse the same stop.
            let result = timeout_at(deadline, run).await.unwrap();
            assert_eq!(result.outcome, protocol::InvocationOutcome::Cancelled);
            let items = pause.cancel_owner_until("worker", deadline).await;
            assert_eq!(items.len(), 1);
            assert_eq!(
                items[0].confirmed_termination(),
                Some(&TerminationReason::SessionClosed)
            );
            assert!(registry.active_calls().is_empty());
            assert_eq!(std::fs::read_to_string(terms).unwrap(), "TERM\n");
        }

        #[tokio::test(start_paused = true)]
        async fn bg_p1_restricted_fg_backend_wait_error_stays_private() {
            let (bridge, ctx, gates) = fixture(Case::WaitFailed);
            let tasks = &bridge.tasks;
            gates.start.notify_one();
            let mut command = Box::pin(run(&bridge, &ctx));
            tokio::select! {
                _ = &mut command => panic!("wait not reached"),
                _ = gates.waiting.notified() => {}
            }
            let pause = tasks.pause_for_cancel();
            let deadline = Instant::now() + SHUTDOWN_BUDGET;
            assert!(pause
                .cancel_owner_until("sibling", deadline)
                .await
                .is_empty());
            assert_eq!(gates.stops.load(Ordering::SeqCst), 0);
            ctx.cancel.cancel();
            let result = timeout_at(deadline, command).await.unwrap();
            let items = pause.cancel_owner_until("worker", deadline).await;
            let [item] = items.as_slice() else {
                panic!("{items:?}")
            };
            assert!(item.cleanup_unconfirmed && item.termination.is_none());
            assert_eq!(item.provenance, ctx.task_origin);
            assert!(!result.ok && !result.prompt_text.contains("task_id:"));
            assert!(tasks.known_ids().is_empty() && !tasks.has_active_tasks());
            assert_eq!(tasks.undelivered_count(), 0);
            assert_eq!(gates.releases.load(Ordering::SeqCst), 0);
            let no_time = tasks.shutdown_all_bounded(Duration::ZERO).await;
            assert!(no_time.timed_out);
            assert_eq!(no_time.cleanup_unconfirmed_task_ids, [item.id.clone()]);
            assert_eq!(gates.waits.load(Ordering::SeqCst), 1);
            gates.release.notify_one();
            let (first, second) = tokio::join!(
                tasks.shutdown_all_bounded(SHUTDOWN_BUDGET),
                tasks.shutdown_all_bounded(SHUTDOWN_BUDGET)
            );
            assert!(
                first.cleanup_unconfirmed_task_ids.is_empty()
                    && second.cleanup_unconfirmed_task_ids.is_empty()
            );
            assert_eq!(gates.waits.load(Ordering::SeqCst), 2);
            assert_eq!(gates.releases.load(Ordering::SeqCst), 1);
            assert_eq!(gates.stops.load(Ordering::SeqCst), 1);
            assert!(item.cleanup_unconfirmed && item.confirmed_termination().is_none());
        }

        #[tokio::test(start_paused = true)]
        async fn bg_p1_restricted_fg_backend_cancel_during_start() {
            cancel(Case::Starting).await;
        }

        #[tokio::test(start_paused = true)]
        async fn bg_p1_restricted_fg_backend_cancel_running_waits_for_release() {
            cancel(Case::Running).await;
        }

        #[tokio::test(start_paused = true)]
        async fn bg_p1_restricted_fg_backend_exit_before_cancel_preserves_seven() {
            cancel(Case::Exited).await;
        }

        #[tokio::test(start_paused = true)]
        async fn bg_p1_restricted_fg_backend_output_failure() {
            cancel(Case::OutputFailed).await;
        }

        #[tokio::test(start_paused = true)]
        async fn bg_p1_restricted_fg_backend_release_failure() {
            cancel(Case::ReleaseFailed).await;
        }

        #[tokio::test(start_paused = true)]
        async fn bg_p1_restricted_fg_backend_start_after_deadline() {
            cancel(Case::LateStart).await;
        }

        #[tokio::test(start_paused = true)]
        async fn bg_p1_restricted_fg_backend_release_after_deadline() {
            cancel(Case::LateRelease).await;
        }

        #[tokio::test(start_paused = true)]
        async fn bg_p1_restricted_fg_backend_full_background_capacity() {
            for (active, pending) in [
                (MAX_ACTIVE_TASKS, MAX_ACTIVE_TASKS),
                (0, MAX_UNDELIVERED_TASKS),
                (MAX_ACTIVE_TASKS, MAX_UNDELIVERED_TASKS),
            ] {
                let (bridge, ctx, gates) = fixture(Case::Success);
                let tasks = &bridge.tasks;
                for i in 0..pending {
                    let id = tasks.register_reserved(
                        tasks.reserve_capacity().unwrap(),
                        "existing".into(),
                        0,
                        Default::default(),
                        None,
                    );
                    if i < pending - active {
                        tasks.commit_terminal(
                            &id,
                            TerminationReason::Exited(0),
                            false,
                            false,
                            None,
                        );
                    }
                }
                let ids = tasks.known_ids();
                let (sink, mut events) = crate::TaskEventSink::channel();
                tasks.set_event_sink(sink);
                let check = || {
                    assert_eq!(tasks.known_ids(), ids);
                    assert_eq!(tasks.running_snapshots().len(), active);
                    assert_eq!(tasks.has_active_tasks(), active != 0);
                    assert_eq!(tasks.undelivered_count(), pending);
                    let expected = if active == MAX_ACTIVE_TASKS {
                        crate::CapacityError::TooManyActive(active)
                    } else {
                        crate::CapacityError::TooManyUndelivered(pending)
                    };
                    assert_eq!(tasks.reserve_capacity().err(), Some(expected));
                };
                check();
                let mut command = Box::pin(run(&bridge, &ctx));
                for (stage, advance) in [
                    (&gates.spawning, &gates.start),
                    (&gates.waiting, &gates.exit),
                    (&gates.releasing, &gates.release),
                ] {
                    tokio::select! {
                        result = &mut command => panic!("premature return at capacity: {result:?}"),
                        _ = stage.notified() => {}
                        _ = tokio::time::sleep(Duration::from_secs(1)) => panic!("backend not reached"),
                    }
                    check();
                    advance.notify_one();
                }
                let result = timeout(Duration::from_secs(1), command).await.unwrap();
                assert!(result.ok && result.prompt_text.contains("compile output"));
                assert!(!result.prompt_text.contains("task_id:"));
                assert_eq!(gates.spawns.load(Ordering::SeqCst), 1);
                assert_eq!(gates.stops.load(Ordering::SeqCst), 0);
                assert_eq!(gates.outputs.load(Ordering::SeqCst), 1);
                assert_eq!(gates.releases.load(Ordering::SeqCst), 1);
                check();
                assert!(events.try_recv().is_err());
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_review_cancel_foreground_waits_for_release() {
        cancel_foreground_at_release(ForegroundOrder::Confirmed).await;
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_review_cancel_foreground_release_outlives_budget() {
        cancel_foreground_at_release(ForegroundOrder::Late).await;
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_review_cancel_foreground_preserves_exit_before_first_poll() {
        cancel_foreground_at_release(ForegroundOrder::ExitedFirst).await;
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_review_cancel_foreground_failed_release_keeps_one_id() {
        cancel_foreground_at_release(ForegroundOrder::Failed).await;
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ForegroundOrder {
        Confirmed,
        Late,
        ExitedFirst,
        Failed,
    }

    async fn cancel_foreground_at_release(order: ForegroundOrder) {
        use std::sync::atomic::AtomicUsize;
        use tokio::sync::Notify;
        use tokio::time::{timeout, timeout_at, Instant};

        struct Backend(Arc<Handle>);
        struct Handle {
            order: ForegroundOrder,
            waiting: Notify,
            releasing: Notify,
            allow_release: Notify,
            releases: AtomicUsize,
            started_at: Instant,
            stopped: Mutex<Option<CancellationToken>>,
        }
        #[async_trait]
        impl CommandBackend for Backend {
            async fn spawn(
                &self,
                _: CommandSpec,
                cancel: CancellationToken,
            ) -> crate::BackendResult<Arc<dyn CommandHandle>> {
                assert!(self.0.stopped.lock().unwrap().replace(cancel).is_none());
                Ok(self.0.clone())
            }
        }
        #[async_trait]
        impl CommandHandle for Handle {
            fn started_at(&self) -> Option<Instant> {
                Some(self.started_at)
            }
            async fn wait(&self) -> crate::BackendResult<CommandExit> {
                let stopped = self.stopped.lock().unwrap().as_ref().unwrap().clone();
                self.waiting.notify_one();
                stopped.cancelled().await;
                // An already reaped process can win the stop race.
                let natural = self.order == ForegroundOrder::ExitedFirst;
                Ok(CommandExit {
                    code: natural.then_some(7),
                    signal: None,
                    timed_out: false,
                    cancelled: !natural,
                    shell: None,
                })
            }
            async fn output(
                &self,
                _: Option<crate::OutputCursor>,
            ) -> crate::BackendResult<CommandOutput> {
                Ok(CommandOutput::empty(crate::OutputView::Snapshot))
            }
            fn request_kill(&self) {
                panic!("the foreground cancellation token already stopped the process");
            }
            async fn kill(&self) -> crate::BackendResult<()> {
                panic!("duplicate foreground stop");
            }
            async fn release(&self) -> crate::BackendResult<()> {
                assert_eq!(self.releases.fetch_add(1, Ordering::SeqCst), 0);
                self.releasing.notify_one();
                self.allow_release.notified().await;
                if self.order == ForegroundOrder::Failed {
                    return Err(crate::BackendError::denied("release unconfirmed"));
                }
                Ok(())
            }
        }

        let handle = Arc::new(Handle {
            order,
            waiting: Notify::new(),
            releasing: Notify::new(),
            allow_release: Notify::new(),
            releases: AtomicUsize::new(0),
            started_at: Instant::now(),
            stopped: Mutex::new(None),
        });
        let tasks = Arc::new(TaskRegistry::new());
        tasks.set_owner_session_id("worker");
        let cwd = std::env::temp_dir();
        let mut ctx = ToolContext::new(cwd.clone(), CancellationToken::new()).with_call_id("fg");
        ctx.task_origin = Some(crate::TaskOriginRef {
            origin_session_id: "worker".into(),
            origin_agent_path: "/root/worker".into(),
            started_turn_id: "active".into(),
            generation: 3,
        });
        let tool = BashTool::new(
            Arc::new(BashRegistry::new()),
            Arc::new(Mutex::new(ShellState::new(cwd))),
            tasks.clone(),
        )
        .with_backend(Arc::new(Backend(handle.clone())))
        .with_can_background_bash(true);
        let run = tool.run(
            &ctx,
            BashArgs {
                command: "compile".into(),
                description: None,
                block_until_ms: Some(30_000),
                timeout: None,
            },
        );
        tokio::pin!(run);
        tokio::select! {
            _ = &mut run => panic!("command returned before the backend wait"),
            _ = handle.waiting.notified() => {}
        }
        assert!(tasks.known_ids().is_empty());
        let pause = tasks.pause_for_cancel();
        let deadline = Instant::now() + crate::SHUTDOWN_BUDGET;
        let mut receipt = Box::pin(pause.cancel_owner_until("worker", deadline));
        if order != ForegroundOrder::ExitedFirst {
            tokio::select! {
                biased;
                _ = &mut receipt => panic!("receipt omitted the running foreground command"),
                _ = std::future::ready(()) => {}
            }
        }
        ctx.cancel.cancel();
        tokio::select! {
            _ = &mut run => panic!("command returned before release"),
            _ = handle.releasing.notified() => {}
            _ = tokio::time::sleep(Duration::from_secs(1)) => panic!("foreground stop not received"),
        }
        assert!(tasks.running_snapshots().is_empty());
        if order != ForegroundOrder::ExitedFirst {
            tokio::select! {
                biased;
                records = &mut receipt => panic!("receipt preceded release confirmation: {records:?}"),
                _ = std::future::ready(()) => {}
            }
        }
        let (items, result) = if order == ForegroundOrder::Late {
            let items = timeout_at(deadline + Duration::from_millis(5), &mut receipt)
                .await
                .unwrap();
            assert!(Instant::now() >= deadline);
            drop(receipt);
            drop(pause);
            handle.allow_release.notify_one();
            (
                items,
                timeout(Duration::from_secs(1), &mut run).await.unwrap(),
            )
        } else {
            handle.allow_release.notify_one();
            let result = timeout(Duration::from_secs(1), &mut run).await.unwrap();
            let items = timeout_at(deadline + Duration::from_millis(5), &mut receipt)
                .await
                .unwrap();
            assert!(Instant::now() < deadline);
            (items, result)
        };
        assert!(!result.ok);
        assert_eq!(handle.releases.load(Ordering::SeqCst), 1);
        let [item] = items.as_slice() else {
            panic!("missing or duplicate foreground receipt: {items:?}")
        };
        assert_eq!(item.owner_session_id.as_deref(), Some("worker"));
        assert_eq!(item.provenance, ctx.task_origin);
        assert_eq!(item.tool_call_id, ctx.call_id);
        assert!(!item.id.is_empty() && item.delivery.is_none());
        if order == ForegroundOrder::Failed {
            assert!(item.cleanup_unconfirmed);
            assert_eq!(tasks.known_ids(), vec![item.id.clone()]);
            assert!(result.prompt_text.contains(&item.id));
        } else {
            assert!(
                tasks.known_ids().is_empty(),
                "foreground completion must not create a background job"
            );
            match order {
                ForegroundOrder::Late => assert!(item.cleanup_unconfirmed),
                ForegroundOrder::ExitedFirst => assert_eq!(
                    item.confirmed_termination(),
                    Some(&TerminationReason::Exited(7))
                ),
                ForegroundOrder::Confirmed => assert_eq!(
                    item.confirmed_termination(),
                    Some(&TerminationReason::SessionClosed)
                ),
                ForegroundOrder::Failed => unreachable!(),
            }
        }
    }

    #[test]
    fn bg_p0_reliable_output_foreground_deadline() {
        for (timeout, block, foreground) in [
            (Some(15_000), None, true),
            (None, None, false),
            (Some(0), None, false),
            (Some(15_000), Some(0), false),
            (Some(15_000), Some(10_000), false),
            (Some(150_000), Some(180_000), false),
        ] {
            let args = BashArgs {
                command: "true".into(),
                description: None,
                timeout,
                block_until_ms: block,
            };
            assert_eq!(args.guaranteed_foreground(true), foreground);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p0_clock_bash_timeout_clamps_without_extending_handoff() {
        struct Backend {
            expected: Duration,
            foreground_only: bool,
        }
        struct Handle {
            stopped: CancellationToken,
            deadline: Option<Duration>,
        }

        #[async_trait]
        impl CommandBackend for Backend {
            async fn spawn(
                &self,
                spec: CommandSpec,
                cancel: CancellationToken,
            ) -> crate::BackendResult<Arc<dyn CommandHandle>> {
                assert_eq!(spec.deadline, self.expected);
                Ok(Arc::new(Handle {
                    stopped: cancel,
                    // Foreground-only execution delegates the timer to the backend.
                    // Otherwise require the host itself to request termination.
                    deadline: self.foreground_only.then_some(spec.deadline),
                }))
            }
        }

        #[async_trait]
        impl CommandHandle for Handle {
            fn output_monitoring(&self) -> crate::OutputMonitoring {
                crate::OutputMonitoring::Stream
            }
            async fn output(
                &self,
                _: Option<crate::OutputCursor>,
            ) -> crate::BackendResult<CommandOutput> {
                Ok(CommandOutput::empty(crate::OutputView::Snapshot))
            }
            async fn wait(&self) -> crate::BackendResult<CommandExit> {
                if let Some(deadline) = self.deadline {
                    tokio::time::sleep(deadline).await;
                } else {
                    self.stopped.cancelled().await;
                }
                Ok(CommandExit {
                    code: None,
                    signal: None,
                    timed_out: self.deadline.is_some(),
                    cancelled: self.stopped.is_cancelled(),
                    shell: None,
                })
            }
            fn request_kill(&self) {
                self.stopped.cancel();
            }
            async fn kill(&self) -> crate::BackendResult<()> {
                self.request_kill();
                Ok(())
            }
            async fn release(&self) -> crate::BackendResult<()> {
                Ok(())
            }
        }

        // (timeout, foreground wait or restricted role, host cap, total, handoff)
        for (timeout, block, cap, total, handoff) in [
            (
                Some(300_001),
                Some(30_000),
                36_000_000,
                300_000,
                Some(30_000),
            ),
            (Some(300_001), Some(30_000), 45_000, 45_000, Some(30_000)),
            (Some(300_001), Some(30_000), 15_000, 15_000, None),
            (Some(300_001), Some(30_000), 30_000, 30_000, None),
            (Some(120_000), Some(300_001), 500_000, 120_000, None),
            (Some(200), Some(i64::MAX as u64), 500_000, 200, None),
            (Some(u64::MAX), Some(0), 500_000, 300_000, Some(0)),
            (Some(0), Some(0), 500_000, 500_000, Some(0)),
            (None, Some(0), 500_000, 500_000, Some(0)),
            (Some(300_001), None, 45_000, 300_000, None),
            (Some(0), None, 45_000, 120_000, None),
            (None, None, 45_000, 120_000, None),
        ] {
            let expected = Duration::from_millis(total);
            let cwd = std::env::temp_dir();
            let ctx = ToolContext::new(cwd.clone(), CancellationToken::new());
            let tool = BashTool::new(
                Arc::new(BashRegistry::new()),
                Arc::new(Mutex::new(ShellState::new(cwd))),
                Arc::new(TaskRegistry::new()),
            )
            .with_backend(Arc::new(Backend {
                expected,
                foreground_only: block.is_none(),
            }))
            .with_can_background_bash(block.is_some())
            .with_background_max_runtime(Duration::from_millis(cap));
            let mut raw = serde_json::json!({"command": "compile"});
            if let Some(ms) = block {
                raw["block_until_ms"] = serde_json::json!(ms);
            }
            if let Some(ms) = timeout {
                raw["timeout"] = serde_json::json!(ms);
            }
            let args = BashArgs::parse_for_role(&raw, block.is_some()).unwrap();
            assert_eq!(args.block_until_ms, block);
            let start = tokio::time::Instant::now();
            let result = tool.run(&ctx, args).await;
            let ids = tool.tasks.known_ids();
            if let Some(at) = handoff {
                assert!(result.ok, "{}", result.prompt_text);
                assert_eq!(start.elapsed(), Duration::from_millis(at));
                assert_eq!(ids.len(), 1);
                assert!(result.prompt_text.contains(&ids[0]));
                tool.tasks.wait(&ids[0], total + 1).await.unwrap();
                let record = tool.tasks.record_snapshot(&ids[0]).unwrap();
                assert_eq!(
                    record.confirmed_termination(),
                    Some(&TerminationReason::TimedOut)
                );
                assert!(!record.output_drain_incomplete);
            } else {
                assert!(
                    !result.ok
                        && result
                            .prompt_text
                            .contains(&format!("timeout after {total}ms"))
                );
                assert!(ids.is_empty() && !result.prompt_text.contains("task_id:"));
            }
            assert_eq!(start.elapsed(), expected);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_guidance_background_receipt() {
        let tasks = TaskRegistry::new();
        let id = tasks.register_reserved(
            tasks.reserve_capacity().unwrap(),
            "service".into(),
            1,
            Default::default(),
            None,
        );
        for finish_policy in [
            crate::FinishPolicy::ChildBlock,
            crate::FinishPolicy::HeadlessBlock,
            crate::FinishPolicy::InteractiveRoot,
        ] {
            let result = background_prompt(
                &tasks,
                "READY",
                &id,
                None,
                crate::BackgroundTaskPolicy {
                    can_background_bash: true,
                    auto_wake: false,
                    finish_policy,
                },
                false,
                String::new(),
            );
            assert!(result.prompt_text.contains("terminal status and exit code"));
            assert!(result.prompt_text.contains("only task_id"));
            assert!(result
                .prompt_text
                .contains(&format!("task_id: {id}\nauto_wake: false\n")));
            assert!(!result.prompt_text.contains("detached:"));
            assert!(!result.prompt_text.contains("host-authorized"));
            assert_eq!(
                result.prompt_text.contains("Never submit early"),
                finish_policy == crate::FinishPolicy::ChildBlock
            );
            assert_eq!(
                result.prompt_text.contains("retain_task_ids"),
                finish_policy == crate::FinishPolicy::InteractiveRoot
            );
            assert!(tasks.record_snapshot(&id).unwrap().delivery.is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p0_stall_diagnostic_bash_tail() {
        let tasks = TaskRegistry::new();
        tasks.set_owner_session_id("s");
        let id = tasks.register_reserved(
            tasks.reserve_capacity().unwrap(),
            "test".into(),
            1,
            Default::default(),
            None,
        );
        tokio::time::sleep(Duration::from_secs(121)).await;
        for log in [None, Some(std::path::Path::new("/full/log"))] {
            let output = format!("{}diagnostic tail", "x".repeat(MAX_DISPLAY_BYTES));
            let result = background_prompt(
                &tasks,
                &output,
                &id,
                log,
                Default::default(),
                true,
                String::new(),
            );
            let (_, proof) = &result.stalls[0];
            assert!(proof.visible_in(&result.prompt_text));
            let mut cropped = result.prompt_text.clone();
            let material = proof.material.as_ref().unwrap();
            cropped.replace_range(
                material.offset..material.offset + material.line.len(),
                &" ".repeat(material.line.len()),
            );
            assert!(proof.alert.visible_in(&cropped));
            assert!(!proof.visible_in(&cropped));
            assert!(proof
                .material
                .as_ref()
                .unwrap()
                .line
                .contains(if log.is_some() {
                    "/full/log"
                } else {
                    "diagnostic tail"
                }));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p0_stall_id_bash_requires_launch_line() {
        let tasks = TaskRegistry::new();
        tasks.set_owner_session_id("s");
        let id = tasks.register_reserved(
            tasks.reserve_capacity().unwrap(),
            "test".into(),
            1,
            Default::default(),
            None,
        );
        tokio::time::sleep(Duration::from_secs(121)).await;
        let launch = format!("task_id: {id}\n");
        for output in [
            String::new(),
            launch.clone(),
            format!("{}{launch}", "x".repeat(MAX_DISPLAY_BYTES)),
        ] {
            let result = background_prompt(
                &tasks,
                &output,
                &id,
                Some(std::path::Path::new("/full/log")),
                Default::default(),
                true,
                String::new(),
            );
            let (_, proof) = &result.stalls[0];
            assert!(proof.visible_in(&result.prompt_text));
            let mut cropped = result.prompt_text;
            let start = cropped[..proof.alert.offset].rfind(&launch).unwrap();
            cropped.replace_range(start..start + launch.len(), &" ".repeat(launch.len()));
            assert!(proof.alert.visible_in(&cropped));
            assert!(proof.material.as_ref().unwrap().visible_in(&cropped));
            assert!(!proof.visible_in(&cropped));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p0_stall_fragments_bash_minimal_span() {
        let tasks = TaskRegistry::new();
        tasks.set_owner_session_id("s");
        let id = tasks.register_reserved(
            tasks.reserve_capacity().unwrap(),
            "test".into(),
            1,
            Default::default(),
            None,
        );
        tokio::time::sleep(Duration::from_secs(121)).await;
        for output in [
            String::new(),
            "wait_reason: suspected_stall\n".into(),
            "界".repeat(MAX_DISPLAY_BYTES),
        ] {
            let result = background_prompt(
                &tasks,
                &output,
                &id,
                None,
                Default::default(),
                true,
                String::new(),
            );
            let proof = &result.stalls[0].1;
            assert!(proof.visible_in(&result.prompt_text));
            let span = &proof.alert;
            let before = &result.prompt_text[..span.offset];
            let after = &result.prompt_text[span.offset + span.line.len()..];
            assert!(before.ends_with(&format!("task_id: {id}\nauto_wake: false\n")));
            assert!(span
                .line
                .starts_with("wait_reason: suspected_stall\nidle_ms: "));
            assert!(span.line.ends_with("stall_count: 1\n"));
            assert!(
                after.contains("Use get_task_output")
                    && after.contains("Tool success does not imply a successful command exit.")
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p0_stall_delivery_bash() {
        let tasks = TaskRegistry::new();
        tasks.set_owner_session_id("s");
        let id = tasks.register_reserved(
            tasks.reserve_capacity().unwrap(),
            "test".into(),
            1,
            Default::default(),
            None,
        );
        tokio::time::sleep(Duration::from_secs(121)).await;
        let result = background_prompt(
            &tasks,
            "wait_reason: suspected_stall",
            &id,
            None,
            Default::default(),
            true,
            String::new(),
        );
        let (e, p) = &result.stalls[0];
        assert!(p.visible_in(&result.prompt_text));
        let p = &p.alert;
        assert!(p.offset > 0);
        assert_eq!(
            &result.prompt_text[p.offset..p.offset + p.line.len()],
            p.line
        );
        assert!(tasks.confirm_stall(e));
        let wait = tasks
            .wait_all_with_reason(&[id], 15000, &CancellationToken::new())
            .await;
        assert_eq!(wait.items[0].reason, crate::WaitReason::Deadline);
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p0_clock_native_stall_candidate_is_provisional() {
        let mut sink = ForegroundOutputSink::new_foreground(None, false);
        let start = tokio::time::Instant::now();
        sink.activity = Some(OutputActivity::at(start));
        let sink = Mutex::new(sink);
        foreground_stall(&sink, None).await;
        let mut guard = sink.lock().unwrap();
        assert_eq!(
            guard.activity.as_ref().unwrap().next_stall_at(),
            Some(start + Duration::from_secs(120))
        );
        guard.push(b"resumed");
        drop(guard);
        assert!(Handoff::Stall.claim(&sink).is_none());
        let guard = Handoff::Limit.claim(&sink).unwrap();
        assert_eq!(
            guard.activity.as_ref().unwrap().next_stall_at(),
            Some(start + Duration::from_secs(240))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p0_clock_spill_and_buffer_transfer() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            crate::TaskLogStore::new_persistent(dir.path().join("logs.jsonl"), Default::default())
                .unwrap(),
        );
        let tasks = Arc::new(TaskRegistry::new().with_log_store(store.clone()));
        for len in [4, MAX_DISPLAY_BYTES + 1] {
            let mut reservation = tasks.reserve_capacity().unwrap();
            let mut sink = ForegroundOutputSink::new_foreground(Some(store.clone()), true);
            let start = tokio::time::Instant::now();
            sink.activity = Some(OutputActivity::at(start));
            tokio::time::advance(Duration::from_secs(10)).await;
            let bytes = vec![b'x'; len];
            sink.push(&bytes);
            assert_eq!(sink.is_spilled(), len > MAX_DISPLAY_BYTES);
            tokio::time::advance(Duration::from_secs(20)).await;
            reservation.activity = sink.activity.take();
            let id =
                tasks.register_reserved(reservation, "fixture".into(), 1, Default::default(), None);
            sink.attach_background(&tasks, &id);
            let wait = tasks
                .wait_all_with_reason(std::slice::from_ref(&id), 150000, &CancellationToken::new())
                .await;
            let p = wait.items[0].progress.unwrap();
            assert_eq!(wait.items[0].reason, crate::WaitReason::SuspectedStall);
            assert_eq!(
                (p.elapsed_ms, p.idle_ms, p.output_bytes, p.progress_version),
                (130000, 120000, len as u64, 1)
            );
            tasks.commit_terminal(&id, TerminationReason::Exited(0), false, false, None);
            store.flush().await.unwrap();
            assert_eq!(
                std::fs::read(store.log_path_for(&id).unwrap()).unwrap(),
                bytes
            );
        }
        store.quiesce_for_delete().await;
    }
}
