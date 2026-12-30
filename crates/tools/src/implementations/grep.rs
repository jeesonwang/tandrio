use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::backends::{BackendErrorKind, DirectoryEntryKind, FileIntent, TextSnapshot};
use crate::paths::{format_session_display_path, resolve_session_path, scrub_home_dir_text};
use crate::schema::IntegerSchema;
use crate::tool::{permission_denied, ClassifierProjection, Tool, ToolContext, ToolRunResult};
use crate::{
    clamp_display_text, SearchDisplay, SearchGroup, SearchLine, SearchLineKind, ToolDisplayData,
    MAX_DISPLAY_BYTES,
};

const CONTENT_LINE_DEFAULT: usize = 200;
const CONTENT_LINE_LIMIT: usize = 2_000;
const MAX_CHARS_PER_LINE: usize = 1_000;
const GREP_TIMEOUT: Duration = Duration::from_secs(20);
const LOCAL_RG_REAP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_UNREAPED_LOCAL_RG: usize = 16;
const REAPER_POLL_INTERVAL: Duration = Duration::from_millis(50);
const STDERR_BYTE_LIMIT: usize = 64 * 1024;
const MAX_BACKEND_SEARCH_ENTRIES: usize = 65_536;
const MAX_BACKEND_SEARCH_DEPTH: usize = 128;
const MAX_BACKEND_PATH_BYTES: usize = 16 * 1024 * 1024;
const MAX_BACKEND_INPUT_BYTES: usize = 128 * 1024 * 1024;
const MAX_BACKEND_IGNORE_BYTES: usize = 4 * 1024 * 1024;
const MAX_BACKEND_FILE_BYTES: usize = 5 * 1024 * 1024;

fn rg_path() -> PathBuf {
    if let Ok(path) = std::env::var("RG_BIN_PATH") {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    PathBuf::from("rg")
}

#[cfg(test)]
pub(crate) fn rg_available() -> bool {
    std::process::Command::new(rg_path())
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GrepArgs {
    #[schemars(
        description = "The regular expression pattern to search for in file contents (rg --regexp)"
    )]
    pub pattern: String,
    #[schemars(
        description = "File or directory to search in (rg pattern -- PATH). Defaults to workspace path."
    )]
    pub path: Option<String>,
    #[schemars(
        description = r#"Glob pattern (rg --glob GLOB -- PATH) to filter files (e.g. "*.js", "*.{ts,tsx}")."#
    )]
    pub glob: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_usize"
    )]
    #[schemars(
        with = "IntegerSchema",
        description = "Number of context lines to show before and after each match (rg -C). Defaults to 0."
    )]
    pub context: Option<usize>,
    #[serde(
        rename = "-i",
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_bool"
    )]
    #[schemars(rename = "-i", description = "Case insensitive search (rg -i).")]
    pub case_insensitive: bool,
    #[schemars(
        description = "File type to search (rg --type). Common types: js, py, rust, go, java, etc. More efficient than glob for standard file types."
    )]
    pub r#type: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_usize"
    )]
    #[schemars(
        with = "IntegerSchema",
        description = "Limit output to first N matching lines (context lines do not count toward head_limit). Defaults to 200 matches, max 2000."
    )]
    pub head_limit: Option<usize>,
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_bool"
    )]
    #[schemars(
        description = "Enable multiline mode where . matches newlines and patterns can span lines (rg -U --multiline-dotall)."
    )]
    pub multiline: bool,
}

pub struct GrepTool;

fn effective_head_limit(args: &GrepArgs) -> usize {
    args.head_limit
        .unwrap_or(CONTENT_LINE_DEFAULT)
        .min(CONTENT_LINE_LIMIT)
}

fn rg_max_count_arg(max_matches: usize) -> usize {
    if max_matches == 0 {
        0
    } else {
        max_matches.saturating_add(1)
    }
}

fn max_grep_stdout_bytes(match_limit: usize, context: usize) -> usize {
    let lines_per_match = context.saturating_mul(2).saturating_add(1).min(64);
    match_limit
        .saturating_mul(lines_per_match)
        .saturating_mul(2048)
        .clamp(16 * 1024, 64 * 1024)
}

#[derive(Default, Debug, PartialEq, Eq)]
struct CappedMatchRead {
    bytes: Vec<u8>,
    match_capped: bool,
    byte_capped: bool,
    stopped_early: bool,
}

fn stop_for_capped_output(
    child: &mut tokio::process::Child,
    signal: Result<(), tokio::sync::oneshot::error::RecvError>,
) -> bool {
    signal.is_ok() && child.start_kill().is_ok()
}

// Closing a capped reader can make rg return 1 on a broken pipe before it
// counts the first match. Only accept that exit with captured output and
// no diagnostic. A normal EOF, a real rg error and a signal stay distinct.
fn capped_pipe_exit(
    status: &std::process::ExitStatus,
    stopped_early: bool,
    stdout: &[u8],
    stderr: &[u8],
) -> bool {
    stopped_early && !stdout.is_empty() && stderr.is_empty() && status.code() == Some(1)
}

fn exited_on_signal(status: &std::process::ExitStatus, signal: i32) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal() == Some(signal)
    }
    #[cfg(not(unix))]
    {
        let _ = (status, signal);
        false
    }
}

trait ReapableChild: Send + 'static {
    fn start_kill(&mut self) -> std::io::Result<()>;
    fn try_wait(&mut self) -> std::io::Result<Option<()>>;
    fn wait_reap(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<()>> + Send + '_>>;
}

impl ReapableChild for tokio::process::Child {
    fn start_kill(&mut self) -> std::io::Result<()> {
        tokio::process::Child::start_kill(self)
    }

    fn try_wait(&mut self) -> std::io::Result<Option<()>> {
        tokio::process::Child::try_wait(self).map(|status| status.map(|_| ()))
    }

    fn wait_reap(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<()>> + Send + '_>> {
        Box::pin(async move { self.wait().await.map(|_| ()) })
    }
}

struct ReaperState<C> {
    max_slots: usize,
    children: Vec<C>,
    worker_running: bool,
}

struct WorkerRunGuard<C> {
    state: std::sync::Arc<std::sync::Mutex<ReaperState<C>>>,
    disarmed: bool,
}

impl<C> WorkerRunGuard<C> {
    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl<C> Drop for WorkerRunGuard<C> {
    fn drop(&mut self) {
        if !self.disarmed {
            let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
            state.worker_running = false;
        }
    }
}

struct BoundedGrepReaper<C = tokio::process::Child> {
    state: std::sync::Arc<std::sync::Mutex<ReaperState<C>>>,
}

static LOCAL_GREP_REAPER: std::sync::LazyLock<BoundedGrepReaper<tokio::process::Child>> =
    std::sync::LazyLock::new(|| BoundedGrepReaper::new(MAX_UNREAPED_LOCAL_RG));

fn try_reap_child<C: ReapableChild>(child: &mut C) -> bool {
    let _ = child.start_kill();
    match child.try_wait() {
        Ok(Some(())) => true,
        Ok(None) => false,
        Err(err) => {
            err.kind() == ErrorKind::InvalidInput || err.raw_os_error() == Some(libc::ECHILD)
        }
    }
}

impl<C: ReapableChild> BoundedGrepReaper<C> {
    fn new(max_slots: usize) -> Self {
        Self {
            state: std::sync::Arc::new(std::sync::Mutex::new(ReaperState {
                max_slots,
                children: Vec::new(),
                worker_running: false,
            })),
        }
    }

    fn has_capacity(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        if !state.worker_running && !state.children.is_empty() {
            state.children.retain_mut(|child| !try_reap_child(child));
            self.ensure_worker_locked(&mut state);
        }
        state.children.len() < state.max_slots
    }

    #[cfg(test)]
    fn pending_count(&self) -> usize {
        let state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        state.children.len()
    }

    fn track(&self, mut child: C) {
        if try_reap_child(&mut child) {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        state.children.push(child);
        self.ensure_worker_locked(&mut state);
    }

    fn ensure_worker_locked(&self, state: &mut ReaperState<C>) {
        if state.children.is_empty() || state.worker_running {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        state.worker_running = true;
        let shared = std::sync::Arc::clone(&self.state);
        handle.spawn(async move {
            let mut worker_guard = WorkerRunGuard {
                state: std::sync::Arc::clone(&shared),
                disarmed: false,
            };
            loop {
                tokio::time::sleep(REAPER_POLL_INTERVAL).await;
                let mut state = shared.lock().unwrap_or_else(|err| err.into_inner());
                state.children.retain_mut(|child| !try_reap_child(child));
                if state.children.is_empty() {
                    state.worker_running = false;
                    worker_guard.disarm();
                    break;
                }
            }
        });
    }
}

async fn stop_local_rg<C: ReapableChild>(
    mut child: C,
    timeout: Duration,
    reaper: &BoundedGrepReaper<C>,
) -> bool {
    let _ = child.start_kill();
    if matches!(
        tokio::time::timeout(timeout, child.wait_reap()).await,
        Ok(Ok(()))
    ) {
        return true;
    }
    reaper.track(child);
    false
}

struct LocalGrepChildGuard<'a, C: ReapableChild = tokio::process::Child> {
    child: Option<C>,
    reaper: &'a BoundedGrepReaper<C>,
}

impl<'a, C: ReapableChild> LocalGrepChildGuard<'a, C> {
    fn new(child: C, reaper: &'a BoundedGrepReaper<C>) -> Self {
        Self {
            child: Some(child),
            reaper,
        }
    }

    fn take(&mut self) -> Option<C> {
        self.child.take()
    }

    fn child_mut(&mut self) -> Option<&mut C> {
        self.child.as_mut()
    }
}

impl<C: ReapableChild> Drop for LocalGrepChildGuard<'_, C> {
    fn drop(&mut self) {
        if let Some(child) = self.child.take() {
            self.reaper.track(child);
        }
    }
}

#[derive(Clone, Copy)]
enum LocalGrepStopKind {
    Cancelled,
    TimedOut,
}

async fn stop_local_grep_and_readers(
    kind: LocalGrepStopKind,
    child_guard: &mut LocalGrepChildGuard<'_>,
    stdout_task: tokio::task::JoinHandle<CappedMatchRead>,
    stderr_task: tokio::task::JoinHandle<Vec<u8>>,
    reap_timeout: Duration,
    reaper: &BoundedGrepReaper<tokio::process::Child>,
) -> ToolRunResult {
    stdout_task.abort();
    stderr_task.abort();
    let reaped = if let Some(child) = child_guard.take() {
        stop_local_rg(child, reap_timeout, reaper).await
    } else {
        true
    };
    let _ = tokio::time::timeout(reap_timeout, async {
        let _ = tokio::join!(stdout_task, stderr_task);
    })
    .await;
    match (kind, reaped) {
        (LocalGrepStopKind::Cancelled, true) => {
            ToolRunResult::new(false, "grep cancelled", "cancelled")
        }
        (LocalGrepStopKind::Cancelled, false) => ToolRunResult::new(
            false,
            "grep cancelled; rg cleanup was not confirmed",
            "cancelled; cleanup unconfirmed",
        ),
        (LocalGrepStopKind::TimedOut, true) => grep_timeout_result(),
        (LocalGrepStopKind::TimedOut, false) => ToolRunResult::new(
            false,
            "grep timed out; rg cleanup was not confirmed",
            "timed out; cleanup unconfirmed",
        ),
    }
}

#[async_trait]
impl Tool for GrepTool {
    type Args = GrepArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "grep"
    }

    fn search_hint(&self) -> &'static str {
        "search grep ripgrep regex pattern text"
    }

    fn format_args_error(&self, raw_args: &serde_json::Value, err: &serde_json::Error) -> String {
        let msg = err.to_string();
        if let Some(obj) = raw_args.as_object() {
            let legacy: Vec<&str> = ["-B", "-A", "-C"]
                .into_iter()
                .filter(|key| obj.contains_key(*key))
                .collect();
            if !legacy.is_empty() {
                let joined = legacy.join(", ");
                return format!(
                    "{msg}; legacy context option(s) {joined} were removed — use `context` instead"
                );
            }
        }
        msg
    }

    fn description(&self) -> &'static str {
        "Search file contents with regular expressions (ripgrep).\n\n\
         - Full regex syntax, so escape literal special characters: `functionCall\\(`, or `interface\\{\\}` to find interface{} in Go.\n\
         - Pass pattern as a raw regex string — no surrounding quotes.\n\
         - Respects .gitignore unless you pass a broad glob parameter such as glob: \"*\".\n\
         - Only filter by 'type' or 'glob' when you are sure of the file type; import paths may not match source file types (.js vs .ts).\n\
         - Output is ripgrep-style: ':' marks match lines, '-' marks context lines, grouped by file. Output is capped at head_limit matching lines (default 200, max 2000; context lines are preserved) and 16KB (16384 bytes) total output; lines over 1000 characters are truncated."
    }

    fn classifier_input(&self, args: &Self::Args) -> String {
        self.classifier_projection(args).text
    }

    fn classifier_projection(&self, args: &Self::Args) -> ClassifierProjection {
        let pattern = crate::classifier_input::redact_and_bound(
            &args.pattern,
            crate::classifier_input::MAX_STRING_CHARS,
        );
        let mut truncated = pattern.truncated;
        let mut obj = serde_json::Map::new();
        obj.insert("pattern".into(), serde_json::Value::String(pattern.text));
        if let Some(raw_path) = args.path.as_deref() {
            let path = crate::classifier_input::redact_and_bound(
                raw_path,
                crate::classifier_input::MAX_STRING_CHARS,
            );
            truncated |= path.truncated;
            obj.insert("path".into(), serde_json::Value::String(path.text));
        }
        if let Some(raw_glob) = args.glob.as_deref() {
            let glob = crate::classifier_input::redact_and_bound(
                raw_glob,
                crate::classifier_input::MAX_STRING_CHARS,
            );
            truncated |= glob.truncated;
            obj.insert("glob".into(), serde_json::Value::String(glob.text));
        }
        ClassifierProjection {
            text: serde_json::Value::Object(obj).to_string(),
            truncated,
        }
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let root = match args.path.as_deref() {
            Some(path) => resolve_session_path(&ctx.cwd, ctx.home_dir.as_deref(), path),
            None => ctx.cwd.clone(),
        };
        if ctx
            .read_guard
            .as_ref()
            .is_some_and(|g| g.blocks_read(&root, &ctx.read_phase))
        {
            return permission_denied("");
        }
        let authority = ctx.file_backend().authority();
        if authority != "native" && authority != "local" {
            return grep_via_backend(ctx, &args, &root).await;
        }
        if ctx.cancel.is_cancelled() {
            return ToolRunResult::from_outcome(
                protocol::InvocationOutcome::Cancelled,
                "cancelled",
                "cancelled",
            );
        }
        if authority == "native" {
            if let Err(err) = ctx
                .file_backend()
                .resolve(&root, FileIntent::Read, &ctx.backend_operation())
                .await
            {
                let display_root =
                    format_session_display_path(&ctx.cwd, ctx.home_dir.as_deref(), &root);
                return match err.kind {
                    BackendErrorKind::Cancelled => ToolRunResult::from_outcome(
                        protocol::InvocationOutcome::Cancelled,
                        "cancelled",
                        "cancelled",
                    ),
                    BackendErrorKind::Denied => permission_denied(""),
                    BackendErrorKind::NotFound => ToolRunResult::new(
                        false,
                        format!("path not found: {display_root}"),
                        "path not found",
                    ),
                    _ => ToolRunResult::new(
                        false,
                        format!("Error calling tool: {}", err.message),
                        grep_error_summary(&err.message),
                    ),
                };
            }
        }
        run_local_grep_with_program(
            ctx,
            &args,
            &root,
            &rg_path(),
            tokio::time::sleep(GREP_TIMEOUT),
            LOCAL_RG_REAP_TIMEOUT,
            &LOCAL_GREP_REAPER,
        )
        .await
    }
}

