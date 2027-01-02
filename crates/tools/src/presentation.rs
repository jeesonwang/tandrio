use serde::{Deserialize, Deserializer, Serialize};

use crate::registry::ToolOrigin;
use protocol::InvocationOutcome;

pub const MAX_DISPLAY_BYTES: usize = 16 * 1024;
pub const TOOL_DISPLAY_VERSION: u32 = 1;
pub const MCP_STATUS_RUNNING: &str = "running";
pub const MCP_UNKNOWN_RESULT: &str =
    "remote result unknown: the call may already have run, not reverted";
pub const MCP_REWIND_NOTE: &str = "external actions cannot be reversed by /rewind";
pub const SKILL_STATUS_LOADING: &str = "loading";

/// Record the precise span while emitting the trusted line. The same ID and
/// status may also occur in untrusted task output.
pub(crate) fn append_terminal_line(
    text: &mut String,
    observation: &mut crate::TaskObservation,
    record: Option<&crate::TaskRecordSnapshot>,
    budget: usize,
) {
    use crate::TerminationReason::*;
    let unconfirmed = observation.reason == crate::WaitReason::Unconfirmed;
    // A delayed poll can see an exit published after the wait deadline.
    // Show the snapshot without retroactively satisfying the wait or
    // issuing a delivery proof for a timed-out/cancelled observation.
    let interrupted = match observation.reason {
        crate::WaitReason::Deadline => Some("deadline"),
        crate::WaitReason::DeadlineWithOutput => Some("deadline_with_output"),
        crate::WaitReason::SuspectedStall => Some("suspected_stall"),
        crate::WaitReason::ProgressUnknown => Some("progress_unknown"),
        crate::WaitReason::PeerStalled => Some("peer_stalled"),
        crate::WaitReason::Cancelled => Some("cancelled"),
        _ => None,
    };
    let reason = observation.terminal.as_ref().or_else(|| {
        record
            .filter(|r| {
                (r.cleanup_unconfirmed || interrupted.is_some())
                    && r.phase == crate::TaskPhase::Terminal
            })
            .and_then(|r| r.termination.as_ref())
    });
    if !unconfirmed && reason.is_none() {
        if let Some(wait) = interrupted {
            text.push_str(&clamp_display_text(
                &format!("wait_reason: {wait}\n"),
                budget,
            ));
        }
        return;
    }
    let (label, status) = match reason.unwrap_or(&Unknown) {
        Exited(c) => (
            format!("exited ({c}) exit_code: {c}"),
            if *c == 0 { "completed" } else { "failed" },
        ),
        Signaled(s) => (format!("signaled ({s}) signal: {s}"), "failed"),
        TimedOut => ("timed_out".into(), "timed_out"),
        UserStopped => ("user_stopped".into(), "stopped"),
        ModelStopped => ("model_stopped".into(), "stopped"),
        SessionClosed => ("session_closed".into(), "stopped"),
        InterruptedOnRestart => ("interrupted_on_restart".into(), "interrupted"),
        WaitError(e) => (format!("wait_error: {}", e.escape_debug()), "failed"),
        Unknown => ("unknown".into(), "unconfirmed"),
    };
    let status = if unconfirmed { "unconfirmed" } else { status };
    let mut line = format!(
        "{} termination_reason: {label} status: {status}",
        observation.task_id
    );
    if let Some(wait) = interrupted {
        line = format!(
            "wait_reason: {wait} (snapshot only; poll again with timeout:0 to confirm)\n{line}"
        );
    }
    if observation.cleanup_unconfirmed {
        line.push_str(" cleanup_unconfirmed: true");
    }
    if observation.output_drain_incomplete {
        line.push_str(" output_drain_incomplete: true");
    }
    if line.len() + 1 > budget {
        text.push_str(&clamp_display_text(&line, budget.saturating_sub(1)));
        if budget > 0 {
            text.push('\n');
        }
        return;
    }
    let offset = text.len();
    text.push_str(&line);
    text.push('\n');
    if observation.terminal.is_some() && interrupted.is_none() && !unconfirmed {
        observation.visible_proof = Some(crate::TaskVisibleProof { offset, line });
    }
}