async fn run_local_grep_with_program(
    ctx: &ToolContext,
    args: &GrepArgs,
    root: &Path,
    program: &Path,
    deadline: impl std::future::Future<Output = ()> + Send,
    reap_timeout: Duration,
    reaper: &BoundedGrepReaper<tokio::process::Child>,
) -> ToolRunResult {
    let display_root = format_session_display_path(&ctx.cwd, ctx.home_dir.as_deref(), root);
    let meta = match std::fs::symlink_metadata(root) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return ToolRunResult::new(
                false,
                format!("path not found: {display_root}"),
                "path not found",
            );
        }
        Err(err) => {
            return ToolRunResult::new(
                false,
                format!("Error calling tool: {err}"),
                grep_error_summary(&err.to_string()),
            );
        }
    };
    if meta.file_type().is_symlink() {
        return no_matches();
    }

    let head_limit = effective_head_limit(args);
    let context = args.context.unwrap_or(0);
    if meta.is_dir() {
        let anchor = ctx.anchored_open_root(root).or_else(|| {
            ctx.workspace.as_ref().and_then(|ws| {
                crate::rules::anchored_workspace_root(root, ws.roots()).map(Path::to_path_buf)
            })
        });
        if let Some(anchor) = anchor {
            if let Err(err) = crate::anchored::verify_dir_nofollow(&anchor, root) {
                if crate::anchored::is_nofollow_err(&err) {
                    return no_matches();
                }
                if err.kind() == ErrorKind::NotFound {
                    return ToolRunResult::new(
                        false,
                        format!("path not found: {display_root}"),
                        "path not found",
                    );
                }
                return ToolRunResult::new(
                    false,
                    format!("Error calling tool: {err}"),
                    grep_error_summary(&err.to_string()),
                );
            }
        }
    }
    let stdin_file = if meta.is_file() {
        match open_search_file(ctx, root) {
            Ok(file) => Some(file),
            Err(err) if is_nofollow_open_err(&err) => return no_matches(),
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return ToolRunResult::new(
                    false,
                    format!("path not found: {display_root}"),
                    "path not found",
                );
            }
            Err(err) => {
                return ToolRunResult::new(
                    false,
                    format!("Error calling tool: {err}"),
                    grep_error_summary(&err.to_string()),
                );
            }
        }
    } else {
        None
    };
    let stdin_label = stdin_file.as_ref().map(|_| display_root.clone());

    if !reaper.has_capacity() {
        return ToolRunResult::new(
            false,
            "grep unavailable: unconfirmed rg cleanup limit reached",
            "cleanup limit reached",
        );
    }

    let mut cmd = Command::new(program);
    cmd.current_dir(&ctx.cwd)
        .arg("--heading")
        .arg("--with-filename")
        .arg("--line-number")
        .arg("--color=never")
        .arg("--max-columns")
        .arg("1000")
        .arg("--max-columns-preview")
        .arg("--max-filesize")
        .arg("5M")
        .arg("-m")
        .arg(rg_max_count_arg(head_limit).to_string());
    if args.case_insensitive {
        cmd.arg("--ignore-case");
    }
    if let Some(glob) = args.glob.as_deref().filter(|g| !g.is_empty()) {
        cmd.arg("--glob").arg(glob);
    }
    if let Some(guard) = ctx.read_guard.as_ref() {
        for deny in guard.blocked_read_globs(&ctx.read_phase) {
            for deny in ripgrep_deny_globs(&deny, &ctx.cwd, root) {
                cmd.arg("--glob").arg(format!("!{deny}"));
            }
        }
    }
    if let Some(kind) = args.r#type.as_deref().filter(|t| !t.is_empty()) {
        cmd.arg("--type").arg(kind);
    }
    if args.multiline {
        cmd.arg("-U").arg("--multiline-dotall");
    }
    if context > 0 {
        cmd.arg("-C").arg(context.to_string());
    }
    cmd.arg("-e").arg(&args.pattern);
    cmd.arg("--");
    if let Some(file) = stdin_file {
        cmd.arg("-");
        cmd.stdin(Stdio::from(file));
    } else {
        cmd.arg(search_arg(&ctx.cwd, root));
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return ToolRunResult::new(false, "rg not found; install ripgrep", "rg not found");
        }
        Err(err) => {
            return ToolRunResult::new(
                false,
                format!("Error calling tool: {err}"),
                grep_error_summary(&err.to_string()),
            );
        }
    };

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let mut child_guard = LocalGrepChildGuard::new(child, reaper);
    let max_stdout_bytes = max_grep_stdout_bytes(head_limit, context);
    let (capped_tx, mut capped_rx) = tokio::sync::oneshot::channel::<()>();
    let stdout_task = tokio::spawn(async move {
        let read = if let Some(mut pipe) = stdout_pipe.take() {
            read_capped_matches(&mut pipe, max_stdout_bytes, head_limit, context).await
        } else {
            CappedMatchRead::default()
        };
        if read.stopped_early {
            let _ = capped_tx.send(());
        }
        read
    });
    let stderr_task = tokio::spawn(async move {
        if let Some(mut pipe) = stderr_pipe.take() {
            read_capped(&mut pipe, STDERR_BYTE_LIMIT, usize::MAX)
                .await
                .0
        } else {
            Vec::new()
        }
    });
    let stdout_abort = stdout_task.abort_handle();
    let stderr_abort = stderr_task.abort_handle();
    let _reader_guard = GrepReaderGuard(stdout_abort.clone(), stderr_abort.clone());

    tokio::pin!(deadline);
    let mut cap_signal_observed = false;
    let mut killed_by_cap = false;
    let status = loop {
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => {
                return stop_local_grep_and_readers(
                    LocalGrepStopKind::Cancelled,
                    &mut child_guard,
                    stdout_task,
                    stderr_task,
                    reap_timeout,
                    reaper,
                )
                .await;
            }
            _ = &mut deadline => {
                return stop_local_grep_and_readers(
                    LocalGrepStopKind::TimedOut,
                    &mut child_guard,
                    stdout_task,
                    stderr_task,
                    reap_timeout,
                    reaper,
                )
                .await;
            }
            signal = &mut capped_rx, if !cap_signal_observed => {
                cap_signal_observed = true;
                if let Some(child) = child_guard.child_mut() {
                    killed_by_cap = stop_for_capped_output(child, signal);
                }
            }
            status = child_guard.child_mut().expect("local grep child missing").wait() => break status,
        }
    };
    let _ = child_guard.take();

    let status = match status {
        Ok(status) => status,
        Err(err) => {
            stdout_abort.abort();
            stderr_abort.abort();
            let _ = tokio::time::timeout(reap_timeout, async {
                let _ = tokio::join!(stdout_task, stderr_task);
            })
            .await;
            return ToolRunResult::new(
                false,
                format!("Error calling tool: {err}"),
                grep_error_summary(&err.to_string()),
            );
        }
    };
    let (read, stderr) =
        match finish_grep_readers(stdout_task, stderr_task, &ctx.cancel, deadline.as_mut()).await {
            Ok(output) => output,
            Err(GrepReaderStop::Cancelled) => {
                return ToolRunResult::new(false, "grep cancelled", "cancelled")
            }
            Err(GrepReaderStop::TimedOut) => return grep_timeout_result(),
        };
    let CappedMatchRead {
        bytes: stdout,
        match_capped,
        byte_capped,
        stopped_early,
    } = read;
    let read_capped = stopped_early || match_capped || byte_capped;
    let pipe_exit = capped_pipe_exit(&status, stopped_early, &stdout, &stderr);
    let mut stdout = String::from_utf8_lossy(&stdout).into_owned();
    if let Some(label) = stdin_label.as_deref() {
        stdout = relabel_stdin(&stdout, label);
    } else {
        stdout = redact_grep_heading_paths(&stdout, &ctx.cwd, ctx.home_dir.as_deref());
    }
    let stderr = String::from_utf8_lossy(&stderr);
    let code = status.code().unwrap_or(-1);
    if (code == 1 && stdout.is_empty())
        || (code == 2
            && stdout.is_empty()
            && !read_capped
            && stderr.contains("No files were searched"))
    {
        return no_matches();
    }
    if code == 2 {
        let scrubbed_stderr = scrub_home_dir_text(stderr.trim(), ctx.home_dir.as_deref());
        let short = crate::compact_failure_reason(&scrubbed_stderr);
        let summary = if short.is_empty() {
            "rg error".to_string()
        } else {
            short
        };
        return ToolRunResult::new(
            false,
            format!("Error calling tool: {scrubbed_stderr} (exit 2)"),
            summary,
        );
    }
    let stopped_for_limit = read_capped
        && (exited_on_signal(&status, libc::SIGPIPE)
            || (killed_by_cap && exited_on_signal(&status, libc::SIGKILL)));
    if code != 0 && !stopped_for_limit && !pipe_exit {
        return ToolRunResult::new(
            false,
            format!("Error calling tool: unknown error (exit {code})"),
            format!("exit {code}"),
        );
    }

    let (prompt_text, match_count, truncated) =
        format_content_output(&stdout, head_limit, context, match_capped, byte_capped);
    let summary = if truncated {
        format!("{match_count} matches (truncated)")
    } else {
        format!("{match_count} matches")
    };
    let redacted_scope = args.path.as_deref().map(|_| display_root.clone());
    let scope = redacted_scope
        .as_deref()
        .or(args.glob.as_deref())
        .unwrap_or(".");
    ToolRunResult::new(true, prompt_text, summary).with_display(ToolDisplayData::Search(
        SearchDisplay {
            pattern: clamp_display_text(&args.pattern, MAX_DISPLAY_BYTES),
            scope: clamp_display_text(scope, MAX_DISPLAY_BYTES),
            groups: parse_search_groups(
                &stdout,
                head_limit,
                context,
                &args.pattern,
                args.case_insensitive,
                args.multiline,
            ),
            truncated,
        },
    ))
}

fn no_matches() -> ToolRunResult {
    ToolRunResult::new(true, "No matches found", "0 matches")
}

async fn grep_via_backend(ctx: &ToolContext, args: &GrepArgs, root: &Path) -> ToolRunResult {
    match remote_grep(ctx, args, root).await {
        Ok(result) => result,
        Err(RemoteGrepError::Cancelled) => ToolRunResult::new(false, "grep cancelled", "cancelled"),
        Err(RemoteGrepError::Timeout) => ToolRunResult::new(
            false,
            format!(
                "remote grep timed out after {} seconds",
                GREP_TIMEOUT.as_secs()
            ),
            "timed out",
        ),
        Err(RemoteGrepError::Failure(message) | RemoteGrepError::Backend(_, message)) => {
            let summary = grep_error_summary(&message);
            ToolRunResult::new(false, format!("Error calling tool: {message}"), summary)
        }
    }
}

#[derive(Debug)]
enum RemoteGrepError {
    Cancelled,
    Timeout,
    Failure(String),
    Backend(crate::BackendErrorKind, String),
}

impl RemoteGrepError {
    fn failure(message: impl Into<String>) -> Self {
        Self::Failure(message.into())
    }
}

async fn remote_read(
    ctx: &ToolContext,
    path: &Path,
    deadline: tokio::time::Instant,
) -> Result<TextSnapshot, RemoteGrepError> {
    tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => Err(RemoteGrepError::Cancelled),
        _ = tokio::time::sleep_until(deadline) => Err(RemoteGrepError::Timeout),
        result = ctx.read_text_snapshot(path) => result.map_err(|error| {
            if error.kind() == crate::BackendErrorKind::Cancelled {
                RemoteGrepError::Cancelled
            } else {
                RemoteGrepError::Backend(error.kind(), error.user_message())
            }
        }),
    }
}

async fn remote_list(
    ctx: &ToolContext,
    path: &Path,
    deadline: tokio::time::Instant,
) -> Result<Vec<crate::DirectoryEntry>, RemoteGrepError> {
    tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => Err(RemoteGrepError::Cancelled),
        _ = tokio::time::sleep_until(deadline) => Err(RemoteGrepError::Timeout),
        result = ctx.list_backend_dir(path) => result.map_err(|error| {
            if error.kind() == crate::BackendErrorKind::Cancelled {
                RemoteGrepError::Cancelled
            } else {
                RemoteGrepError::Backend(error.kind(), error.user_message())
            }
        }),
    }
}

/// Run the same rg flags used by the local path, with the remote file on stdin.
/// Pipe futures are not detached; cancellation or the shared deadline kills and
/// waits for this child before returning.
async fn remote_rg_file(
    ctx: &ToolContext,
    args: &GrepArgs,
    contents: &str,
    max_matches: usize,
    deadline: tokio::time::Instant,
) -> Result<Option<(String, bool, bool)>, RemoteGrepError> {
    use tokio::io::AsyncWriteExt;

    if ctx.cancel.is_cancelled() {
        return Err(RemoteGrepError::Cancelled);
    }
    if tokio::time::Instant::now() >= deadline {
        return Err(RemoteGrepError::Timeout);
    }
    let context = args.context.unwrap_or(0);
    let mut cmd = Command::new(rg_path());
    cmd.arg("--heading")
        .arg("--with-filename")
        .arg("--line-number")
        .arg("--color=never")
        .arg("--max-columns")
        .arg("1000")
        .arg("--max-columns-preview")
        .arg("--max-filesize")
        .arg("5M")
        .arg("-m")
        .arg(rg_max_count_arg(max_matches).to_string());
    if args.case_insensitive {
        cmd.arg("--ignore-case");
    }
    if let Some(glob) = args.glob.as_deref().filter(|glob| !glob.is_empty()) {
        cmd.arg("--glob").arg(glob);
    }
    if let Some(kind) = args.r#type.as_deref().filter(|kind| !kind.is_empty()) {
        cmd.arg("--type").arg(kind);
    }
    if args.multiline {
        cmd.arg("-U").arg("--multiline-dotall");
    }
    if context > 0 {
        cmd.arg("-C").arg(context.to_string());
    }
    cmd.arg("-e")
        .arg(&args.pattern)
        .arg("--")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|error| {
        if error.kind() == ErrorKind::NotFound {
            RemoteGrepError::failure("rg not found; install ripgrep")
        } else {
            RemoteGrepError::failure(error.to_string())
        }
    })?;
    let mut stdin = child.stdin.take().expect("piped rg stdin");
    let mut stdout = child.stdout.take().expect("piped rg stdout");
    let mut stderr = child.stderr.take().expect("piped rg stderr");
    let max_stdout_bytes = max_grep_stdout_bytes(max_matches, context);
    let mut io = Box::pin(async move {
        let write = async {
            let result = stdin.write_all(contents.as_bytes()).await;
            drop(stdin);
            result
        };
        let output = async {
            let result =
                read_capped_matches(&mut stdout, max_stdout_bytes, max_matches, context).await;
            drop(stdout);
            result
        };
        let errors = async {
            let result = read_capped(&mut stderr, STDERR_BYTE_LIMIT, usize::MAX).await;
            drop(stderr);
            result
        };
        tokio::join!(write, output, errors)
    });
    let (
        written,
        CappedMatchRead {
            bytes: output,
            match_capped,
            byte_capped,
            stopped_early,
        },
        (errors, _),
    ) = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => {
            drop(io);
            if !stop_remote_rg(&mut child).await {
                return Err(RemoteGrepError::failure("grep cancelled; rg cleanup was not confirmed"));
            }
            return Err(RemoteGrepError::Cancelled);
        }
        _ = tokio::time::sleep_until(deadline) => {
            drop(io);
            if !stop_remote_rg(&mut child).await {
                return Err(RemoteGrepError::failure("grep timed out; rg cleanup was not confirmed"));
            }
            return Err(RemoteGrepError::Timeout);
        }
        result = &mut io => result,
    };
    drop(io);
    let status = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => {
            if !stop_remote_rg(&mut child).await {
                return Err(RemoteGrepError::failure("grep cancelled; rg cleanup was not confirmed"));
            }
            return Err(RemoteGrepError::Cancelled);
        }
        _ = tokio::time::sleep_until(deadline) => {
            if !stop_remote_rg(&mut child).await {
                return Err(RemoteGrepError::failure("grep timed out; rg cleanup was not confirmed"));
            }
            return Err(RemoteGrepError::Timeout);
        }
        result = child.wait() => result.map_err(|error| RemoteGrepError::failure(error.to_string()))?,
    };
    let capped = stopped_early || match_capped || byte_capped;
    let code = status.code().unwrap_or(-1);
    if let Err(error) = written {
        // rg may stop reading stdin after reaching -m or when it detects binary data.
        if error.kind() != ErrorKind::BrokenPipe || (!capped && code != 0 && code != 1) {
            return Err(RemoteGrepError::failure(
                "failed to send file contents to rg",
            ));
        }
    }
    if code == 1 && output.is_empty() {
        return Ok(None);
    }
    let stopped_for_limit = capped && exited_on_signal(&status, libc::SIGPIPE);
    if code != 0
        && !stopped_for_limit
        && !capped_pipe_exit(&status, stopped_early, &output, &errors)
    {
        let error = String::from_utf8_lossy(&errors);
        return Err(RemoteGrepError::failure(format!(
            "{} (exit {code})",
            error.trim()
        )));
    }
    Ok(Some((
        String::from_utf8_lossy(&output).into_owned(),
        match_capped,
        byte_capped,
    )))
}

async fn stop_remote_rg(child: &mut tokio::process::Child) -> bool {
    let _ = child.start_kill();
    matches!(
        tokio::time::timeout(Duration::from_secs(2), child.wait()).await,
        Ok(Ok(_))
    )
}

/// Each directory owns only its own compiled rules; siblings and descendants
/// share ancestor frames instead of repeatedly cloning their matchers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RemoteIgnoreKind {
    GitExclude,
    GitIgnore,
    DotIgnore,
    RgIgnore,
}

struct RemoteIgnoreFrame {
    parent: Option<std::sync::Arc<RemoteIgnoreFrame>>,
    rules: Vec<(RemoteIgnoreKind, ignore::gitignore::Gitignore)>,
}

fn remote_path_ignored(
    rules: &Option<std::sync::Arc<RemoteIgnoreFrame>>,
    path: &Path,
    is_directory: bool,
) -> bool {
    for kind in [
        RemoteIgnoreKind::RgIgnore,
        RemoteIgnoreKind::DotIgnore,
        RemoteIgnoreKind::GitIgnore,
        RemoteIgnoreKind::GitExclude,
    ] {
        let mut frame = rules.as_deref();
        while let Some(current) = frame {
            for (_, rule) in current
                .rules
                .iter()
                .rev()
                .filter(|(rule_kind, _)| *rule_kind == kind)
            {
                let matched = rule.matched(path, is_directory);
                if matched.is_ignore() {
                    return true;
                }
                if matched.is_whitelist() {
                    return false;
                }
            }
            frame = current.parent.as_deref();
        }
    }
    false
}

fn charge_remote_entry_paths(
    directory: &Path,
    entries: &[crate::DirectoryEntry],
    total: &mut usize,
) -> Result<(), RemoteGrepError> {
    for entry in entries {
        let entry_len = entry.path.as_os_str().len();
        let path_len = if entry.path.is_absolute() {
            entry_len
        } else {
            directory
                .as_os_str()
                .len()
                .saturating_add(1)
                .saturating_add(entry_len)
        };
        *total = total
            .checked_add(path_len)
            .filter(|total| *total <= MAX_BACKEND_PATH_BYTES)
            .ok_or_else(|| RemoteGrepError::failure("remote search path byte limit exceeded"))?;
    }
    Ok(())
}

fn validate_remote_directory_entries(
    directory: &Path,
    entries: &[crate::DirectoryEntry],
) -> Result<(), RemoteGrepError> {
    let mut seen = HashSet::new();
    for entry in entries {
        let path = if entry.path.is_absolute() {
            entry.path.clone()
        } else {
            directory.join(&entry.path)
        };
        let normalized = protocol::workspace::normalize_lexically(&path);
        if path.as_os_str() != normalized.as_os_str()
            || normalized.parent() != Some(directory)
            || !seen.insert(normalized)
        {
            return Err(RemoteGrepError::failure(
                "remote search returned an invalid or repeated directory entry",
            ));
        }
    }
    Ok(())
}

async fn remote_directory_rules(
    ctx: &ToolContext,
    directory: &Path,
    entries: &[crate::DirectoryEntry],
    inherited_git: bool,
    inherited_rules: &Option<std::sync::Arc<RemoteIgnoreFrame>>,
    deadline: tokio::time::Instant,
    total_ignore_bytes: &mut usize,
) -> Result<(bool, Option<std::sync::Arc<RemoteIgnoreFrame>>), RemoteGrepError> {
    use ignore::gitignore::GitignoreBuilder;
    use std::sync::Arc;

    validate_remote_directory_entries(directory, entries)?;
    let git_entry = entries
        .iter()
        .find(|entry| entry.path.file_name().is_some_and(|name| name == ".git"));
    let git = inherited_git || git_entry.is_some();
    let mut current_rules = Vec::new();
    let mut sources: Vec<(PathBuf, bool, RemoteIgnoreKind)> = Vec::new();
    if !inherited_git && git_entry.is_some_and(|entry| entry.kind == DirectoryEntryKind::Directory)
    {
        sources.push((
            directory.join(".git/info/exclude"),
            true,
            RemoteIgnoreKind::GitExclude,
        ));
    }
    for (filename, kind) in [
        (".gitignore", RemoteIgnoreKind::GitIgnore),
        (".ignore", RemoteIgnoreKind::DotIgnore),
        (".rgignore", RemoteIgnoreKind::RgIgnore),
    ] {
        if filename == ".gitignore" && !git {
            continue;
        }
        if let Some(entry) = entries.iter().find(|entry| {
            entry.kind == DirectoryEntryKind::File
                && entry.path.file_name().is_some_and(|name| name == filename)
        }) {
            let path = if entry.path.is_absolute() {
                entry.path.clone()
            } else {
                directory.join(&entry.path)
            };
            if path.parent() != Some(directory)
                || path.as_os_str() != protocol::workspace::normalize_lexically(&path).as_os_str()
            {
                return Err(RemoteGrepError::failure(
                    "remote search returned an invalid ignore path",
                ));
            }
            sources.push((path, false, kind));
        }
    }
    for (ignore_path, optional, kind) in sources {
        let text = match remote_read(ctx, &ignore_path, deadline).await {
            Ok(TextSnapshot::Present { text, .. }) => text,
            Ok(TextSnapshot::Missing) if optional => continue,
            Err(RemoteGrepError::Backend(crate::BackendErrorKind::NotFound, _)) if optional => {
                continue
            }
            Ok(TextSnapshot::Missing) => {
                return Err(RemoteGrepError::failure("remote ignore file disappeared"))
            }
            Err(error) => return Err(error),
        };
        *total_ignore_bytes = total_ignore_bytes
            .checked_add(text.len())
            .filter(|total| *total <= MAX_BACKEND_IGNORE_BYTES)
            .ok_or_else(|| {
                RemoteGrepError::failure("remote search ignore-file byte limit exceeded")
            })?;
        let mut builder = GitignoreBuilder::new(directory);
        for line in text.lines() {
            builder
                .add_line(Some(ignore_path.clone()), line)
                .map_err(|_| RemoteGrepError::failure("invalid remote ignore rule"))?;
        }
        current_rules.push((
            kind,
            builder
                .build()
                .map_err(|_| RemoteGrepError::failure("invalid remote ignore file"))?,
        ));
    }
    let rules = if current_rules.is_empty() {
        inherited_rules.clone()
    } else {
        Some(Arc::new(RemoteIgnoreFrame {
            parent: inherited_rules.clone(),
            rules: current_rules,
        }))
    };
    Ok((git, rules))
}

async fn remote_grep(
    ctx: &ToolContext,
    args: &GrepArgs,
    root: &Path,
) -> Result<ToolRunResult, RemoteGrepError> {
    use ignore::overrides::OverrideBuilder;
    use ignore::types::TypesBuilder;
    use std::sync::Arc;

    let deadline = tokio::time::Instant::now() + GREP_TIMEOUT;
    let root = protocol::workspace::normalize_lexically(root);
    let authorized_root = if let Some(workspace) = &ctx.workspace {
        Some(
            workspace
                .roots()
                .iter()
                .filter(|candidate| root.starts_with(candidate))
                .min_by_key(|candidate| candidate.components().count())
                .cloned()
                .ok_or_else(|| {
                    RemoteGrepError::failure("search path is outside authorized workspace")
                })?,
        )
    } else {
        None
    };
    let head_limit = effective_head_limit(args);
    let context = args.context.unwrap_or(0);
    let mut overrides = OverrideBuilder::new(&ctx.cwd);
    if let Some(glob) = args.glob.as_deref().filter(|glob| !glob.is_empty()) {
        overrides
            .add(glob)
            .map_err(|error| RemoteGrepError::failure(error.to_string()))?;
    }
    let overrides = overrides
        .build()
        .map_err(|error| RemoteGrepError::failure(error.to_string()))?;
    let mut types = TypesBuilder::new();
    types.add_defaults();
    if let Some(kind) = args.r#type.as_deref().filter(|kind| !kind.is_empty()) {
        types.select(kind);
    }
    let types = types
        .build()
        .map_err(|error| RemoteGrepError::failure(error.to_string()))?;
    // The real rg validates regex syntax even when the remote directory is empty.
    // With -m 0, rg deliberately does not compile the pattern.
    let _ = remote_rg_file(ctx, args, "", head_limit, deadline).await?;
    if head_limit == 0 {
        match remote_read(ctx, &root, deadline).await {
            Ok(TextSnapshot::Present { .. }) => {}
            Ok(TextSnapshot::Missing)
            | Err(RemoteGrepError::Backend(
                crate::BackendErrorKind::NotFound
                | crate::BackendErrorKind::Unsupported
                | crate::BackendErrorKind::Io,
                _,
            )) => {
                remote_list(ctx, &root, deadline).await?;
            }
            Err(other) => return Err(other),
        }
        return Ok(no_matches());
    }

    enum Work {
        Directory {
            path: PathBuf,
            depth: usize,
            git: bool,
            rules: Option<Arc<RemoteIgnoreFrame>>,
        },
        File {
            path: PathBuf,
            initial: Option<String>,
        },
    }
    let mut pending = Vec::new();
    let mut total_entries = 0usize;
    let mut total_path_bytes = 0usize;
    let mut total_input_bytes = 0usize;
    let mut total_ignore_bytes = 0usize;
    match remote_read(ctx, &root, deadline).await {
        Ok(TextSnapshot::Present { text, .. }) => pending.push(Work::File {
            path: root.clone(),
            initial: Some(text),
        }),
        root_result => {
            match root_result {
                Ok(TextSnapshot::Missing)
                | Err(RemoteGrepError::Backend(
                    crate::BackendErrorKind::NotFound
                    | crate::BackendErrorKind::Unsupported
                    | crate::BackendErrorKind::Io,
                    _,
                )) => {}
                Err(other) => return Err(other),
                Ok(TextSnapshot::Present { .. }) => unreachable!(),
            }
            let mut inherited_git = false;
            let mut inherited_rules = None;
            let cwd = protocol::workspace::normalize_lexically(&ctx.cwd);
            let anchor = authorized_root.unwrap_or(cwd);
            if root.starts_with(&anchor) {
                let mut ancestor = anchor;
                while ancestor != root {
                    let entries = remote_list(ctx, &ancestor, deadline).await?;
                    total_entries = total_entries
                        .checked_add(entries.len())
                        .filter(|total| *total <= MAX_BACKEND_SEARCH_ENTRIES)
                        .ok_or_else(|| {
                            RemoteGrepError::failure("remote search directory entry limit exceeded")
                        })?;
                    charge_remote_entry_paths(&ancestor, &entries, &mut total_path_bytes)?;
                    (inherited_git, inherited_rules) = remote_directory_rules(
                        ctx,
                        &ancestor,
                        &entries,
                        inherited_git,
                        &inherited_rules,
                        deadline,
                        &mut total_ignore_bytes,
                    )
                    .await?;
                    let next = root
                        .strip_prefix(&ancestor)
                        .ok()
                        .and_then(|relative| relative.components().next())
                        .ok_or_else(|| RemoteGrepError::failure("invalid remote search root"))?;
                    ancestor.push(next.as_os_str());
                }
            }
            pending.push(Work::Directory {
                path: root.clone(),
                depth: 0,
                git: inherited_git,
                rules: inherited_rules,
            });
        }
    }
    let mut seen = HashSet::from([root.clone()]);
    let mut output = String::new();
    let mut total_matches = 0usize;
    let mut match_truncated = false;
    let mut byte_truncated = false;
    let max_output_bytes = max_grep_stdout_bytes(head_limit, context);

    while let Some(work) = pending.pop() {
        let probing = total_matches >= head_limit;
        match work {
            Work::Directory {
                path: directory,
                depth,
                git,
                rules,
            } => {
                if depth > MAX_BACKEND_SEARCH_DEPTH {
                    if probing {
                        match_truncated = true;
                        break;
                    }
                    return Err(RemoteGrepError::failure(
                        "remote search directory depth limit exceeded",
                    ));
                }
                let entries = match remote_list(ctx, &directory, deadline).await {
                    Ok(entries) => entries,
                    Err(RemoteGrepError::Cancelled) => return Err(RemoteGrepError::Cancelled),
                    Err(_) if probing => {
                        match_truncated = true;
                        break;
                    }
                    Err(err) => return Err(err),
                };
                let Some(updated_entries) = total_entries
                    .checked_add(entries.len())
                    .filter(|total| *total <= MAX_BACKEND_SEARCH_ENTRIES)
                else {
                    if probing {
                        match_truncated = true;
                        break;
                    }
                    return Err(RemoteGrepError::failure(
                        "remote search directory entry limit exceeded",
                    ));
                };
                total_entries = updated_entries;
                if let Err(err) =
                    charge_remote_entry_paths(&directory, &entries, &mut total_path_bytes)
                {
                    if probing {
                        match_truncated = true;
                        break;
                    }
                    return Err(err);
                }
                let (git, current_rules) = match remote_directory_rules(
                    ctx,
                    &directory,
                    &entries,
                    git,
                    &rules,
                    deadline,
                    &mut total_ignore_bytes,
                )
                .await
                {
                    Ok(rules) => rules,
                    Err(RemoteGrepError::Cancelled) => return Err(RemoteGrepError::Cancelled),
                    Err(_) if probing => {
                        match_truncated = true;
                        break;
                    }
                    Err(err) => return Err(err),
                };
                for entry in entries.into_iter().rev() {
                    let child = if entry.path.is_absolute() {
                        entry.path
                    } else {
                        directory.join(entry.path)
                    };
                    let normalized = protocol::workspace::normalize_lexically(&child);
                    if child.as_os_str() != normalized.as_os_str()
                        || normalized.parent() != Some(directory.as_path())
                        || !seen.insert(normalized.clone())
                    {
                        if probing {
                            match_truncated = true;
                            break;
                        }
                        return Err(RemoteGrepError::failure(
                            "remote search returned an invalid or repeated directory entry",
                        ));
                    }
                    if ctx
                        .read_guard
                        .as_ref()
                        .is_some_and(|guard| guard.blocks_read(&normalized, &ctx.read_phase))
                    {
                        continue;
                    }
                    let is_directory = entry.kind == DirectoryEntryKind::Directory;
                    let override_match = overrides.matched(&normalized, is_directory);
                    if override_match.is_ignore() {
                        continue;
                    }
                    if !override_match.is_whitelist() {
                        if normalized
                            .file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| name.starts_with('.'))
                        {
                            continue;
                        }
                        if remote_path_ignored(&current_rules, &normalized, is_directory) {
                            continue;
                        }
                    }
                    match entry.kind {
                        DirectoryEntryKind::Directory => pending.push(Work::Directory {
                            path: normalized,
                            depth: depth + 1,
                            git,
                            rules: current_rules.clone(),
                        }),
                        DirectoryEntryKind::File
                            if override_match.is_whitelist()
                                || !types.matched(&normalized, false).is_ignore() =>
                        {
                            pending.push(Work::File {
                                path: normalized,
                                initial: None,
                            });
                        }
                        DirectoryEntryKind::File | DirectoryEntryKind::Symlink => {}
                    }
                }
                if match_truncated {
                    break;
                }
            }
            Work::File { path, initial } => {
                let explicit_root = initial.is_some();
                let text = match initial {
                    Some(text) => text,
                    None => match remote_read(ctx, &path, deadline).await {
                        Ok(TextSnapshot::Present { text, .. }) => text,
                        Ok(TextSnapshot::Missing) => {
                            if probing {
                                match_truncated = true;
                                break;
                            }
                            let display_missing = crate::paths::format_session_display_path_lexical(
                                &ctx.cwd,
                                ctx.home_dir.as_deref(),
                                &path,
                            );
                            return Err(RemoteGrepError::failure(format!(
                                "failed to read {display_missing}: file not found"
                            )));
                        }
                        Err(RemoteGrepError::Cancelled) => return Err(RemoteGrepError::Cancelled),
                        Err(err) => {
                            if probing {
                                match_truncated = true;
                                break;
                            }
                            return Err(err);
                        }
                    },
                };
                let Some(updated_input_bytes) = total_input_bytes
                    .checked_add(text.len())
                    .filter(|total| *total <= MAX_BACKEND_INPUT_BYTES)
                else {
                    if probing {
                        match_truncated = true;
                        break;
                    }
                    return Err(RemoteGrepError::failure(
                        "remote search input byte limit exceeded",
                    ));
                };
                total_input_bytes = updated_input_bytes;
                if !explicit_root
                    && (text.len() > MAX_BACKEND_FILE_BYTES || text.as_bytes().contains(&0))
                {
                    continue;
                }
                if total_matches >= head_limit {
                    let found_probe = match remote_rg_file(ctx, args, &text, 1, deadline).await {
                        Ok(Some(res)) => res,
                        Ok(None) => continue,
                        Err(RemoteGrepError::Cancelled) => return Err(RemoteGrepError::Cancelled),
                        Err(_) => {
                            match_truncated = true;
                            break;
                        }
                    };
                    let (found, file_match_capped, file_byte_capped) = found_probe;
                    if file_match_capped || file_byte_capped || found.lines().any(is_match_line) {
                        match_truncated = true;
                        break;
                    }
                    continue;
                }
                let remaining_matches = head_limit - total_matches;
                let Some((found, file_match_capped, file_byte_capped)) =
                    remote_rg_file(ctx, args, &text, remaining_matches, deadline).await?
                else {
                    continue;
                };
                let file_matches = found.lines().filter(|line| is_match_line(line)).count();
                let label = if explicit_root {
                    crate::paths::format_session_display_path_lexical(
                        &ctx.cwd,
                        ctx.home_dir.as_deref(),
                        &root,
                    )
                } else {
                    let relative = path
                        .strip_prefix(&root)
                        .map_err(|_| RemoteGrepError::failure("remote search path left root"))?;
                    let base = crate::paths::format_session_display_path_lexical(
                        &ctx.cwd,
                        ctx.home_dir.as_deref(),
                        &root,
                    );
                    PathBuf::from(base)
                        .join(relative)
                        .to_string_lossy()
                        .into_owned()
                };
                let found = relabel_stdin(&found, &label);
                if !output.is_empty() && !found.is_empty() {
                    output.push_str("\n\n");
                }
                output.push_str(&found);
                total_matches = total_matches.saturating_add(file_matches);
                if file_match_capped || total_matches > head_limit {
                    match_truncated = true;
                    break;
                }
                if file_byte_capped || output.len() > max_output_bytes {
                    if output.len() > max_output_bytes {
                        let end = crate::paths::floor_char_boundary(&output, max_output_bytes);
                        output.truncate(end);
                    }
                    byte_truncated = true;
                    break;
                }
            }
        }
    }
    if output.is_empty() {
        return Ok(no_matches());
    }
    let (prompt_text, match_count, truncated) = format_content_output(
        &output,
        head_limit,
        context,
        match_truncated,
        byte_truncated,
    );
    let summary = if truncated {
        format!("{match_count} matches (truncated)")
    } else {
        format!("{match_count} matches")
    };
    let redacted_scope = args.path.as_deref().map(|_| {
        crate::paths::format_session_display_path_lexical(&ctx.cwd, ctx.home_dir.as_deref(), &root)
    });
    let scope = redacted_scope
        .as_deref()
        .or(args.glob.as_deref())
        .unwrap_or(".");
    Ok(
        ToolRunResult::new(true, prompt_text, summary).with_display(ToolDisplayData::Search(
            SearchDisplay {
                pattern: clamp_display_text(&args.pattern, MAX_DISPLAY_BYTES),
                scope: clamp_display_text(scope, MAX_DISPLAY_BYTES),
                groups: parse_search_groups(
                    &output,
                    head_limit,
                    context,
                    &args.pattern,
                    args.case_insensitive,
                    args.multiline,
                ),
                truncated,
            },
        )),
    )
}