pub fn clamp_display_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// Characters that can move the cursor, change text direction or disappear
/// in a single-line approval label or diff. Ordinary spaces are kept intact.
pub fn needs_terminal_escape(c: char) -> bool {
    if c.is_ascii() {
        return c.is_ascii_control();
    }
    static INVISIBLE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[\p{Default_Ignorable_Code_Point}\p{Cf}\u{2800}]")
            .expect("valid Unicode terminal character properties")
    });
    c.is_whitespace() || c.is_control() || INVISIBLE.is_match(c.encode_utf8(&mut [0; 4]))
}

pub fn sanitize_display_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    let mut saw_esc = false;
                    for ch in chars.by_ref() {
                        if ch == '\u{7}' {
                            break;
                        }
                        if saw_esc && ch == '\\' {
                            break;
                        }
                        saw_esc = ch == '\u{1b}';
                    }
                }
                Some(_) => {
                    let _ = chars.next();
                }
                None => {}
            }
            continue;
        }
        if c == '\n' || c == '\t' || !c.is_control() {
            out.push(c);
        }
    }
    out
}

/// Redact a diagnostic before taking a byte prefix or a single display line.
/// A provider or persisted preview may already have cut off the PEM footer.
pub fn redact_display_text(text: &str) -> String {
    static PRIVATE_KEY_HEADER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----")
            .expect("valid private key header")
    });
    let clean = sanitize_display_text(text);
    let (mut redacted, _) = crate::redact_sensitive_text_multiline(&clean);
    // Complete blocks have already been replaced. Suppressing an unknown
    // suffix is appropriate only for display, never for tool classification.
    if let Some(header) = PRIVATE_KEY_HEADER.find(&redacted) {
        redacted.truncate(header.start());
        redacted.push_str("[REDACTED]");
    }
    redacted
}

pub fn bounded_display_text(text: &str) -> (String, bool) {
    let clean = sanitize_display_text(text);
    if clean.len() <= MAX_DISPLAY_BYTES {
        (clean, false)
    } else {
        (clamp_display_text(&clean, MAX_DISPLAY_BYTES), true)
    }
}

pub fn mcp_status_label(outcome: InvocationOutcome) -> &'static str {
    match outcome {
        InvocationOutcome::Succeeded => "succeeded",
        InvocationOutcome::Denied => "denied",
        InvocationOutcome::Cancelled => "cancelled",
        InvocationOutcome::TimedOut => "timed out",
        InvocationOutcome::Failed => "failed",
        InvocationOutcome::Skipped => "skipped",
    }
}

pub fn mcp_header_summary(server: &str, tool: &str, status: &str) -> String {
    let server = sanitize_display_text(server);
    let tool = sanitize_display_text(tool);
    format!("MCP · {server} / {tool} · {status}")
}

pub fn skill_status_label(outcome: InvocationOutcome) -> &'static str {
    match outcome {
        InvocationOutcome::Succeeded => "",
        other => mcp_status_label(other),
    }
}