fn is_nofollow_open_err(err: &std::io::Error) -> bool {
    err.raw_os_error() == Some(libc::ELOOP)
}

fn open_search_file(ctx: &ToolContext, path: &Path) -> std::io::Result<std::fs::File> {
    if ctx.read_guard.is_some() || ctx.write_guard.is_some() {
        return ctx.open_guarded(path);
    }
    match crate::anchored::open_leaf_nofollow(path) {
        Err(err) if err.kind() == ErrorKind::Unsupported => std::fs::File::open(path),
        other => other,
    }
}

async fn read_capped_matches<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
    match_limit: usize,
    context: usize,
) -> CappedMatchRead {
    let mut buf = Vec::new();
    let mut probe_line = Vec::new();
    let mut probe_bytes = 0usize;
    let mut tmp = [0u8; 8192];
    let mut scan_pos = 0usize;
    let mut kept_end_pos = 0usize;
    let mut matches_seen = 0usize;
    let mut trailing_end_line: Option<usize> = None;
    let mut trailing_closed = false;
    let mut saw_extra_match = false;
    loop {
        let n = match reader.read(&mut tmp).await {
            Ok(0) | Err(_) => {
                if trailing_closed {
                    buf.truncate(kept_end_pos);
                }
                return CappedMatchRead {
                    bytes: buf,
                    match_capped: saw_extra_match,
                    byte_capped: false,
                    stopped_early: false,
                };
            }
            Ok(n) => n,
        };
        if trailing_closed {
            probe_bytes = probe_bytes.saturating_add(n);
            for &b in &tmp[..n] {
                if b == b'\n' {
                    let raw_line = String::from_utf8_lossy(&probe_line);
                    let line = raw_line.strip_suffix('\r').unwrap_or(raw_line.as_ref());
                    if let Some((_, ':', _)) = numbered_line_info(line) {
                        return CappedMatchRead {
                            bytes: buf,
                            match_capped: true,
                            byte_capped: false,
                            stopped_early: true,
                        };
                    }
                    probe_line.clear();
                } else if probe_line.len() < 4096 {
                    probe_line.push(b);
                }
            }
            if probe_bytes >= max_bytes {
                return CappedMatchRead {
                    bytes: buf,
                    match_capped: saw_extra_match,
                    byte_capped: false,
                    stopped_early: true,
                };
            }
            continue;
        }
        buf.extend_from_slice(&tmp[..n]);
        while let Some(rel_nl) = buf[scan_pos..].iter().position(|&b| b == b'\n') {
            let line_end = scan_pos + rel_nl;
            let raw_line = String::from_utf8_lossy(&buf[scan_pos..line_end]);
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line.as_ref());
            if matches_seen < match_limit {
                kept_end_pos = line_end + 1;
                if let Some((line_no, ':', _)) = numbered_line_info(line) {
                    matches_seen += 1;
                    if matches_seen == match_limit {
                        trailing_end_line = Some(line_no.saturating_add(context));
                    }
                }
            } else if line.is_empty() || line == "--" {
                trailing_end_line = None;
                trailing_closed = true;
                scan_pos = line_end + 1;
                break;
            } else if let Some((line_no, sep, _)) = numbered_line_info(line) {
                if sep == ':' {
                    if let Some(end) = trailing_end_line {
                        if line_no < end {
                            saw_extra_match = true;
                            kept_end_pos = line_end + 1;
                        } else {
                            if line_no == end {
                                kept_end_pos = line_end + 1;
                            }
                            buf.truncate(kept_end_pos);
                            return CappedMatchRead {
                                bytes: buf,
                                match_capped: true,
                                byte_capped: false,
                                stopped_early: true,
                            };
                        }
                    } else {
                        buf.truncate(kept_end_pos);
                        return CappedMatchRead {
                            bytes: buf,
                            match_capped: true,
                            byte_capped: false,
                            stopped_early: true,
                        };
                    }
                } else if trailing_end_line.is_some_and(|end| line_no <= end) {
                    kept_end_pos = line_end + 1;
                } else {
                    trailing_end_line = None;
                    trailing_closed = true;
                    scan_pos = line_end + 1;
                    break;
                }
            } else {
                trailing_end_line = None;
                trailing_closed = true;
                scan_pos = line_end + 1;
                break;
            }
            scan_pos = line_end + 1;
        }
        if trailing_closed {
            let tail_slice = &buf[scan_pos..];
            probe_bytes = probe_bytes.saturating_add(tail_slice.len());
            for raw_segment in tail_slice.split_inclusive(|&b| b == b'\n') {
                if raw_segment.ends_with(b"\n") {
                    let line_bytes = &raw_segment[..raw_segment.len() - 1];
                    let raw_line = String::from_utf8_lossy(line_bytes);
                    let line = raw_line.strip_suffix('\r').unwrap_or(raw_line.as_ref());
                    if let Some((_, ':', _)) = numbered_line_info(line) {
                        buf.truncate(kept_end_pos);
                        return CappedMatchRead {
                            bytes: buf,
                            match_capped: true,
                            byte_capped: false,
                            stopped_early: true,
                        };
                    }
                } else {
                    let take = raw_segment.len().min(4096);
                    probe_line.extend_from_slice(&raw_segment[..take]);
                }
            }
            buf.truncate(kept_end_pos);
            if probe_bytes >= max_bytes {
                return CappedMatchRead {
                    bytes: buf,
                    match_capped: saw_extra_match,
                    byte_capped: false,
                    stopped_early: true,
                };
            }
            continue;
        }
        if buf.len() >= max_bytes {
            let mut end = max_bytes.min(buf.len());
            if end < buf.len() {
                while end > 0 && (buf[end] & 0b1100_0000) == 0b1000_0000 {
                    end -= 1;
                }
            }
            buf.truncate(end);
            return CappedMatchRead {
                bytes: buf,
                match_capped: saw_extra_match,
                byte_capped: true,
                stopped_early: true,
            };
        }
    }
}

async fn read_capped<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
    max_newlines: usize,
) -> (Vec<u8>, bool) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    let mut newlines = 0usize;
    loop {
        let n = match reader.read(&mut tmp).await {
            Ok(0) | Err(_) => return (buf, false),
            Ok(n) => n,
        };
        for &b in &tmp[..n] {
            if buf.len() >= max_bytes || newlines >= max_newlines {
                return (buf, true);
            }
            if b == b'\n' {
                newlines += 1;
            }
            buf.push(b);
        }
    }
}

fn redact_grep_heading_paths(stdout: &str, cwd: &Path, session_home: Option<&Path>) -> String {
    if session_home.is_none() || stdout.is_empty() {
        return stdout.to_string();
    }
    let mut out = String::with_capacity(stdout.len());
    let mut expect_heading = true;
    for segment in stdout.split_inclusive('\n') {
        let (line, eol) = if let Some(stripped) = segment.strip_suffix("\r\n") {
            (stripped, "\r\n")
        } else if let Some(stripped) = segment.strip_suffix('\n') {
            (stripped, "\n")
        } else {
            (segment, "")
        };
        if line.is_empty() {
            expect_heading = true;
            out.push_str(line);
        } else if line == "--" {
            out.push_str(line);
        } else if expect_heading {
            let formatted = format_session_display_path(cwd, session_home, Path::new(line));
            out.push_str(&formatted);
            expect_heading = false;
        } else {
            out.push_str(line);
        }
        out.push_str(eol);
    }
    out
}

fn relabel_stdin(stdout: &str, label: &str) -> String {
    stdout
        .lines()
        .map(|line| {
            if line == "<stdin>" {
                label.to_string()
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn search_arg(cwd: &Path, root: &Path) -> String {
    let norm_cwd = crate::paths::normalize_lexically(cwd);
    let norm_root = crate::paths::normalize_lexically(root);
    if let Ok(rel) = norm_root.strip_prefix(&norm_cwd) {
        return if rel.as_os_str().is_empty() {
            ".".into()
        } else {
            rel.to_string_lossy().replace('\\', "/")
        };
    }
    if norm_root.as_os_str().is_empty() {
        ".".into()
    } else {
        root.to_string_lossy().into_owned()
    }
}

fn ripgrep_deny_globs(pattern: &str, cwd: &Path, root: &Path) -> Vec<String> {
    let pattern = pattern.replace('\\', "/");
    let mut globs = Vec::new();
    push_unique(&mut globs, pattern.clone());
    if let Some(stripped) = pattern.strip_prefix("./") {
        push_unique(&mut globs, stripped.to_string());
    }
    for base in [cwd, root] {
        push_relative_glob(&mut globs, &pattern, base);
        if let Ok(canonical) = base.canonicalize() {
            push_relative_glob(&mut globs, &pattern, &canonical);
        }
    }
    globs
}

fn push_relative_glob(globs: &mut Vec<String>, pattern: &str, base: &Path) {
    let base = base.to_string_lossy().replace('\\', "/");
    let prefix = format!("{}/", base.trim_end_matches('/'));
    if let Some(relative) = pattern.strip_prefix(&prefix) {
        push_unique(globs, relative.to_string());
    }
}

fn push_unique(globs: &mut Vec<String>, glob: String) {
    if !glob.is_empty() && !globs.contains(&glob) {
        globs.push(glob);
    }
}

fn numbered_line_info(line: &str) -> Option<(usize, char, usize)> {
    let bytes = line.as_bytes();
    let leading_ws = bytes.iter().take_while(|b| b.is_ascii_whitespace()).count();
    let digits_end = leading_ws
        + bytes[leading_ws..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
    if digits_end == leading_ws {
        return None;
    }
    let sep = match bytes.get(digits_end).copied() {
        Some(b':') => ':',
        Some(b'-') => '-',
        _ => return None,
    };
    let line_no = line[leading_ws..digits_end].parse::<usize>().ok()?;
    Some((line_no, sep, digits_end))
}

fn is_match_line(line: &str) -> bool {
    numbered_separator(line) == Some(':')
}

fn numbered_separator(line: &str) -> Option<char> {
    numbered_line_info(line).map(|(_, sep, _)| sep)
}

fn trim_line(line: &str) -> (String, bool) {
    if line.chars().count() > MAX_CHARS_PER_LINE {
        let mut trimmed: String = line.chars().take(MAX_CHARS_PER_LINE).collect();
        trimmed.push('…');
        (trimmed, true)
    } else {
        let rg_omitted = line.ends_with(" omitted end of long line]")
            || (line.contains(" [... ") && line.ends_with(" more matches]"))
            || line.starts_with("[Omitted long ");
        (line.to_string(), rg_omitted)
    }
}

fn format_content_notices(
    effective_head_limit: usize,
    match_truncated: bool,
    byte_capped: bool,
    lines_truncated: bool,
) -> Option<String> {
    let mut notices = Vec::new();
    if match_truncated {
        let unit = if effective_head_limit == 1 {
            "match"
        } else {
            "matches"
        };
        if effective_head_limit < CONTENT_LINE_LIMIT {
            let next = if effective_head_limit == 0 {
                CONTENT_LINE_DEFAULT
            } else {
                effective_head_limit
                    .saturating_mul(2)
                    .min(CONTENT_LINE_LIMIT)
            };
            notices.push(format!(
                "Output capped at {effective_head_limit} {unit}. Use head_limit={next} (max {CONTENT_LINE_LIMIT}) for more, or narrow pattern, path, or glob"
            ));
        } else {
            notices.push(format!(
                "Output capped at {CONTENT_LINE_LIMIT} matches. Narrow pattern, path, or glob"
            ));
        }
    }
    if byte_capped {
        notices.push(
            "Output truncated at 16KB limit; reduce context or narrow pattern, path, or glob"
                .to_string(),
        );
    }
    if lines_truncated {
        notices.push(format!(
            "Some lines exceeded {MAX_CHARS_PER_LINE} chars and were truncated. Inspect the source if file access is available"
        ));
    }
    if notices.is_empty() {
        None
    } else {
        Some(format!("[{}.]", notices.join(". ")))
    }
}

fn pre_context_byte_cap_message() -> String {
    "Output exceeded byte limit before the first matching line (too much leading context). Retry with a smaller context value or narrower pattern, path, or glob.".to_string()
}

fn format_content_output(
    stdout: &str,
    effective_head_limit: usize,
    context: usize,
    force_match_truncated: bool,
    byte_capped: bool,
) -> (String, usize, bool) {
    let (lines_with_trunc, content_match_truncated, lines_truncated) =
        content_lines_with_flags(stdout, effective_head_limit, context);
    if lines_with_trunc.iter().all(|(line, _)| line.is_empty()) {
        if byte_capped {
            return (pre_context_byte_cap_message(), 0, true);
        }
        return ("No matches found".into(), 0, false);
    }
    let full_match_count = lines_with_trunc
        .iter()
        .filter(|(line, _)| is_match_line(line))
        .count();
    let match_truncated = content_match_truncated || force_match_truncated;
    if full_match_count == 0 && byte_capped {
        return (pre_context_byte_cap_message(), 0, true);
    }

    let build_rendered = |kept_lines: &[String], m_trunc: bool, b_trunc: bool, l_trunc: bool| {
        let count = kept_lines.iter().filter(|line| is_match_line(line)).count();
        let truncated = m_trunc || b_trunc;
        let at_least = if truncated { "at least " } else { "" };
        let mut out = vec![format!("Found {at_least}{count} matching lines")];
        out.extend(kept_lines.iter().cloned());
        if let Some(footer) =
            format_content_notices(effective_head_limit, m_trunc, b_trunc, l_trunc)
        {
            out.push(String::new());
            out.push(footer);
        }
        (out.join("\n"), count, truncated)
    };

    let all_lines: Vec<String> = lines_with_trunc.iter().map(|(l, _)| l.clone()).collect();
    let (full_rendered, full_count, full_trunc) =
        build_rendered(&all_lines, match_truncated, byte_capped, lines_truncated);
    if full_rendered.len() <= MAX_DISPLAY_BYTES {
        return (full_rendered, full_count, full_trunc);
    }

    let max_header_len = format!("Found at least {full_match_count} matching lines").len();
    let worst_footer = format_content_notices(effective_head_limit, match_truncated, true, true)
        .unwrap_or_default();
    let overhead = max_header_len
        .saturating_add(2)
        .saturating_add(worst_footer.len());
    let body_budget = MAX_DISPLAY_BYTES.saturating_sub(overhead);

    let mut packed: Vec<String> = Vec::new();
    let mut used = 0usize;
    let mut packed_lines_truncated = false;
    for (line, was_line_truncated) in &lines_with_trunc {
        let extra = line.len() + usize::from(!packed.is_empty());
        if used + extra > body_budget {
            break;
        }
        packed.push(line.clone());
        used += extra;
        packed_lines_truncated |= *was_line_truncated;
    }
    while packed
        .last()
        .is_some_and(|line| line.is_empty() || line == "--")
    {
        packed.pop();
    }
    let packed_match_count = packed.iter().filter(|line| is_match_line(line)).count();
    if packed_match_count == 0 {
        return (pre_context_byte_cap_message(), 0, true);
    }
    build_rendered(&packed, match_truncated, true, packed_lines_truncated)
}

fn content_lines(stdout: &str, match_limit: usize, context: usize) -> (Vec<String>, bool, bool) {
    let (pairs, match_limit_hit, lines_truncated) =
        content_lines_with_flags(stdout, match_limit, context);
    (
        pairs.into_iter().map(|(line, _)| line).collect(),
        match_limit_hit,
        lines_truncated,
    )
}

fn content_lines_with_flags(
    stdout: &str,
    match_limit: usize,
    context: usize,
) -> (Vec<(String, bool)>, bool, bool) {
    if match_limit == 0 {
        return (Vec::new(), false, false);
    }
    let mut kept: Vec<(String, bool)> = Vec::new();
    let mut matches_seen = 0usize;
    let mut trailing_end_line: Option<usize> = None;
    let mut match_limit_hit = false;

    for raw_line in stdout.lines() {
        if matches_seen < match_limit {
            kept.push(trim_line(raw_line));
            if let Some((line_no, ':', _)) = numbered_line_info(raw_line) {
                matches_seen += 1;
                if matches_seen == match_limit {
                    trailing_end_line = Some(line_no.saturating_add(context));
                }
            }
            continue;
        }
        if raw_line.is_empty() || raw_line == "--" {
            trailing_end_line = None;
            continue;
        }
        match numbered_line_info(raw_line) {
            Some((line_no, ':', sep_idx)) => {
                match_limit_hit = true;
                if trailing_end_line.is_some_and(|end| line_no <= end) {
                    let mut converted = String::with_capacity(raw_line.len());
                    converted.push_str(&raw_line[..sep_idx]);
                    converted.push('-');
                    converted.push_str(&raw_line[sep_idx + 1..]);
                    kept.push(trim_line(&converted));
                } else {
                    break;
                }
            }
            Some((line_no, '-', _)) if trailing_end_line.is_some_and(|end| line_no <= end) => {
                kept.push(trim_line(raw_line));
            }
            _ => {
                trailing_end_line = None;
            }
        }
    }

    let lines_truncated = kept.iter().any(|(_, was_truncated)| *was_truncated);
    (kept, match_limit_hit, lines_truncated)
}

fn parse_search_groups(
    stdout: &str,
    head_limit: usize,
    context: usize,
    pattern: &str,
    case_insensitive: bool,
    multiline: bool,
) -> Vec<SearchGroup> {
    let (lines, _, _) = content_lines(stdout, head_limit, context);
    let mut groups = Vec::new();
    let mut current: Option<SearchGroup> = None;
    let mut expect_heading = true;
    for line in lines {
        if line.is_empty() {
            expect_heading = true;
            continue;
        }
        if line == "--" {
            continue;
        }
        if expect_heading {
            if let Some(group) = current.take() {
                if !group.path.is_empty() || !group.lines.is_empty() {
                    groups.push(group);
                }
            }
            current = Some(SearchGroup {
                path: line,
                lines: Vec::new(),
            });
            expect_heading = false;
            continue;
        }
        if let Some(separator) = numbered_separator(&line) {
            let group = current.get_or_insert_with(|| SearchGroup {
                path: String::new(),
                lines: Vec::new(),
            });
            let (line_number, text) = split_numbered_line(&line);
            let kind = if separator == ':' {
                SearchLineKind::Match
            } else {
                SearchLineKind::Context
            };
            let matched_ranges = if kind == SearchLineKind::Match {
                match_ranges(pattern, &text, case_insensitive, multiline)
            } else {
                Vec::new()
            };
            group.lines.push(SearchLine {
                line_number,
                kind,
                text,
                matched_ranges,
            });
            continue;
        }
        if let Some(group) = current.take() {
            if !group.path.is_empty() || !group.lines.is_empty() {
                groups.push(group);
            }
        }
        current = Some(SearchGroup {
            path: line,
            lines: Vec::new(),
        });
        expect_heading = false;
    }
    if let Some(group) = current {
        if !group.path.is_empty() || !group.lines.is_empty() {
            groups.push(group);
        }
    }
    groups
}

fn split_numbered_line(line: &str) -> (usize, String) {
    let trimmed = line.trim_start();
    let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    let line_number = trimmed[..digits].parse().unwrap_or(0);
    let text = trimmed.get(digits + 1..).unwrap_or("").to_string();
    (line_number, text)
}

fn match_ranges(
    pattern: &str,
    text: &str,
    case_insensitive: bool,
    multiline: bool,
) -> Vec<std::ops::Range<usize>> {
    let mut builder = regex::RegexBuilder::new(pattern);
    builder.case_insensitive(case_insensitive);
    if multiline {
        builder.dot_matches_new_line(true);
    }
    let Ok(re) = builder.build() else {
        return Vec::new();
    };
    re.find_iter(text).map(|m| m.start()..m.end()).collect()
}

struct GrepReaderGuard(tokio::task::AbortHandle, tokio::task::AbortHandle);

impl Drop for GrepReaderGuard {
    fn drop(&mut self) {
        self.0.abort();
        self.1.abort();
    }
}

#[derive(Debug)]
enum GrepReaderStop {
    Cancelled,
    TimedOut,
}

fn grep_error_summary(raw: &str) -> String {
    let short = crate::compact_failure_reason(raw);
    if short.is_empty() {
        "search error".to_string()
    } else {
        short
    }
}

fn grep_timeout_result() -> ToolRunResult {
    ToolRunResult::new(
        false,
        format!(
            "Ripgrep search timed out after {} seconds. \
             The search may have matched files but did not complete in time. \
             Try searching a more specific path or pattern.",
            GREP_TIMEOUT.as_secs()
        ),
        "timed out",
    )
}

async fn finish_grep_readers<D: std::future::Future<Output = ()> + Send>(
    stdout_task: tokio::task::JoinHandle<CappedMatchRead>,
    stderr_task: tokio::task::JoinHandle<Vec<u8>>,
    cancel: &tokio_util::sync::CancellationToken,
    mut deadline: std::pin::Pin<&mut D>,
) -> Result<(CappedMatchRead, Vec<u8>), GrepReaderStop> {
    let stdout_abort = stdout_task.abort_handle();
    let stderr_abort = stderr_task.abort_handle();
    let readers = async {
        let (stdout, stderr) = tokio::join!(stdout_task, stderr_task);
        (stdout.unwrap_or_default(), stderr.unwrap_or_default())
    };
    tokio::pin!(readers);
    let stop = tokio::select! {
        biased;
        _ = cancel.cancelled() => GrepReaderStop::Cancelled,
        _ = &mut deadline => GrepReaderStop::TimedOut,
        output = &mut readers => return Ok(output),
    };
    stdout_abort.abort();
    stderr_abort.abort();
    let _ = readers.await;
    Err(stop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::implementations::list_dir::{ListDirArgs, ListDirTool};
    use crate::rules::{
        ApprovalScope, ApprovedAccessSet, PermissionPolicy, PermissionRule, ReadGuardPhase,
        ReadPathGuard, RuleAction, RuleTool, SessionPolicy, ToolAccess,
    };
    use crate::tool::Tool;
    use tokio_util::sync::CancellationToken;

    struct ReaderDrop(tokio::sync::oneshot::Sender<()>);
    impl Drop for ReaderDrop {
        fn drop(&mut self) {
            // Closing this channel proves the task's future was dropped.
        }
    }

    async fn pending_reader<T: Default + Send + 'static>() -> (
        tokio::task::JoinHandle<T>,
        tokio::sync::oneshot::Receiver<()>,
    ) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let guard = ReaderDrop(tx);
            let _ = &guard.0;
            let _ = started_tx.send(());
            std::future::pending::<T>().await
        });
        started_rx.await.unwrap();
        (task, rx)
    }

    #[tokio::test(start_paused = true)]
    async fn grep_readers_owner_drop_requests_abort_in_both_phases() {
        let mut results = Vec::new();
        for draining in [false, true] {
            let (out, out_dropped) = pending_reader().await;
            let (err, err_dropped) = pending_reader().await;
            let out_abort = out.abort_handle();
            let err_abort = err.abort_handle();
            let guard = GrepReaderGuard(out_abort.clone(), err_abort.clone());
            let owner = async move {
                let _guard = guard;
                if draining {
                    let cancel = CancellationToken::new();
                    let deadline = tokio::time::sleep(GREP_TIMEOUT);
                    tokio::pin!(deadline);
                    let _ = finish_grep_readers(out, err, &cancel, deadline.as_mut()).await;
                } else {
                    let _tasks = (out, err);
                    std::future::pending::<()>().await;
                }
            };
            let mut owner = Box::pin(owner);
            tokio::select! { biased; _ = &mut owner => panic!("owner still pending"), _ = tokio::task::yield_now() => {} }
            drop(owner);
            let result = tokio::time::timeout(Duration::from_millis(100), async {
                let _ = tokio::join!(out_dropped, err_dropped);
            })
            .await;
            if result.is_err() {
                out_abort.abort();
                err_abort.abort();
            }
            results.push(result.is_ok());
        }
        assert_eq!(results, [true, true], "reader futures remained alive");
    }

    #[tokio::test(start_paused = true)]
    async fn grep_readers_cancel_after_child_exit() {
        let (out, mut out_dropped) = pending_reader().await;
        let (err, mut err_dropped) = pending_reader().await;
        let out_abort = out.abort_handle();
        let err_abort = err.abort_handle();
        let cancel = CancellationToken::new();
        let deadline = tokio::time::sleep(GREP_TIMEOUT);
        tokio::pin!(deadline);
        let result = finish_grep_readers(out, err, &cancel, deadline.as_mut());
        tokio::pin!(result);
        tokio::select! { biased; _ = &mut result => panic!("readers still pending"), _ = tokio::task::yield_now() => {} }
        cancel.cancel();
        let result = tokio::time::timeout(Duration::from_millis(100), result).await;
        if result.is_err() {
            out_abort.abort();
            err_abort.abort();
        }
        assert!(matches!(result, Ok(Err(GrepReaderStop::Cancelled))));
        assert!(matches!(
            out_dropped.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
        assert!(matches!(
            err_dropped.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn grep_readers_deadline_after_child_exit() {
        let (out, mut out_dropped) = pending_reader().await;
        let (err, mut err_dropped) = pending_reader().await;
        let out_abort = out.abort_handle();
        let err_abort = err.abort_handle();
        let cancel = CancellationToken::new();
        let deadline = tokio::time::sleep_until(tokio::time::Instant::now() - GREP_TIMEOUT);
        tokio::pin!(deadline);
        let result = tokio::time::timeout(
            Duration::from_millis(100),
            finish_grep_readers(out, err, &cancel, deadline.as_mut()),
        )
        .await;
        if result.is_err() {
            out_abort.abort();
            err_abort.abort();
        }
        assert!(matches!(result, Ok(Err(GrepReaderStop::TimedOut))));
        assert!(matches!(
            out_dropped.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
        assert!(matches!(
            err_dropped.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
    }

    #[tokio::test]
    async fn grep_readers_preserve_both_eof_orders() {
        use tokio::io::AsyncWriteExt;
        for stdout_first in [true, false] {
            let (mut out_writer, mut out_reader) = tokio::io::duplex(16);
            let (mut err_writer, mut err_reader) = tokio::io::duplex(16);
            let (out_done, out_observed) = tokio::sync::oneshot::channel();
            let (err_done, err_observed) = tokio::sync::oneshot::channel();
            let out = tokio::spawn(async move {
                let result = read_capped_matches(&mut out_reader, 16, usize::MAX, 0).await;
                let _ = out_done.send(());
                result
            });
            let err = tokio::spawn(async move {
                let result = read_capped(&mut err_reader, 16, usize::MAX).await.0;
                let _ = err_done.send(());
                result
            });
            let cancel = CancellationToken::new();
            let deadline = tokio::time::sleep(GREP_TIMEOUT);
            tokio::pin!(deadline);
            let result = finish_grep_readers(out, err, &cancel, deadline.as_mut());
            tokio::pin!(result);
            out_writer.write_all(b"out").await.unwrap();
            err_writer.write_all(b"err").await.unwrap();
            if stdout_first {
                drop(out_writer);
                out_observed.await.unwrap();
                tokio::select! { biased; _ = &mut result => panic!("stderr still open"), _ = tokio::task::yield_now() => {} }
                drop(err_writer);
            } else {
                drop(err_writer);
                err_observed.await.unwrap();
                tokio::select! { biased; _ = &mut result => panic!("stdout still open"), _ = tokio::task::yield_now() => {} }
                drop(out_writer);
            }
            assert_eq!(
                result.await.unwrap(),
                (
                    CappedMatchRead {
                        bytes: b"out".to_vec(),
                        match_capped: false,
                        byte_capped: false,
                        stopped_early: false,
                    },
                    b"err".to_vec()
                )
            );
        }
    }

    fn require_rg(result: &ToolRunResult) {
        if !rg_available() || result.prompt_text.contains("rg not found") {
            panic!("rg not found; install ripgrep");
        }
    }

    fn deny_session(pattern: &str) -> SessionPolicy {
        let policy = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Read,
            pattern: Some(pattern.into()),
        }])
        .unwrap();
        SessionPolicy {
            policy,
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: crate::rules::BashEnforcement::Unrestricted,
            sandbox_available: false,
        }
    }

    fn deny_env_session() -> SessionPolicy {
        deny_session("**/.env")
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn closed_cap_sender_never_kills_the_process() {
        use tokio::io::AsyncWriteExt;

        let mut child = Command::new("sh")
            .arg("-c")
            .arg("IFS= read -r line")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let (sender, receiver) = tokio::sync::oneshot::channel::<()>();
        drop(sender);
        assert!(!stop_for_capped_output(&mut child, receiver.await));
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"continue\n").await.unwrap();
        drop(stdin);
        let status = tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(
            status.success(),
            "a closed sender must leave the process alive: {status:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn actual_cap_signal_kills_and_reaps_the_process() {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("IFS= read -r line")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let (sender, receiver) = tokio::sync::oneshot::channel::<()>();
        sender.send(()).unwrap();
        assert!(stop_for_capped_output(&mut child, receiver.await));
        let status = tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(
            exited_on_signal(&status, libc::SIGKILL),
            "actual cap must kill the process: {status:?}"
        );
    }

    #[test]
    fn parse_search_groups_keeps_date_prefixed_heading_as_path() {
        let groups = parse_search_groups(
            "2026-09-03-note.md\n2-before\n3:needle\nplain.rs\n1:needle\n",
            200,
            0,
            "needle",
            false,
            false,
        );
        assert_eq!(groups.len(), 2);
        assert!(
            groups[0].path.contains("2026-09-03-note.md"),
            "date-prefixed heading should stay a path: {:?}",
            groups[0].path
        );
        assert_ne!(groups[0].path, "09-03-note.md");
        assert!(!groups[0].path.is_empty());
        let match_line = groups[0]
            .lines
            .iter()
            .find(|line| line.kind == SearchLineKind::Match)
            .expect("match line");
        assert_eq!(match_line.line_number, 3);
        assert_eq!(groups[0].lines[0].kind, SearchLineKind::Context);
        assert_eq!(groups[0].lines[0].line_number, 2);
        assert_eq!(groups[1].path, "plain.rs");
    }

    #[test]
    fn parse_search_groups_keeps_extensionless_digit_prefixed_heading_as_path() {
        let groups = parse_search_groups("123-README\n1:needle\n", 200, 0, "needle", false, false);

        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].path, "123-README");
        assert_eq!(groups[0].lines.len(), 1);
        assert_eq!(groups[0].lines[0].line_number, 1);
        assert_eq!(groups[0].lines[0].kind, SearchLineKind::Match);
    }

    #[test]
    fn grep_schema_includes_ripgrep_flags() {
        let schema = crate::generate_schema::<GrepArgs>();
        assert!(schema.get("$schema").is_some(), "{schema}");
        assert_eq!(schema["additionalProperties"], false, "{schema}");
        let props = schema["properties"].as_object().expect("properties");
        for key in [
            "pattern",
            "path",
            "glob",
            "context",
            "-i",
            "type",
            "head_limit",
            "multiline",
        ] {
            assert!(props.contains_key(key), "missing {key} in {schema}");
        }
        for removed in ["output_mode", "-B", "-A", "-C"] {
            assert!(
                !props.contains_key(removed),
                "unexpected {removed} in {schema}"
            );
        }
        for key in ["context", "head_limit"] {
            let field = &props[key];
            assert_eq!(field["type"], "integer", "{key}: {schema}");
            assert!(field.get("format").is_none(), "{key} format: {schema}");
            assert!(field.get("minimum").is_none(), "{key} minimum: {schema}");
        }
        let head = field_description(&schema, "head_limit");
        assert!(
            head.contains("200") && head.contains("2000") && !head.contains("500 entries"),
            "{head}"
        );
    }

    fn field_description(schema: &serde_json::Value, key: &str) -> String {
        schema["properties"][key]["description"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn grep_args_accept_string_integers_and_reject_removed_or_unknown_fields() {
        let args: GrepArgs = serde_json::from_value(serde_json::json!({
            "pattern": "x",
            "context": "2",
            "head_limit": "10"
        }))
        .unwrap();
        assert_eq!(args.context, Some(2));
        assert_eq!(args.head_limit, Some(10));

        for legacy in ["-B", "-A", "-C", "extra"] {
            assert!(
                serde_json::from_value::<GrepArgs>(serde_json::json!({
                    "pattern": "x",
                    legacy: 1
                }))
                .is_err(),
                "{legacy} must be rejected by deny_unknown_fields"
            );
        }
    }

    #[tokio::test]
    async fn grep_dispatch_error_explains_removed_context_options() {
        use crate::dispatch::{ErasedTool, ToolAdapter};

        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());
        let adapter = ToolAdapter(GrepTool);

        for legacy in ["-B", "-A", "-C"] {
            let res = adapter
                .call(
                    ctx.clone(),
                    serde_json::json!({
                        "pattern": "x",
                        legacy: 2
                    }),
                )
                .await;
            assert!(!res.ok);
            assert_eq!(res.summary, "invalid arguments");
            assert!(
                res.prompt_text.contains("unknown field"),
                "{legacy}: {}",
                res.prompt_text
            );
            assert!(
                res.prompt_text.contains(legacy),
                "{legacy}: {}",
                res.prompt_text
            );
            assert!(
                res.prompt_text.contains("use `context` instead"),
                "{legacy}: {}",
                res.prompt_text
            );
        }

        let combined = adapter
            .call(
                ctx.clone(),
                serde_json::json!({
                    "pattern": "x",
                    "-B": 1,
                    "-A": 2
                }),
            )
            .await;
        assert!(!combined.ok);
        assert!(combined.prompt_text.contains("use `context` instead"));

        let extra = adapter
            .call(
                ctx,
                serde_json::json!({
                    "pattern": "x",
                    "extra": 1
                }),
            )
            .await;
        assert!(!extra.ok);
        assert!(
            extra.prompt_text.contains("unknown field"),
            "{}",
            extra.prompt_text
        );
        assert!(
            !extra.prompt_text.contains("legacy context option"),
            "{}",
            extra.prompt_text
        );
    }

    #[test]
    fn grep_description_and_truncation_notices_stay_consistent() {
        let desc = GrepTool.description();
        assert!(desc.contains("default 200, max 2000"), "{desc}");
        assert!(desc.contains("matching lines"), "{desc}");
        assert!(desc.contains("1000 characters"), "{desc}");

        let (capped_one, count_one, trunc_one) =
            format_content_output("a.rs\n1-ctx\n2:one\n3-ctx\n", 1, 1, true, false);
        assert!(trunc_one);
        assert_eq!(count_one, 1);
        assert!(capped_one.contains("1-ctx") && capped_one.contains("3-ctx"));
        assert!(
            capped_one.contains(
                "[Output capped at 1 match. Use head_limit=2 (max 2000) for more, or narrow pattern, path, or glob.]"
            ),
            "{capped_one}"
        );

        let (capped_low, count_low, trunc_low) =
            format_content_output("a.rs\n1:one\n2:two\n", 200, 0, true, false);
        assert!(trunc_low);
        assert_eq!(count_low, 2);
        assert!(
            capped_low.contains(
                "[Output capped at 200 matches. Use head_limit=400 (max 2000) for more, or narrow pattern, path, or glob.]"
            ),
            "{capped_low}"
        );

        let (capped_max, _, trunc_max) =
            format_content_output("a.rs\n1:one\n", CONTENT_LINE_LIMIT, 0, true, false);
        assert!(trunc_max);
        assert!(
            capped_max.contains("[Output capped at 2000 matches. Narrow pattern, path, or glob.]"),
            "{capped_max}"
        );

        let long_line = format!("a.rs\n1:{}\n", "x".repeat(MAX_CHARS_PER_LINE + 50));
        let (long_out, _, long_cap_trunc) = format_content_output(&long_line, 200, 0, false, false);
        assert!(!long_cap_trunc);
        assert!(
            long_out.contains(
                "[Some lines exceeded 1000 chars and were truncated. Inspect the source if file access is available.]"
            ),
            "{long_out}"
        );
    }

    #[test]
    fn head_limit_counts_matches_and_preserves_context() {
        let single_match = "a.rs\n8-b2\n9-b1\n10:hit1\n11-a1\n12-a2\n";
        let (out_single, count_single, trunc_single) =
            format_content_output(single_match, 1, 2, false, false);
        assert!(!trunc_single, "{out_single}");
        assert_eq!(count_single, 1);
        assert!(
            out_single.contains("8-b2")
                && out_single.contains("9-b1")
                && out_single.contains("10:hit1")
                && out_single.contains("11-a1")
                && out_single.contains("12-a2"),
            "{out_single}"
        );

        let separated_two =
            "a.rs\n8-b2\n9-b1\n10:hit1\n11-a1\n12-a2\n--\n20-b2\n21-b1\n22:hit2\n23-a1\n";
        let (out_sep, count_sep, trunc_sep) =
            format_content_output(separated_two, 1, 2, false, false);
        assert!(trunc_sep, "{out_sep}");
        assert_eq!(count_sep, 1);
        assert!(
            out_sep.contains("10:hit1")
                && out_sep.contains("11-a1")
                && out_sep.contains("12-a2")
                && !out_sep.contains("20-b2")
                && !out_sep.contains("22:hit2"),
            "{out_sep}"
        );

        let adjacent_two = "a.rs\n8-b2\n9-b1\n10:hit1\n11:hit2\n12-a2\n13-a3\n";
        let (out_adj, count_adj, trunc_adj) =
            format_content_output(adjacent_two, 1, 2, false, false);
        assert!(trunc_adj, "{out_adj}");
        assert_eq!(count_adj, 1);
        assert!(
            out_adj.contains("10:hit1")
                && out_adj.contains("11-hit2")
                && out_adj.contains("12-a2")
                && !out_adj.contains("13-a3"),
            "{out_adj}"
        );
    }

    #[tokio::test]
    async fn local_grep_head_limit_with_context_preserves_matches_and_context() {
        let dir = tempfile::tempdir().unwrap();
        let content = (1..=30)
            .map(|i| {
                if i == 8 || i == 22 {
                    format!("needle-{i}")
                } else {
                    format!("ctx-{i}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(dir.path().join("sample.txt"), content).unwrap();
        let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());

        let one = GrepTool
            .run(
                &ctx,
                GrepArgs {
                    pattern: "needle-".into(),
                    path: Some("sample.txt".into()),
                    head_limit: Some(1),
                    context: Some(2),
                    ..Default::default()
                },
            )
            .await;
        if !one.ok && one.prompt_text.contains("rg not found") {
            return;
        }
        assert!(one.ok, "{}", one.prompt_text);
        assert!(one.prompt_text.contains("6-ctx-6"), "{}", one.prompt_text);
        assert!(one.prompt_text.contains("7-ctx-7"), "{}", one.prompt_text);
        assert!(
            one.prompt_text.contains("8:needle-8"),
            "{}",
            one.prompt_text
        );
        assert!(one.prompt_text.contains("9-ctx-9"), "{}", one.prompt_text);
        assert!(one.prompt_text.contains("10-ctx-10"), "{}", one.prompt_text);
        assert!(
            !one.prompt_text.contains("22:needle-22"),
            "{}",
            one.prompt_text
        );
        assert!(
            one.prompt_text
                .contains("[Output capped at 1 match. Use head_limit=2"),
            "{}",
            one.prompt_text
        );

        let two = GrepTool
            .run(
                &ctx,
                GrepArgs {
                    pattern: "needle-".into(),
                    path: Some("sample.txt".into()),
                    head_limit: Some(2),
                    context: Some(5),
                    ..Default::default()
                },
            )
            .await;
        assert!(two.ok, "{}", two.prompt_text);
        assert!(
            two.prompt_text.contains("Found 2 matching lines"),
            "{}",
            two.prompt_text
        );
        assert!(
            two.prompt_text.contains("8:needle-8"),
            "{}",
            two.prompt_text
        );
        assert!(
            two.prompt_text.contains("22:needle-22"),
            "{}",
            two.prompt_text
        );
        assert!(two.prompt_text.contains("27-ctx-27"), "{}", two.prompt_text);
    }

    #[tokio::test]
    async fn grep_without_path_and_list_dir_do_not_leak_denied_entries() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("public.txt"), "hello public").unwrap();
        std::fs::write(dir.path().join(".env"), "SECRET=1").unwrap();
        let session = deny_env_session();
        let read_guard = ReadPathGuard::from_policy(&session, dir.path().to_path_buf());
        let grep = GrepTool;
        let ctx = ToolContext {
            cwd: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
            output: None,
            output_observer: None,
            workspace: None,
            read_guard: Some(read_guard.clone()),
            file_read_path_mode: crate::FileReadPathMode::default(),
            file_reads: None,
            read_phase: ReadGuardPhase::Preview,
            write_guard: None,
            snapshot: None,
            image_store: None,
            changes: None,
            change_call: None,
            execution_owner: crate::ExecutionOwner {
                session_id: String::new(),
                executor_id: None,
                turn_id: None,
            },
            sandbox: crate::SandboxRequirement::NotRequired,
            acp_confirmed: false,
            files: None,
            discovery: None,
            terminal_observer: None,
            call_id: None,
            turn_id: None,
            sampling_request_id: None,
            stall_view: Default::default(),
            task_origin: None,
            output_pump_slot: None,
            tool_snapshot: None,
            read_only_bash: false,
            approved_shell_state: None,
            approved_shell_environment: None,
            shell_dispatch_check: None,
            home_dir: None,
        };
        let result = grep
            .run(
                &ctx,
                GrepArgs {
                    pattern: "SECRET|hello".into(),
                    ..Default::default()
                },
            )
            .await;
        require_rg(&result);
        assert!(!result.prompt_text.contains("SECRET"));
        assert!(!result.prompt_text.contains(".env"));
        assert!(result.prompt_text.contains("public") || result.ok);
        let list = ListDirTool;
        let listed = list
            .run(
                &ctx,
                ListDirArgs {
                    file_path: ".".into(),
                    limit: None,
                },
            )
            .await;
        assert!(!listed.prompt_text.contains(".env"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn grep_does_not_follow_symlink_file() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let sentinel = outside.path().join("secret.txt");
        std::fs::write(&sentinel, "TOCTOU-SENTINEL").unwrap();
        std::os::unix::fs::symlink(&sentinel, dir.path().join("public.txt")).unwrap();
        let session = deny_env_session();
        let ctx = ToolContext {
            cwd: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
            output: None,
            output_observer: None,
            workspace: None,
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
            file_read_path_mode: crate::FileReadPathMode::default(),
            file_reads: None,
            read_phase: ReadGuardPhase::Preview,
            write_guard: None,
            snapshot: None,
            image_store: None,
            changes: None,
            change_call: None,
            execution_owner: crate::ExecutionOwner {
                session_id: String::new(),
                executor_id: None,
                turn_id: None,
            },
            sandbox: crate::SandboxRequirement::NotRequired,
            acp_confirmed: false,
            files: None,
            discovery: None,
            terminal_observer: None,
            call_id: None,
            turn_id: None,
            sampling_request_id: None,
            stall_view: Default::default(),
            task_origin: None,
            output_pump_slot: None,
            tool_snapshot: None,
            read_only_bash: false,
            approved_shell_state: None,
            approved_shell_environment: None,
            shell_dispatch_check: None,
            home_dir: None,
        };
        let result = GrepTool
            .run(
                &ctx,
                GrepArgs {
                    pattern: "TOCTOU-SENTINEL".into(),
                    path: Some("public.txt".into()),
                    ..Default::default()
                },
            )
            .await;
        require_rg(&result);
        assert!(result.ok, "{}", result.prompt_text);
        assert!(!result.prompt_text.contains("TOCTOU-SENTINEL"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn grep_dash_prefixed_path_is_not_parsed_as_flag() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("-n.rs"), "HelloDash\n").unwrap();
        std::fs::create_dir(dir.path().join("-C")).unwrap();
        std::fs::write(dir.path().join("-C/inside.txt"), "HelloDir\n").unwrap();
        let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());
        let file_hit = GrepTool
            .run(
                &ctx,
                GrepArgs {
                    pattern: "HelloDash".into(),
                    path: Some("-n.rs".into()),
                    ..Default::default()
                },
            )
            .await;
        require_rg(&file_hit);
        assert!(file_hit.ok, "{}", file_hit.prompt_text);
        assert!(
            file_hit.prompt_text.contains("HelloDash"),
            "{}",
            file_hit.prompt_text
        );
        let dir_hit = GrepTool
            .run(
                &ctx,
                GrepArgs {
                    pattern: "HelloDir".into(),
                    path: Some("-C".into()),
                    ..Default::default()
                },
            )
            .await;
        require_rg(&dir_hit);
        assert!(dir_hit.ok, "{}", dir_hit.prompt_text);
        assert!(
            dir_hit.prompt_text.contains("HelloDir"),
            "{}",
            dir_hit.prompt_text
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn grep_file_root_survives_symlink_swap_before_open() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("public.txt");
        std::fs::write(&target, "safe public\n").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let sentinel = outside.path().join("secret.txt");
        std::fs::write(&sentinel, "TOCTOU-SENTINEL").unwrap();
        let session = deny_env_session();
        let ctx = ToolContext {
            cwd: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
            output: None,
            output_observer: None,
            workspace: None,
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
            file_read_path_mode: crate::FileReadPathMode::default(),
            file_reads: None,
            read_phase: ReadGuardPhase::Preview,
            write_guard: None,
            snapshot: None,
            image_store: None,
            changes: None,
            change_call: None,
            execution_owner: crate::ExecutionOwner {
                session_id: String::new(),
                executor_id: None,
                turn_id: None,
            },
            sandbox: crate::SandboxRequirement::NotRequired,
            acp_confirmed: false,
            files: None,
            discovery: None,
            terminal_observer: None,
            call_id: None,
            turn_id: None,
            sampling_request_id: None,
            stall_view: Default::default(),
            task_origin: None,
            output_pump_slot: None,
            tool_snapshot: None,
            read_only_bash: false,
            approved_shell_state: None,
            approved_shell_environment: None,
            shell_dispatch_check: None,
            home_dir: None,
        };
        let swap_target = target.clone();
        crate::anchored::fault::set_before_open_for(target.clone(), move || {
            std::fs::remove_file(&swap_target).unwrap();
            std::os::unix::fs::symlink(&sentinel, &swap_target).unwrap();
        });
        let result = GrepTool
            .run(
                &ctx,
                GrepArgs {
                    pattern: "TOCTOU-SENTINEL|safe".into(),
                    path: Some("public.txt".into()),
                    ..Default::default()
                },
            )
            .await;
        require_rg(&result);
        assert!(
            !result.prompt_text.contains("TOCTOU-SENTINEL"),
            "{}",
            result.prompt_text
        );
    }

    #[tokio::test]
    async fn grep_deny_glob_excludes_visible_file_even_with_star_glob() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("public.txt"), "hello public\n").unwrap();
        std::fs::write(dir.path().join("secret.txt"), "hello secret\n").unwrap();
        let session = deny_session("**/secret.txt");
        let ctx = ToolContext {
            cwd: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
            output: None,
            output_observer: None,
            workspace: None,
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
            file_read_path_mode: crate::FileReadPathMode::default(),
            file_reads: None,
            read_phase: ReadGuardPhase::Preview,
            write_guard: None,
            snapshot: None,
            image_store: None,
            changes: None,
            change_call: None,
            execution_owner: crate::ExecutionOwner {
                session_id: String::new(),
                executor_id: None,
                turn_id: None,
            },
            sandbox: crate::SandboxRequirement::NotRequired,
            acp_confirmed: false,
            files: None,
            discovery: None,
            terminal_observer: None,
            call_id: None,
            turn_id: None,
            sampling_request_id: None,
            stall_view: Default::default(),
            task_origin: None,
            output_pump_slot: None,
            tool_snapshot: None,
            read_only_bash: false,
            approved_shell_state: None,
            approved_shell_environment: None,
            shell_dispatch_check: None,
            home_dir: None,
        };
        let result = GrepTool
            .run(
                &ctx,
                GrepArgs {
                    pattern: "hello".into(),
                    glob: Some("*".into()),
                    ..Default::default()
                },
            )
            .await;
        require_rg(&result);
        assert!(
            result.prompt_text.contains("public"),
            "{}",
            result.prompt_text
        );
        assert!(
            !result.prompt_text.contains("secret"),
            "deny glob must win over user glob *: {}",
            result.prompt_text
        );
    }

    #[tokio::test]
    async fn grep_normalizes_dot_relative_deny_glob_for_directory_search() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("public.txt"), "hello public\n").unwrap();
        std::fs::write(dir.path().join("secret.txt"), "hello secret\n").unwrap();
        let session = deny_session("./secret.txt");
        let ctx = ToolContext {
            cwd: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
            output: None,
            output_observer: None,
            workspace: None,
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
            file_read_path_mode: crate::FileReadPathMode::default(),
            file_reads: None,
            read_phase: ReadGuardPhase::Preview,
            write_guard: None,
            snapshot: None,
            image_store: None,
            changes: None,
            change_call: None,
            execution_owner: crate::ExecutionOwner {
                session_id: String::new(),
                executor_id: None,
                turn_id: None,
            },
            sandbox: crate::SandboxRequirement::NotRequired,
            acp_confirmed: false,
            files: None,
            discovery: None,
            terminal_observer: None,
            call_id: None,
            turn_id: None,
            sampling_request_id: None,
            stall_view: Default::default(),
            task_origin: None,
            output_pump_slot: None,
            tool_snapshot: None,
            read_only_bash: false,
            approved_shell_state: None,
            approved_shell_environment: None,
            shell_dispatch_check: None,
            home_dir: None,
        };

        let result = GrepTool
            .run(
                &ctx,
                GrepArgs {
                    pattern: "hello".into(),
                    ..Default::default()
                },
            )
            .await;

        require_rg(&result);
        assert!(
            result.prompt_text.contains("public"),
            "{}",
            result.prompt_text
        );
        assert!(
            !result.prompt_text.contains("secret"),
            "dot-relative deny glob must exclude the file: {}",
            result.prompt_text
        );
    }

    #[tokio::test]
    async fn grep_normalizes_absolute_deny_glob_for_directory_search() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("public.txt"), "hello public\n").unwrap();
        let secret = dir.path().join("secret.txt");
        std::fs::write(&secret, "hello secret\n").unwrap();
        let session = deny_session(&secret.to_string_lossy());
        let ctx = ToolContext {
            cwd: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
            output: None,
            output_observer: None,
            workspace: None,
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
            file_read_path_mode: crate::FileReadPathMode::default(),
            file_reads: None,
            read_phase: ReadGuardPhase::Preview,
            write_guard: None,
            snapshot: None,
            image_store: None,
            changes: None,
            change_call: None,
            execution_owner: crate::ExecutionOwner {
                session_id: String::new(),
                executor_id: None,
                turn_id: None,
            },
            sandbox: crate::SandboxRequirement::NotRequired,
            acp_confirmed: false,
            files: None,
            discovery: None,
            terminal_observer: None,
            call_id: None,
            turn_id: None,
            sampling_request_id: None,
            stall_view: Default::default(),
            task_origin: None,
            output_pump_slot: None,
            tool_snapshot: None,
            read_only_bash: false,
            approved_shell_state: None,
            approved_shell_environment: None,
            shell_dispatch_check: None,
            home_dir: None,
        };

        let result = GrepTool
            .run(
                &ctx,
                GrepArgs {
                    pattern: "hello".into(),
                    ..Default::default()
                },
            )
            .await;

        require_rg(&result);
        assert!(
            result.prompt_text.contains("public"),
            "{}",
            result.prompt_text
        );
        assert!(
            !result.prompt_text.contains("secret"),
            "absolute deny glob must exclude the file: {}",
            result.prompt_text
        );
    }

    #[tokio::test]
    async fn grep_exact_ask_grant_keeps_directory_glob() {
        let dir = tempfile::tempdir().unwrap();
        let public = dir.path().join("public.txt");
        std::fs::write(&public, "hello public\n").unwrap();
        std::fs::write(dir.path().join("secret.txt"), "hello secret\n").unwrap();
        let policy = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Ask,
            tool: RuleTool::Read,
            pattern: Some("**/*.txt".into()),
        }])
        .unwrap();
        let session = SessionPolicy {
            policy: policy.clone(),
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: crate::rules::BashEnforcement::Unrestricted,
            sandbox_available: false,
        };
        let evaluated = policy.evaluate_all(&[ToolAccess::Read(Some(public.clone()))], dir.path());
        assert!(evaluated
            .ask_matches
            .iter()
            .any(|m| matches!(m.scope, ApprovalScope::Exact(_))));
        let set = ApprovedAccessSet::for_call("grep-exact", "grep", &evaluated.ask_matches);
        let ctx = ToolContext {
            cwd: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
            output: None,
            output_observer: None,
            workspace: None,
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
            file_read_path_mode: crate::FileReadPathMode::default(),
            file_reads: None,
            read_phase: ReadGuardPhase::Execute(set),
            write_guard: None,
            snapshot: None,
            image_store: None,
            changes: None,
            change_call: None,
            execution_owner: crate::ExecutionOwner {
                session_id: String::new(),
                executor_id: None,
                turn_id: None,
            },
            sandbox: crate::SandboxRequirement::NotRequired,
            acp_confirmed: false,
            files: None,
            discovery: None,
            terminal_observer: None,
            call_id: None,
            turn_id: None,
            sampling_request_id: None,
            stall_view: Default::default(),
            task_origin: None,
            output_pump_slot: None,
            tool_snapshot: None,
            read_only_bash: false,
            approved_shell_state: None,
            approved_shell_environment: None,
            shell_dispatch_check: None,
            home_dir: None,
        };
        let walked = GrepTool
            .run(
                &ctx,
                GrepArgs {
                    pattern: "hello".into(),
                    ..Default::default()
                },
            )
            .await;
        require_rg(&walked);
        assert!(
            !walked.prompt_text.contains("secret"),
            "Exact grant must not drop the Ask glob: {}",
            walked.prompt_text
        );
        let explicit = GrepTool
            .run(
                &ctx,
                GrepArgs {
                    pattern: "hello".into(),
                    path: Some("public.txt".into()),
                    ..Default::default()
                },
            )
            .await;
        require_rg(&explicit);
        assert!(
            explicit.prompt_text.contains("public"),
            "{}",
            explicit.prompt_text
        );
    }

    struct FakeReapableChild {
        exited: std::sync::Arc<std::sync::atomic::AtomicBool>,
        kill_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        notify: std::sync::Arc<tokio::sync::Notify>,
    }

    impl FakeReapableChild {
        fn new() -> (
            Self,
            std::sync::Arc<std::sync::atomic::AtomicBool>,
            std::sync::Arc<std::sync::atomic::AtomicUsize>,
            std::sync::Arc<tokio::sync::Notify>,
        ) {
            let exited = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let kill_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let notify = std::sync::Arc::new(tokio::sync::Notify::new());
            (
                Self {
                    exited: std::sync::Arc::clone(&exited),
                    kill_count: std::sync::Arc::clone(&kill_count),
                    notify: std::sync::Arc::clone(&notify),
                },
                exited,
                kill_count,
                notify,
            )
        }
    }

    impl ReapableChild for FakeReapableChild {
        fn start_kill(&mut self) -> std::io::Result<()> {
            self.kill_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        fn try_wait(&mut self) -> std::io::Result<Option<()>> {
            if self.exited.load(std::sync::atomic::Ordering::SeqCst) {
                Ok(Some(()))
            } else {
                Ok(None)
            }
        }

        fn wait_reap(
            &mut self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<()>> + Send + '_>>
        {
            Box::pin(async move {
                while !self.exited.load(std::sync::atomic::Ordering::SeqCst) {
                    self.notify.notified().await;
                }
                Ok(())
            })
        }
    }

    #[cfg(unix)]
    fn write_controlled_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_grep_cancel_reaps_real_child_and_leaves_reaper_empty() {
        let reaper = BoundedGrepReaper::new(MAX_UNREAPED_LOCAL_RG);
        let child = Command::new("sh")
            .arg("-c")
            .arg("exec sleep 60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        let reaped = stop_local_rg(child, LOCAL_RG_REAP_TIMEOUT, &reaper).await;
        assert!(reaped, "real child must be reaped within bounded timeout");
        assert_eq!(reaper.pending_count(), 0);
        assert!(reaper.has_capacity());
    }

    #[tokio::test]
    async fn local_grep_unconfirmed_reap_tracks_and_releases_only_on_physical_exit() {
        let reaper = BoundedGrepReaper::new(2);
        let (fake, exited, kill_count, notify) = FakeReapableChild::new();

        let reaped = stop_local_rg(fake, Duration::from_millis(20), &reaper).await;
        assert!(!reaped, "unexited child must report unconfirmed cleanup");
        assert!(
            kill_count.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "start_kill must be invoked"
        );
        assert_eq!(reaper.pending_count(), 1);
        assert!(reaper.has_capacity());

        // Even after several poll ticks, an unexited child remains tracked.
        tokio::time::sleep(REAPER_POLL_INTERVAL * 3).await;
        assert_eq!(reaper.pending_count(), 1);

        // Allow physical exit and verify the single worker reaps it.
        exited.store(true, std::sync::atomic::Ordering::SeqCst);
        notify.notify_waiters();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while reaper.pending_count() > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(reaper.pending_count(), 0);
        assert!(reaper.has_capacity());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_grep_reaper_capacity_fails_closed_until_child_retires() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("target.txt"), "needle\n").unwrap();
        let spawn_marker = dir.path().join(".spawned");
        let script = write_controlled_script(dir.path(), "fake-rg.sh", ": > .spawned\nexit 1");

        let reaper = BoundedGrepReaper::new(1);
        let (fake, exited, _kills, _notify) = FakeReapableChild::new();
        // Hold capacity outside Tokio runtime via sync Drop simulation or stop_local_rg.
        let mut fake_opt = Some(fake);
        reaper.track(fake_opt.take().unwrap());
        assert_eq!(reaper.pending_count(), 1);
        assert!(!reaper.has_capacity());

        // Wait a little to ensure it stays occupied while child has not physically exited.
        tokio::time::sleep(REAPER_POLL_INTERVAL * 2).await;
        assert!(!reaper.has_capacity());

        // Also test fail-closed against a real local grep invocation using a separate
        // BoundedGrepReaper<tokio::process::Child> at capacity 0.
        let zero_reaper: BoundedGrepReaper<tokio::process::Child> = BoundedGrepReaper::new(0);
        assert!(!zero_reaper.has_capacity());
        let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());
        let blocked = run_local_grep_with_program(
            &ctx,
            &GrepArgs {
                pattern: "needle".into(),
                ..Default::default()
            },
            dir.path(),
            &script,
            tokio::time::sleep(GREP_TIMEOUT),
            LOCAL_RG_REAP_TIMEOUT,
            &zero_reaper,
        )
        .await;
        assert!(!blocked.ok);
        assert_eq!(
            blocked.prompt_text,
            "grep unavailable: unconfirmed rg cleanup limit reached"
        );
        assert_eq!(blocked.summary, "cleanup limit reached");
        assert!(
            !spawn_marker.exists(),
            "fail-closed must prevent spawning child process"
        );

        // Release fake child in reaper and confirm slot reopens.
        exited.store(true, std::sync::atomic::Ordering::SeqCst);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !reaper.has_capacity() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(reaper.has_capacity());
        assert_eq!(reaper.pending_count(), 0);

        // With capacity available, run_local_grep_with_program proceeds to spawn.
        let ok_reaper: BoundedGrepReaper<tokio::process::Child> = BoundedGrepReaper::new(1);
        let recovered = run_local_grep_with_program(
            &ctx,
            &GrepArgs {
                pattern: "needle".into(),
                ..Default::default()
            },
            dir.path(),
            &script,
            tokio::time::sleep(GREP_TIMEOUT),
            LOCAL_RG_REAP_TIMEOUT,
            &ok_reaper,
        )
        .await;
        assert!(recovered.ok, "{}", recovered.prompt_text);
        assert!(
            spawn_marker.exists(),
            "grep must spawn once capacity is free"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_grep_run_cancel_and_timeout_stop_real_controlled_script() {
        let dir = tempfile::tempdir().unwrap();
        let started_marker = dir.path().join(".started");
        let script =
            write_controlled_script(dir.path(), "hang-rg.sh", ": > .started\nexec sleep 60");
        let reaper: BoundedGrepReaper<tokio::process::Child> =
            BoundedGrepReaper::new(MAX_UNREAPED_LOCAL_RG);
        let args = GrepArgs {
            pattern: "needle".into(),
            ..Default::default()
        };

        // 1. Cancel branch stops the controlled script and reaps cleanly.
        let cancel = CancellationToken::new();
        let ctx_cancel = ToolContext::new(dir.path().to_path_buf(), cancel.clone());
        let cancel_fut = run_local_grep_with_program(
            &ctx_cancel,
            &args,
            dir.path(),
            &script,
            tokio::time::sleep(GREP_TIMEOUT),
            LOCAL_RG_REAP_TIMEOUT,
            &reaper,
        );
        tokio::pin!(cancel_fut);

        let wait_started = async {
            let start_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while !started_marker.exists() {
                assert!(
                    tokio::time::Instant::now() < start_deadline,
                    "controlled script did not start in time"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            res = &mut cancel_fut => panic!("grep ended before cancel: {res:?}"),
            _ = wait_started => {}
        }
        cancel.cancel();
        let cancelled = tokio::time::timeout(Duration::from_secs(10), cancel_fut)
            .await
            .expect("cancelled grep must finish boundedly");
        assert!(!cancelled.ok);
        assert_eq!(cancelled.prompt_text, "grep cancelled");
        assert_eq!(cancelled.summary, "cancelled");
        assert_eq!(reaper.pending_count(), 0);

        // 2. Timeout branch stops the controlled script and reaps cleanly.
        let _ = std::fs::remove_file(&started_marker);
        let ctx_timeout = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());
        let timed_out = tokio::time::timeout(
            Duration::from_secs(15),
            run_local_grep_with_program(
                &ctx_timeout,
                &args,
                dir.path(),
                &script,
                async {
                    let guard_limit = tokio::time::Instant::now() + Duration::from_secs(10);
                    while !started_marker.exists() && tokio::time::Instant::now() < guard_limit {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                },
                LOCAL_RG_REAP_TIMEOUT,
                &reaper,
            ),
        )
        .await
        .expect("timed-out grep must finish boundedly");
        assert!(
            started_marker.exists(),
            "script should have started before timeout"
        );
        assert!(!timed_out.ok);
        assert_eq!(timed_out.summary, "timed out");
        assert!(
            timed_out.prompt_text.contains("timed out"),
            "unexpected timeout prompt: {}",
            timed_out.prompt_text
        );
        assert_eq!(reaper.pending_count(), 0);
    }

    #[test]
    fn redact_grep_heading_paths_preserves_content_context_and_separator_lines() {
        let home = Path::new("/Users/alice");
        let input = concat!(
            "/Users/alice/repo/src/lib.rs\n",
            "10:const LITERAL: &str = \"/Users/alice/secret\";\n",
            "11-let ctx = \"/Users/alice/context\";\n",
            "--\n",
            "14:let after_sep = \"/Users/alice/still_match\";\n",
            "\n",
            "/Users/alice/repo/src/main.rs\n",
            "1:fn main() {}\n",
        );
        let scrubbed = redact_grep_heading_paths(input, Path::new("/other/ws"), Some(home));
        assert_eq!(
            scrubbed,
            concat!(
                "$HOME/repo/src/lib.rs\n",
                "10:const LITERAL: &str = \"/Users/alice/secret\";\n",
                "11-let ctx = \"/Users/alice/context\";\n",
                "--\n",
                "14:let after_sep = \"/Users/alice/still_match\";\n",
                "\n",
                "$HOME/repo/src/main.rs\n",
                "1:fn main() {}\n",
            )
        );
    }

    #[tokio::test]
    async fn grep_native_backend_blocks_outside_workspace_and_intermediate_symlinks() {
        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("inside.txt"), "needle\n").unwrap();
        std::fs::write(outside.path().join("secret.txt"), "needle\n").unwrap();
        std::fs::create_dir_all(outside.path().join("sub")).unwrap();
        std::fs::write(outside.path().join("sub/leak.txt"), "needle\n").unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), ws.path().join("link_dir")).unwrap();

        let identity =
            protocol::WorkspaceIdentity::new("native".into(), ws.path().to_path_buf(), vec![])
                .unwrap();
        let policy = crate::SessionPolicy {
            policy: crate::PermissionPolicy::compile(&crate::default_sensitive_rules()).unwrap(),
            enforce_workspace_boundary: true,
            ..crate::SessionPolicy::default()
        };
        let backend = std::sync::Arc::new(crate::NativeFileBackend::new(
            identity.clone(),
            policy.clone(),
            crate::FileOpLock::new(),
        ));
        let ctx = ToolContext::new(ws.path().to_path_buf(), CancellationToken::new())
            .with_workspace(identity)
            .with_files(backend);

        // Out-of-workspace path is denied.
        let out_res = GrepTool
            .run(
                &ctx,
                GrepArgs {
                    pattern: "needle".into(),
                    path: Some(outside.path().to_string_lossy().into_owned()),
                    ..GrepArgs::default()
                },
            )
            .await;
        assert!(!out_res.ok);

        // Intermediate symlink directory under workspace does not leak outside matches.
        #[cfg(unix)]
        {
            let link_res = GrepTool
                .run(
                    &ctx,
                    GrepArgs {
                        pattern: "needle".into(),
                        path: Some("link_dir/sub".into()),
                        ..GrepArgs::default()
                    },
                )
                .await;
            assert!(!link_res.prompt_text.contains("leak.txt"), "{link_res:?}");
        }
    }

    #[tokio::test]
    async fn grep_failure_summaries_report_specific_reasons() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());

        let missing = GrepTool
            .run(
                &ctx,
                GrepArgs {
                    pattern: "needle".into(),
                    path: Some("src/missing".into()),
                    ..GrepArgs::default()
                },
            )
            .await;
        assert!(!missing.ok);
        assert_eq!(missing.summary, "path not found");
        assert!(!missing.summary.contains("grep failed"));

        let reaper: BoundedGrepReaper<tokio::process::Child> = BoundedGrepReaper::new(1);
        let missing_rg = run_local_grep_with_program(
            &ctx,
            &GrepArgs {
                pattern: "needle".into(),
                ..GrepArgs::default()
            },
            dir.path(),
            Path::new("nonexistent-rg-binary-for-test"),
            tokio::time::sleep(GREP_TIMEOUT),
            LOCAL_RG_REAP_TIMEOUT,
            &reaper,
        )
        .await;
        assert!(!missing_rg.ok);
        assert_eq!(missing_rg.summary, "rg not found");
        assert!(!missing_rg.summary.contains("grep failed"));
    }

    #[tokio::test]
    async fn read_capped_matches_marks_stopped_early_on_post_trailing_probe_byte_cap() {
        use tokio::io::AsyncWriteExt;

        let (mut writer, mut reader) = tokio::io::duplex(256);
        let reader_task =
            tokio::spawn(async move { read_capped_matches(&mut reader, 64, 1, 0).await });
        writer.write_all(b"a.rs\n1:hit1\n--\n").await.unwrap();
        // Exceed max_bytes (64) with post-trailing-closed context only, before EOF.
        let filler = format!("2-{}\n", "c".repeat(120));
        let write_result = writer.write_all(filler.as_bytes()).await;
        let _ = write_result;
        drop(writer);
        let read = reader_task.await.unwrap();
        assert!(read.stopped_early, "{read:?}");
        assert!(!read.byte_capped, "{read:?}");
        assert_eq!(String::from_utf8_lossy(&read.bytes), "a.rs\n1:hit1\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn capped_pipe_exit_requires_an_early_stop_with_output_and_no_diagnostic() {
        use std::os::unix::process::ExitStatusExt;
        let exit = |code: i32| std::process::ExitStatus::from_raw(code << 8);
        let data = b"file.txt\n1-leading context\n2-remaining context\n3:match\n";
        let read = read_capped_matches(&mut &data[..], 25, 1, 3).await;
        assert!(read.byte_capped && read.stopped_early);
        assert!(capped_pipe_exit(
            &exit(1),
            read.stopped_early,
            &read.bytes,
            b""
        ));
        let rendered = format_content_output(
            &String::from_utf8(read.bytes).unwrap(),
            1,
            3,
            read.match_capped,
            read.byte_capped,
        );
        assert!(rendered.0.contains("too much leading context"));
        assert!(!capped_pipe_exit(&exit(1), false, data, b""));
        assert!(!capped_pipe_exit(&exit(1), true, b"", b""));
        assert!(!capped_pipe_exit(&exit(1), true, data, b"read failed"));
        assert!(!capped_pipe_exit(&exit(2), true, data, b""));
    }

    #[tokio::test]
    async fn local_grep_trailing_probe_sigpipe_and_large_context_do_not_misreport() {
        let dir = tempfile::tempdir().unwrap();
        let mut lines = Vec::with_capacity(2005);
        for i in 1..=2000 {
            lines.push(format!("ctx-{i}-{}", "p".repeat(60)));
        }
        lines.push("needle-match".to_string());
        std::fs::write(dir.path().join("big_ctx.txt"), lines.join("\n")).unwrap();
        let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());

        let giant_ctx = GrepTool
            .run(
                &ctx,
                GrepArgs {
                    pattern: "needle-match".into(),
                    path: Some("big_ctx.txt".into()),
                    head_limit: Some(1),
                    context: Some(1000),
                    ..Default::default()
                },
            )
            .await;
        if !giant_ctx.ok && giant_ctx.prompt_text.contains("rg not found") {
            return;
        }
        assert!(giant_ctx.ok, "{}", giant_ctx.prompt_text);
        assert!(
            !giant_ctx.prompt_text.contains("Found at least 0"),
            "{}",
            giant_ctx.prompt_text
        );
        assert!(
            giant_ctx.prompt_text.contains("too much leading context")
                || giant_ctx.prompt_text.contains("1 matching"),
            "{}",
            giant_ctx.prompt_text
        );
        assert!(giant_ctx.prompt_text.len() <= MAX_DISPLAY_BYTES);
    }

    #[tokio::test]
    async fn grep_output_stays_within_display_budget_on_many_long_matches() {
        let dir = tempfile::tempdir().unwrap();
        let mut content = String::new();
        for i in 0..400 {
            content.push_str(&format!("hit-{i} {}\n", "x".repeat(100)));
        }
        std::fs::write(dir.path().join("many_long.txt"), content).unwrap();
        let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());
        let out = GrepTool
            .run(
                &ctx,
                GrepArgs {
                    pattern: "hit-".into(),
                    path: Some("many_long.txt".into()),
                    head_limit: Some(400),
                    ..Default::default()
                },
            )
            .await;
        if !out.ok && out.prompt_text.contains("rg not found") {
            return;
        }
        assert!(out.ok, "{}", out.prompt_text);
        assert!(
            out.prompt_text.len() <= MAX_DISPLAY_BYTES,
            "grep output {} exceeded {}",
            out.prompt_text.len(),
            MAX_DISPLAY_BYTES
        );
        assert!(
            out.prompt_text.contains("Output truncated at 16KB limit"),
            "{}",
            out.prompt_text
        );
    }

    #[tokio::test]
    async fn remote_grep_preserves_collected_matches_when_probe_file_fails() {
        struct ProbeFailureBackend;

        #[async_trait::async_trait]
        impl crate::FileBackend for ProbeFailureBackend {
            fn authority(&self) -> String {
                "remote-test".into()
            }
            async fn resolve(
                &self,
                path: &Path,
                _: crate::FileIntent,
                _: &crate::BackendOperationContext,
            ) -> crate::BackendResult<crate::PathIdentity> {
                Ok(crate::PathIdentity {
                    authority: self.authority(),
                    namespace: "ns".into(),
                    logical_path: path.to_path_buf(),
                    verified: "v1".into(),
                })
            }
            async fn list_dir(
                &self,
                identity: &crate::PathIdentity,
                _: &crate::BackendOperationContext,
            ) -> crate::BackendResult<Vec<crate::DirectoryEntry>> {
                if identity.logical_path.ends_with("dir") {
                    Ok(vec![
                        crate::DirectoryEntry {
                            path: PathBuf::from("a.rs"),
                            kind: crate::DirectoryEntryKind::File,
                        },
                        crate::DirectoryEntry {
                            path: PathBuf::from("b.rs"),
                            kind: crate::DirectoryEntryKind::File,
                        },
                    ])
                } else {
                    Ok(vec![crate::DirectoryEntry {
                        path: PathBuf::from("dir"),
                        kind: crate::DirectoryEntryKind::Directory,
                    }])
                }
            }
            async fn read_text(
                &self,
                identity: &crate::PathIdentity,
                _: &crate::BackendOperationContext,
            ) -> crate::BackendResult<TextSnapshot> {
                if identity.logical_path.ends_with("a.rs") {
                    Ok(TextSnapshot::Present {
                        text: "needle-one\n".into(),
                        revision: crate::TextRevision { token: "r1".into() },
                    })
                } else if identity.logical_path.ends_with("b.rs") {
                    Err(crate::BackendError::io("boom on probe file"))
                } else {
                    Err(crate::BackendError::unsupported("dir"))
                }
            }
            async fn write_text(
                &self,
                _: &crate::PathIdentity,
                _: &str,
                _: crate::WritePrecondition,
                _: &crate::BackendOperationContext,
            ) -> crate::BackendResult<crate::WriteReceipt> {
                Err(crate::BackendError::unsupported("ro"))
            }
            async fn read_binary(
                &self,
                _: &crate::PathIdentity,
                _: &crate::BackendOperationContext,
            ) -> crate::BackendResult<Vec<u8>> {
                Err(crate::BackendError::unsupported("bin"))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new())
            .with_files(std::sync::Arc::new(ProbeFailureBackend));
        let out = GrepTool
            .run(
                &ctx,
                GrepArgs {
                    pattern: "needle-one".into(),
                    path: Some("dir".into()),
                    head_limit: Some(1),
                    ..Default::default()
                },
            )
            .await;
        if !out.ok && out.prompt_text.contains("rg not found") {
            return;
        }
        assert!(out.ok, "{}", out.prompt_text);
        assert!(
            out.prompt_text.contains("1:needle-one"),
            "{}",
            out.prompt_text
        );
        assert!(
            out.prompt_text.contains("Output capped at 1 match"),
            "{}",
            out.prompt_text
        );
    }
}