pub fn skill_header_summary(name: &str, status: &str) -> String {
    let name = sanitize_display_text(name);
    if status.is_empty() {
        format!("Skill {name}")
    } else {
        format!("Skill {name}  {status}")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpResultPreview {
    pub preview: String,
    pub truncated: bool,
    pub unknown: bool,
}

pub fn mcp_display(
    server: &str,
    tool: &str,
    args: &serde_json::Value,
    result: Option<McpResultPreview>,
) -> ToolDisplayData {
    let raw_args = serde_json::to_string(args).unwrap_or_else(|_| args.to_string());
    let (arguments_preview, arguments_truncated) = bounded_display_text(&raw_args);
    let (result_preview, result_truncated, result_unknown) = match result {
        Some(result) => {
            let (preview, truncated) = bounded_display_text(&result.preview);
            (preview, truncated || result.truncated, result.unknown)
        }
        None => (String::new(), false, false),
    };
    ToolDisplayData::Mcp(McpDisplay {
        version: TOOL_DISPLAY_VERSION,
        server: sanitize_display_text(server),
        tool: sanitize_display_text(tool),
        arguments_preview,
        arguments_truncated,
        result_preview,
        result_truncated,
        result_unknown,
    })
}

pub fn mcp_display_from_origin(
    origin: &ToolOrigin,
    args: &serde_json::Value,
    result: Option<McpResultPreview>,
) -> Option<ToolDisplayData> {
    match origin {
        ToolOrigin::Mcp { server, tool, .. } => Some(mcp_display(server, tool, args, result)),
        ToolOrigin::Builtin | ToolOrigin::SkillLoader => None,
    }
}

pub fn started_display_for(
    origin: &ToolOrigin,
    name: &str,
    args: &serde_json::Value,
) -> Option<ToolDisplayData> {
    mcp_display_from_origin(origin, args, None).or_else(|| started_display(name, args))
}

pub fn started_display_for_with_home(
    origin: &ToolOrigin,
    cwd: &std::path::Path,
    session_home: Option<&std::path::Path>,
    name: &str,
    args: &serde_json::Value,
) -> Option<ToolDisplayData> {
    started_display_for_with_home_and_mode(origin, cwd, session_home, true, name, args)
}

pub fn started_display_for_with_home_and_mode(
    origin: &ToolOrigin,
    cwd: &std::path::Path,
    session_home: Option<&std::path::Path>,
    allow_canonicalize: bool,
    name: &str,
    args: &serde_json::Value,
) -> Option<ToolDisplayData> {
    mcp_display_from_origin(origin, args, None).or_else(|| {
        started_display_with_home_and_mode(cwd, session_home, allow_canonicalize, name, args)
    })
}

pub fn sanitize_restored_display(display: ToolDisplayData) -> ToolDisplayData {
    match display {
        ToolDisplayData::Mcp(mcp) => {
            let (arguments_preview, arguments_truncated) =
                bounded_display_text(&mcp.arguments_preview);
            let (result_preview, result_truncated) = bounded_display_text(&mcp.result_preview);
            ToolDisplayData::Mcp(McpDisplay {
                version: TOOL_DISPLAY_VERSION,
                server: sanitize_display_text(&mcp.server),
                tool: sanitize_display_text(&mcp.tool),
                arguments_preview,
                arguments_truncated: arguments_truncated || mcp.arguments_truncated,
                result_preview,
                result_truncated: result_truncated || mcp.result_truncated,
                result_unknown: mcp.result_unknown,
            })
        }
        ToolDisplayData::Skill(skill) => ToolDisplayData::Skill(sanitize_skill_display(skill)),
        other => other,
    }
}

pub fn sanitize_skill_display(skill: SkillDisplay) -> SkillDisplay {
    let (args_preview, _) = bounded_display_text(&skill.args_preview);
    let (body_preview, body_truncated) = bounded_display_text(&skill.body_preview);
    SkillDisplay {
        version: TOOL_DISPLAY_VERSION,
        name: sanitize_display_text(&skill.name),
        source: sanitize_display_text(&skill.source),
        base_directory: sanitize_display_text(&skill.base_directory),
        args_preview,
        body_preview,
        body_truncated: body_truncated || skill.body_truncated,
    }
}

fn deserialize_supported_display_version<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    let version = u32::deserialize(deserializer)?;
    if version == TOOL_DISPLAY_VERSION {
        Ok(version)
    } else {
        Err(serde::de::Error::custom(format!(
            "unsupported tool display version {version}"
        )))
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ToolDisplayData {
    Execute(ExecuteDisplay),
    Edit(EditDisplay),
    Read(ReadDisplay),
    Search(SearchDisplay),
    List(ListDisplay),
    Task(TaskDisplay),
    Mcp(McpDisplay),
    Skill(SkillDisplay),
    PermissionDetails(String),
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct McpDisplay {
    #[serde(deserialize_with = "deserialize_supported_display_version")]
    pub version: u32,
    pub server: String,
    pub tool: String,
    pub arguments_preview: String,
    pub arguments_truncated: bool,
    pub result_preview: String,
    pub result_truncated: bool,
    pub result_unknown: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct SkillDisplay {
    #[serde(deserialize_with = "deserialize_supported_display_version")]
    pub version: u32,
    pub name: String,
    pub source: String,
    pub base_directory: String,
    pub args_preview: String,
    pub body_preview: String,
    pub body_truncated: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ExecuteDisplay {
    pub command: String,
    pub task_id: Option<String>,
    /// v1 client terminal id. Absent for native and agent-owned terminals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EditKind {
    Create,
    Update,
    Delete,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct DiffLine {
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub kind: DiffLineKind,
    pub text: String,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    Context,
    Insert,
    Delete,
    Hunk,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct DiffHunk {
    pub header: String,
    pub lines: Vec<DiffLine>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct EditDisplay {
    pub path: String,
    pub kind: EditKind,
    /// A completed write could not observe the target before committing it.
    /// In that case `kind` is retained only for older display readers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prior_existence_unknown: bool,
    pub hunks: Vec<DiffHunk>,
    pub additions: usize,
    pub deletions: usize,
    pub line_count: Option<usize>,
    pub preview: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ReadDisplay {
    pub path: String,
    pub start_line: usize,
    pub total_lines: usize,
    pub content: String,
    pub truncated: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct SearchDisplay {
    pub pattern: String,
    pub scope: String,
    pub groups: Vec<SearchGroup>,
    pub truncated: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct SearchGroup {
    pub path: String,
    pub lines: Vec<SearchLine>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct SearchLine {
    pub line_number: usize,
    pub kind: SearchLineKind,
    pub text: String,
    pub matched_ranges: Vec<std::ops::Range<usize>>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchLineKind {
    Match,
    Context,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ListDisplay {
    pub root: String,
    pub rows: Vec<ListRow>,
    pub entry_count: usize,
    pub truncated: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ListRow {
    File { path: String, depth: usize },
    Directory { path: String, depth: usize },
    Summary { depth: usize, text: String },
    Notice { text: String },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct TaskDisplay {
    pub tasks: Vec<TaskItem>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct TaskItem {
    pub id: String,
    pub status: ToolDisplayStatus,
    pub output: String,
    pub output_truncated: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolDisplayStatus {
    Running,
    Completed { exit_code: Option<i32> },
    Failed { exit_code: Option<i32> },
    Signaled { signal: i32 },
    Killed,
    AlreadyExited,
    NotFound,
}

pub fn started_display(name: &str, args: &serde_json::Value) -> Option<ToolDisplayData> {
    started_display_inner(None, None, true, name, args)
}

pub fn started_display_with_home(
    cwd: &std::path::Path,
    session_home: Option<&std::path::Path>,
    name: &str,
    args: &serde_json::Value,
) -> Option<ToolDisplayData> {
    started_display_with_home_and_mode(cwd, session_home, true, name, args)
}

pub fn started_display_with_home_and_mode(
    cwd: &std::path::Path,
    session_home: Option<&std::path::Path>,
    allow_canonicalize: bool,
    name: &str,
    args: &serde_json::Value,
) -> Option<ToolDisplayData> {
    started_display_inner(Some(cwd), session_home, allow_canonicalize, name, args)
}

fn format_started_path(
    cwd: Option<&std::path::Path>,
    session_home: Option<&std::path::Path>,
    allow_canonicalize: bool,
    raw: &str,
) -> String {
    match cwd {
        Some(cwd) => {
            let resolved = crate::paths::resolve_session_path(cwd, session_home, raw);
            if allow_canonicalize {
                crate::paths::format_session_display_path(cwd, session_home, &resolved)
            } else {
                crate::paths::format_session_display_path_lexical(cwd, session_home, &resolved)
            }
        }
        None => raw.to_string(),
    }
}

fn started_display_inner(
    cwd: Option<&std::path::Path>,
    session_home: Option<&std::path::Path>,
    allow_canonicalize: bool,
    name: &str,
    args: &serde_json::Value,
) -> Option<ToolDisplayData> {
    match name {
        "bash" => Some(ToolDisplayData::Execute(ExecuteDisplay {
            command: clamp_display_text(args.get("command")?.as_str()?, MAX_DISPLAY_BYTES),
            task_id: None,
            terminal_id: None,
        })),
        "read_file" => read_started(cwd, session_home, allow_canonicalize, args),
        "list_dir" => list_started(cwd, session_home, allow_canonicalize, args),
        "grep" => search_started(cwd, session_home, allow_canonicalize, args),
        "write_file" => write_started(cwd, session_home, allow_canonicalize, args),
        "edit_file" => edit_file_started(cwd, session_home, allow_canonicalize, args),
        "get_task_output" | "kill_task" => task_started(name, args),
        "load_skill" => skill_started(args),
        _ => None,
    }
}

fn skill_started(args: &serde_json::Value) -> Option<ToolDisplayData> {
    let name = args.get("name")?.as_str()?;
    let skill_args = args
        .get("args")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let (args_preview, _) = bounded_display_text(skill_args);
    Some(ToolDisplayData::Skill(SkillDisplay {
        version: TOOL_DISPLAY_VERSION,
        name: sanitize_display_text(name),
        source: String::new(),
        base_directory: String::new(),
        args_preview,
        body_preview: String::new(),
        body_truncated: false,
    }))
}

fn read_started(
    cwd: Option<&std::path::Path>,
    session_home: Option<&std::path::Path>,
    allow_canonicalize: bool,
    args: &serde_json::Value,
) -> Option<ToolDisplayData> {
    let raw = args.get("file_path")?.as_str()?;
    let path = clamp_display_text(
        &format_started_path(cwd, session_home, allow_canonicalize, raw),
        MAX_DISPLAY_BYTES,
    );
    let start_line = args
        .get("offset")
        .and_then(serde_json::Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(1);
    Some(ToolDisplayData::Read(ReadDisplay {
        path,
        start_line,
        total_lines: 0,
        content: String::new(),
        truncated: false,
    }))
}

fn list_started(
    cwd: Option<&std::path::Path>,
    session_home: Option<&std::path::Path>,
    allow_canonicalize: bool,
    args: &serde_json::Value,
) -> Option<ToolDisplayData> {
    let raw = args.get("file_path")?.as_str()?;
    Some(ToolDisplayData::List(ListDisplay {
        root: clamp_display_text(
            &format_started_path(cwd, session_home, allow_canonicalize, raw),
            MAX_DISPLAY_BYTES,
        ),
        rows: Vec::new(),
        entry_count: 0,
        truncated: false,
    }))
}

fn search_started(
    cwd: Option<&std::path::Path>,
    session_home: Option<&std::path::Path>,
    allow_canonicalize: bool,
    args: &serde_json::Value,
) -> Option<ToolDisplayData> {
    let pattern = clamp_display_text(args.get("pattern")?.as_str()?, MAX_DISPLAY_BYTES);
    let formatted_path = args
        .get("path")
        .and_then(serde_json::Value::as_str)
        .map(|raw| format_started_path(cwd, session_home, allow_canonicalize, raw));
    let scope = formatted_path
        .as_deref()
        .or_else(|| args.get("glob").and_then(serde_json::Value::as_str))
        .unwrap_or(".");
    Some(ToolDisplayData::Search(SearchDisplay {
        pattern,
        scope: clamp_display_text(scope, MAX_DISPLAY_BYTES),
        groups: Vec::new(),
        truncated: false,
    }))
}

fn write_started(
    cwd: Option<&std::path::Path>,
    session_home: Option<&std::path::Path>,
    allow_canonicalize: bool,
    args: &serde_json::Value,
) -> Option<ToolDisplayData> {
    let raw = args.get("file_path")?.as_str()?;
    let path = clamp_display_text(
        &format_started_path(cwd, session_home, allow_canonicalize, raw),
        MAX_DISPLAY_BYTES,
    );
    let preview = args
        .get("content")
        .and_then(serde_json::Value::as_str)
        .map(|content| clamp_display_text(content, MAX_DISPLAY_BYTES));
    Some(ToolDisplayData::Edit(EditDisplay {
        path,
        kind: EditKind::Create,
        prior_existence_unknown: false,
        hunks: Vec::new(),
        additions: 0,
        deletions: 0,
        line_count: None,
        preview,
    }))
}

fn edit_file_started(
    cwd: Option<&std::path::Path>,
    session_home: Option<&std::path::Path>,
    allow_canonicalize: bool,
    args: &serde_json::Value,
) -> Option<ToolDisplayData> {
    let raw = args.get("file_path")?.as_str()?;
    Some(ToolDisplayData::Edit(EditDisplay {
        path: clamp_display_text(
            &format_started_path(cwd, session_home, allow_canonicalize, raw),
            MAX_DISPLAY_BYTES,
        ),
        kind: EditKind::Update,
        prior_existence_unknown: false,
        hunks: Vec::new(),
        additions: 0,
        deletions: 0,
        line_count: None,
        preview: None,
    }))
}

fn task_started(name: &str, args: &serde_json::Value) -> Option<ToolDisplayData> {
    let ids = match name {
        "kill_task" => vec![args.get("task_id")?.as_str()?.to_string()],
        "get_task_output" => task_ids_from_args(args),
        _ => return None,
    };
    if ids.is_empty() {
        return None;
    }
    Some(ToolDisplayData::Task(TaskDisplay {
        tasks: ids
            .into_iter()
            .map(|id| TaskItem {
                id: clamp_display_text(&id, MAX_DISPLAY_BYTES),
                status: ToolDisplayStatus::Running,
                output: String::new(),
                output_truncated: false,
            })
            .collect(),
    }))
}

fn task_ids_from_args(args: &serde_json::Value) -> Vec<String> {
    if let Some(ids) = args.get("task_ids").and_then(serde_json::Value::as_array) {
        return ids
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_string)
            .collect();
    }
    args.get("task_id")
        .and_then(serde_json::Value::as_str)
        .map(|id| vec![id.to_string()])
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_unterminated_private_keys_after_complete_blocks() {
        let raw = "before -----BEGIN PRIVATE KEY-----\nQUJD\n-----END PRIVATE KEY-----\nnext -----BEGIN RSA PRIVATE KEY-----\nU0VDUkVU... [truncated]";
        let clean = redact_display_text(raw);
        assert_eq!(clean, "before [REDACTED]\nnext [REDACTED]");
        assert_eq!(redact_display_text(&clean), clean);
    }

    #[test]
    fn bash_started_display_keeps_command_from_arguments() {
        let args = serde_json::json!({"command": "printf '$HOME'"});
        let display = started_display("bash", &args).expect("bash display");
        assert!(matches!(
            display,
            ToolDisplayData::Execute(ExecuteDisplay { command, task_id: None, .. })
                if command == "printf '$HOME'"
        ));
    }

    #[test]
    fn unknown_tool_has_no_typed_started_display() {
        assert_eq!(started_display("future_tool", &serde_json::json!({})), None);
    }

    #[test]
    fn clamp_display_text_cuts_on_utf8_boundary() {
        let text = "ééé";
        let clamped = clamp_display_text(text, 3);
        assert_eq!(clamped, "é");
        assert!(clamped.is_char_boundary(clamped.len()));
    }

    #[test]
    fn malformed_started_args_return_none() {
        assert_eq!(started_display("bash", &serde_json::json!({})), None);
        assert_eq!(
            started_display("read_file", &serde_json::json!({"offset": 2})),
            None
        );
    }

    fn sample_mcp_display(version: u32) -> serde_json::Value {
        serde_json::json!({
            "type": "mcp",
            "data": {
                "version": version,
                "server": "docs",
                "tool": "search",
                "arguments_preview": "{\"q\":\"rust\"}",
                "arguments_truncated": false,
                "result_preview": "ok",
                "result_truncated": false,
                "result_unknown": false
            }
        })
    }

    fn sample_skill_display(version: u32) -> serde_json::Value {
        serde_json::json!({
            "type": "skill",
            "data": {
                "version": version,
                "name": "review",
                "source": "project",
                "base_directory": "/repo/.agents/skills/review",
                "args_preview": "--strict",
                "body_preview": "# Review",
                "body_truncated": false
            }
        })
    }

    #[test]
    fn mcp_and_skill_display_roundtrip_at_supported_version() {
        let mcp: ToolDisplayData = serde_json::from_value(sample_mcp_display(1)).unwrap();
        assert_eq!(
            mcp,
            ToolDisplayData::Mcp(McpDisplay {
                version: 1,
                server: "docs".into(),
                tool: "search".into(),
                arguments_preview: "{\"q\":\"rust\"}".into(),
                arguments_truncated: false,
                result_preview: "ok".into(),
                result_truncated: false,
                result_unknown: false,
            })
        );
        assert_eq!(serde_json::to_value(&mcp).unwrap(), sample_mcp_display(1));

        let skill: ToolDisplayData = serde_json::from_value(sample_skill_display(1)).unwrap();
        assert_eq!(
            skill,
            ToolDisplayData::Skill(SkillDisplay {
                version: 1,
                name: "review".into(),
                source: "project".into(),
                base_directory: "/repo/.agents/skills/review".into(),
                args_preview: "--strict".into(),
                body_preview: "# Review".into(),
                body_truncated: false,
            })
        );
        assert_eq!(
            serde_json::to_value(&skill).unwrap(),
            sample_skill_display(1)
        );
    }

    #[test]
    fn unknown_display_type_or_version_fails_parse_for_generic_fallback() {
        let unknown_type = serde_json::json!({
            "type": "future_tool",
            "data": { "version": 1 }
        });
        assert!(serde_json::from_value::<ToolDisplayData>(unknown_type).is_err());

        assert!(serde_json::from_value::<ToolDisplayData>(sample_mcp_display(2)).is_err());
        assert!(serde_json::from_value::<ToolDisplayData>(sample_skill_display(99)).is_err());
    }

    #[test]
    fn mcp_display_uses_origin_identity_and_omits_fingerprint() {
        let origin = ToolOrigin::Mcp {
            server: "docs".into(),
            tool: "search".into(),
            config_fingerprint: "secret-fingerprint".into(),
        };
        let args = serde_json::json!({"q": "rust"});
        let display = started_display_for(&origin, "docs__search", &args).expect("mcp display");
        match &display {
            ToolDisplayData::Mcp(mcp) => {
                assert_eq!(mcp.server, "docs");
                assert_eq!(mcp.tool, "search");
                assert!(mcp.arguments_preview.contains("rust"));
                assert!(!mcp.arguments_truncated);
                assert!(mcp.result_preview.is_empty());
                assert!(!mcp.result_unknown);
            }
            other => panic!("{other:?}"),
        }
        let encoded = serde_json::to_string(&display).unwrap();
        assert!(!encoded.contains("secret-fingerprint"), "{encoded}");
        assert!(!encoded.contains("headers"), "{encoded}");
        assert!(!encoded.contains("env"), "{encoded}");
        assert_eq!(
            mcp_header_summary("docs", "search", MCP_STATUS_RUNNING),
            "MCP · docs / search · running"
        );
        assert_eq!(
            started_display("docs__search", &args),
            None,
            "name with __ must not invent MCP identity"
        );
    }

    #[test]
    fn mcp_display_strips_ansi_osc_and_clamps_previews() {
        let server = "docs\x1b[31m";
        let tool = "search\x1b]8;;https://evil\x07";
        let huge = "x".repeat(MAX_DISPLAY_BYTES + 8);
        let args = serde_json::json!({"q": format!("\x1b[31m{huge}")});
        let display = mcp_display(
            server,
            tool,
            &args,
            Some(McpResultPreview {
                preview: format!("ok\x1b]0;title\x07{huge}"),
                truncated: false,
                unknown: true,
            }),
        );
        let ToolDisplayData::Mcp(mcp) = display else {
            panic!("expected mcp");
        };
        assert_eq!(mcp.server, "docs");
        assert_eq!(mcp.tool, "search");
        assert!(!mcp.arguments_preview.contains('\u{1b}'));
        assert!(!mcp.result_preview.contains('\u{1b}'));
        assert!(mcp.arguments_truncated);
        assert!(mcp.result_truncated);
        assert!(mcp.result_unknown);
        assert!(mcp.arguments_preview.len() <= MAX_DISPLAY_BYTES);
        assert!(mcp.result_preview.len() <= MAX_DISPLAY_BYTES);
        assert_eq!(mcp_status_label(InvocationOutcome::Cancelled), "cancelled");
        assert_eq!(mcp_status_label(InvocationOutcome::TimedOut), "timed out");
        assert_eq!(mcp_status_label(InvocationOutcome::Denied), "denied");
    }

    #[test]
    fn skill_display_started_summary_and_restore_clamp_controls() {
        let args = serde_json::json!({"name": "review", "args": "HEAD~1..HEAD"});
        let started = started_display("load_skill", &args).expect("skill started");
        match &started {
            ToolDisplayData::Skill(skill) => {
                assert_eq!(skill.name, "review");
                assert_eq!(skill.args_preview, "HEAD~1..HEAD");
                assert!(skill.body_preview.is_empty());
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(skill_header_summary("review", ""), "Skill review");
        assert_eq!(
            skill_header_summary("review", SKILL_STATUS_LOADING),
            "Skill review  loading"
        );
        assert_eq!(skill_status_label(InvocationOutcome::Succeeded), "");

        let dirty = SkillDisplay {
            version: 1,
            name: "review\u{001b}[31m".into(),
            source: "project".into(),
            base_directory: "/repo/\u{0007}skills/review".into(),
            args_preview: "src\u{001b}]8;;x\u{0007}".into(),
            body_preview: format!("ok\u{001b}[0m{}", "B".repeat(MAX_DISPLAY_BYTES + 8)),
            body_truncated: false,
        };
        let ToolDisplayData::Skill(clean) =
            sanitize_restored_display(ToolDisplayData::Skill(dirty))
        else {
            panic!("expected skill");
        };
        assert_eq!(clean.name, "review");
        assert!(!clean.args_preview.contains('\u{1b}'));
        assert!(!clean.body_preview.contains('\u{1b}'));
        assert!(clean.body_truncated);
        assert!(clean.body_preview.len() <= MAX_DISPLAY_BYTES);
    }

    #[cfg(unix)]
    #[test]
    fn started_display_with_mode_disables_host_symlink_collapse_for_remote() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let link = dir.path().join("link");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let target = real.join("a.rs").to_string_lossy().into_owned();
        let args = serde_json::json!({"file_path": target, "old_string": "x", "new_string": "y"});

        let Some(ToolDisplayData::Edit(remote_edit)) =
            started_display_with_home_and_mode(&link, None, false, "edit_file", &args)
        else {
            panic!("expected edit display");
        };
        assert!(
            remote_edit.path.ends_with("/real/a.rs"),
            "remote started display must stay lexical: {}",
            remote_edit.path
        );

        let Some(ToolDisplayData::Edit(local_edit)) =
            started_display_with_home_and_mode(&link, None, true, "edit_file", &args)
        else {
            panic!("expected local edit display");
        };
        assert_eq!(local_edit.path, "a.rs");
    }
}
