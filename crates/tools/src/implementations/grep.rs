use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::backends::{DirectoryEntryKind, TextSnapshot};
use crate::paths::resolve_path;
use crate::schema::IntegerSchema;
use crate::tool::{permission_denied, Tool, ToolContext, ToolRunResult};
use crate::{
    clamp_display_text, SearchDisplay, SearchGroup, SearchLine, SearchLineKind, ToolDisplayData,
    MAX_DISPLAY_BYTES,
};

const CONTENT_LINE_DEFAULT: usize = 200;
const CONTENT_LINE_LIMIT: usize = 2_000;
const MAX_CHARS_PER_LINE: usize = 1_000;
const GREP_TIMEOUT: Duration = Duration::from_secs(20);
const STDERR_BYTE_LIMIT: usize = 64 * 1024;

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
        rename = "-B",
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_usize"
    )]
    #[schemars(
        rename = "-B",
        with = "IntegerSchema",
        description = "Number of lines to show before each match (rg -B)."
    )]
    pub before_context: Option<usize>,
    #[serde(
        rename = "-A",
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_usize"
    )]
    #[schemars(
        rename = "-A",
        with = "IntegerSchema",
        description = "Number of lines to show after each match (rg -A)."
    )]
    pub after_context: Option<usize>,
    #[serde(
        rename = "-C",
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_usize"
    )]
    #[schemars(
        rename = "-C",
        with = "IntegerSchema",
        description = "Number of lines to show before and after each match (rg -C)."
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
        description = "Limit output to first N lines, equivalent to \"| head -N\". Defaults to 200 lines, max 2000."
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

#[async_trait]
impl Tool for GrepTool {
    type Args = GrepArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "grep"
    }

    fn description(&self) -> &'static str {
        "Search file contents with regular expressions (ripgrep).\n\n\
         - Full regex syntax, so escape literal special characters: `functionCall\\(`, or `interface\\{\\}` to find interface{} in Go.\n\
         - Pass pattern as a raw regex string — no surrounding quotes.\n\
         - Respects .gitignore unless you pass a broad glob like '--glob *'.\n\
         - Only filter by 'type' or 'glob' when you are sure of the file type; import paths may not match source file types (.js vs .ts).\n\
         - Output is ripgrep-style: ':' marks match lines, '-' marks context lines, grouped by file. Large results are capped and report \"at least\" counts."
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let root = match args.path.as_deref() {
            Some(path) => resolve_path(&ctx.cwd, path),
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
        let meta = match std::fs::symlink_metadata(&root) {
            Ok(meta) => meta,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return ToolRunResult::new(
                    false,
                    format!("path not found: {}", root.display()),
                    "grep failed",
                );
            }
            Err(err) => {
                return ToolRunResult::new(
                    false,
                    format!("Error calling tool: {err}"),
                    "grep failed",
                );
            }
        };
        if meta.file_type().is_symlink() {
            return no_matches();
        }

        let head_limit = effective_head_limit(&args);
        let stdin_file = if meta.is_file() {
            match open_search_file(ctx, &root) {
                Ok(file) => Some(file),
                Err(err) if is_nofollow_open_err(&err) => return no_matches(),
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    return ToolRunResult::new(
                        false,
                        format!("path not found: {}", root.display()),
                        "grep failed",
                    );
                }
                Err(err) => {
                    return ToolRunResult::new(
                        false,
                        format!("Error calling tool: {err}"),
                        "grep failed",
                    );
                }
            }
        } else {
            None
        };
        let stdin_label = stdin_file.as_ref().map(|_| {
            args.path
                .clone()
                .unwrap_or_else(|| search_arg(&ctx.cwd, &root, args.path.as_deref()))
        });

        let mut cmd = Command::new(rg_path());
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
            .arg(head_limit.to_string());
        if args.case_insensitive {
            cmd.arg("--ignore-case");
        }
        if let Some(glob) = args.glob.as_deref().filter(|g| !g.is_empty()) {
            cmd.arg("--glob").arg(glob);
        }
        if let Some(guard) = ctx.read_guard.as_ref() {
            for deny in guard.blocked_read_globs(&ctx.read_phase) {
                for deny in ripgrep_deny_globs(&deny, &ctx.cwd, &root) {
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
        if let Some(c) = args.context.filter(|c| *c > 0) {
            cmd.arg("-C").arg(c.to_string());
        }
        if let Some(b) = args.before_context.filter(|b| *b > 0) {
            cmd.arg("-B").arg(b.to_string());
        }
        if let Some(a) = args.after_context.filter(|a| *a > 0) {
            cmd.arg("-A").arg(a.to_string());
        }
        cmd.arg("-e").arg(&args.pattern);
        cmd.arg("--");
        if let Some(file) = stdin_file {
            cmd.arg("-");
            cmd.stdin(Stdio::from(file));
        } else {
            cmd.arg(search_arg(&ctx.cwd, &root, args.path.as_deref()));
            cmd.stdin(Stdio::null());
        }
        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return ToolRunResult::new(false, "rg not found; install ripgrep", "grep failed");
            }
            Err(err) => {
                return ToolRunResult::new(
                    false,
                    format!("Error calling tool: {err}"),
                    "grep failed",
                );
            }
        };

        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();
        let max_stdout_bytes = head_limit.saturating_mul(2048).max(4096);
        let (capped_tx, capped_rx) = tokio::sync::oneshot::channel::<()>();
        let stdout_task = tokio::spawn(async move {
            let (buf, capped) = if let Some(mut pipe) = stdout_pipe.take() {
                read_capped(&mut pipe, max_stdout_bytes, head_limit).await
            } else {
                (Vec::new(), false)
            };
            if capped {
                let _ = capped_tx.send(());
            }
            (buf, capped)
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

        let status = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => {
                let _ = child.start_kill();
                stdout_abort.abort();
                stderr_abort.abort();
                let _ = child.wait().await;
                return ToolRunResult::new(false, "grep cancelled", "grep cancelled");
            }
            _ = tokio::time::sleep(GREP_TIMEOUT) => {
                let _ = child.start_kill();
                stdout_abort.abort();
                stderr_abort.abort();
                let _ = child.wait().await;
                return ToolRunResult::new(
                    false,
                    format!(
                        "Ripgrep search timed out after {} seconds. \
                         The search may have matched files but did not complete in time. \
                         Try searching a more specific path or pattern.",
                        GREP_TIMEOUT.as_secs()
                    ),
                    "grep failed",
                );
            }
            _ = capped_rx => {
                let _ = child.start_kill();
                child.wait().await
            }
            status = child.wait() => status,
        };

        let status = match status {
            Ok(status) => status,
            Err(err) => {
                return ToolRunResult::new(
                    false,
                    format!("Error calling tool: {err}"),
                    "grep failed",
                );
            }
        };
        let (stdout, read_capped) = stdout_task.await.unwrap_or_default();
        let stderr = stderr_task.await.unwrap_or_default();
        let mut stdout = String::from_utf8_lossy(&stdout).into_owned();
        if let Some(label) = stdin_label.as_deref() {
            stdout = relabel_stdin(&stdout, label);
        }
        let stderr = String::from_utf8_lossy(&stderr);
        let code = status.code().unwrap_or(-1);
        if (code == 1 && stdout.is_empty())
            || (code == 2 && stderr.contains("No files were searched"))
        {
            return no_matches();
        }
        if !read_capped && code == 2 {
            return ToolRunResult::new(
                false,
                format!("Error calling tool: {} (exit 2)", stderr.trim()),
                "grep failed",
            );
        }
        if !read_capped && code != 0 && code != 1 {
            return ToolRunResult::new(
                false,
                format!("Error calling tool: unknown error (exit {code})"),
                "grep failed",
            );
        }

        let (prompt_text, match_count, truncated) =
            format_content_output(&stdout, head_limit, read_capped);
        let summary = if truncated {
            format!("{match_count} matches (truncated)")
        } else {
            format!("{match_count} matches")
        };
        let scope = args.path.as_deref().or(args.glob.as_deref()).unwrap_or(".");
        ToolRunResult::new(true, prompt_text, summary).with_display(ToolDisplayData::Search(
            SearchDisplay {
                pattern: clamp_display_text(&args.pattern, MAX_DISPLAY_BYTES),
                scope: clamp_display_text(scope, MAX_DISPLAY_BYTES),
                groups: parse_search_groups(
                    &stdout,
                    head_limit,
                    &args.pattern,
                    args.case_insensitive,
                    args.multiline,
                ),
                truncated,
            },
        ))
    }
}

fn no_matches() -> ToolRunResult {
    ToolRunResult::new(true, "No matches found", "0 matches")
}

async fn grep_via_backend(ctx: &ToolContext, args: &GrepArgs, root: &Path) -> ToolRunResult {
    let pattern = if args.case_insensitive {
        format!("(?i){}", args.pattern)
    } else {
        args.pattern.clone()
    };
    let regex = match regex::Regex::new(&pattern) {
        Ok(regex) => regex,
        Err(err) => {
            return ToolRunResult::new(false, format!("Error calling tool: {err}"), "grep failed");
        }
    };
    let head_limit = effective_head_limit(args);
    let mut files = Vec::new();
    if let Err(err) = collect_backend_files(ctx, root, &mut files).await {
        return ToolRunResult::new(false, format!("Error calling tool: {err}"), "grep failed");
    }
    let mut lines = Vec::new();
    for file in files {
        if lines.len() >= head_limit {
            break;
        }
        if let Some(glob) = args.glob.as_deref().filter(|glob| !glob.is_empty()) {
            let name = file
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            if !glob_match(glob, name) && !glob_match(glob, &file.display().to_string()) {
                continue;
            }
        }
        let text = match ctx.read_text_snapshot(&file).await {
            Ok(TextSnapshot::Present { text, .. }) => text,
            _ => continue,
        };
        for (index, line) in text.lines().enumerate() {
            if regex.is_match(line) {
                lines.push(format!("{}:{}:{line}", file.display(), index + 1));
                if lines.len() >= head_limit {
                    break;
                }
            }
        }
    }
    if lines.is_empty() {
        return no_matches();
    }
    let truncated = lines.len() >= head_limit;
    let match_count = lines.len();
    let prompt_text = lines.join("\n");
    let summary = if truncated {
        format!("{match_count} matches (truncated)")
    } else {
        format!("{match_count} matches")
    };
    ToolRunResult::new(true, prompt_text, summary)
}

fn glob_match(glob: &str, name: &str) -> bool {
    if glob.contains('*') {
        let pattern = glob.replace('.', "\\.").replace('*', ".*");
        regex::Regex::new(&format!("^{pattern}$"))
            .map(|regex| regex.is_match(name))
            .unwrap_or(false)
    } else {
        name.ends_with(glob)
    }
}

async fn collect_backend_files(
    ctx: &ToolContext,
    root: &Path,
    files: &mut Vec<PathBuf>,
) -> Result<(), String> {
    match ctx.read_text_snapshot(root).await {
        Ok(TextSnapshot::Present { .. }) => {
            files.push(root.to_path_buf());
            return Ok(());
        }
        Ok(TextSnapshot::Missing) => {}
        Err(err) if err.kind() == crate::BackendErrorKind::NotFound => {}
        Err(_) => {}
    }
    let entries = ctx
        .list_backend_dir(root)
        .await
        .map_err(|err| err.to_string())?;
    for entry in entries {
        if ctx
            .read_guard
            .as_ref()
            .is_some_and(|guard| guard.blocks_read(&entry.path, &ctx.read_phase))
        {
            continue;
        }
        match entry.kind {
            DirectoryEntryKind::Directory => {
                Box::pin(collect_backend_files(ctx, &entry.path, files)).await?;
            }
            DirectoryEntryKind::File => files.push(entry.path),
            DirectoryEntryKind::Symlink => {}
        }
    }
    Ok(())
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

fn search_arg(cwd: &Path, root: &Path, raw: Option<&str>) -> String {
    if let Some(raw) = raw {
        return raw.to_string();
    }
    root.strip_prefix(cwd)
        .ok()
        .filter(|rel| !rel.as_os_str().is_empty())
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|| ".".into())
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

fn is_match_line(line: &str) -> bool {
    numbered_separator(line) == Some(':')
}

fn numbered_separator(line: &str) -> Option<char> {
    let trimmed = line.trim_start();
    let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    match trimmed.as_bytes().get(digits).copied() {
        Some(b':') => Some(':'),
        Some(b'-') => Some('-'),
        _ => None,
    }
}

fn trim_line(line: &str) -> String {
    if line.chars().count() > MAX_CHARS_PER_LINE {
        let mut trimmed: String = line.chars().take(MAX_CHARS_PER_LINE).collect();
        trimmed.push('…');
        trimmed
    } else {
        line.to_string()
    }
}

fn format_content_output(
    stdout: &str,
    head_limit: usize,
    force_truncated: bool,
) -> (String, usize, bool) {
    let (lines, truncated) = content_lines(stdout, head_limit, force_truncated);
    if lines.iter().all(|line| line.is_empty()) {
        return ("No matches found".into(), 0, false);
    }
    let match_count = lines.iter().filter(|line| is_match_line(line)).count();
    let at_least = if truncated { "at least " } else { "" };
    let mut out = vec![format!("Found {at_least}{match_count} matching lines")];
    out.extend(lines);
    (out.join("\n"), match_count, truncated)
}

fn content_lines(stdout: &str, head_limit: usize, force_truncated: bool) -> (Vec<String>, bool) {
    let mut lines: Vec<String> = stdout.lines().map(trim_line).collect();
    let mut truncated = force_truncated;
    if lines.len() > head_limit {
        truncated = true;
        lines.truncate(head_limit);
    }
    (lines, truncated)
}

fn parse_search_groups(
    stdout: &str,
    head_limit: usize,
    pattern: &str,
    case_insensitive: bool,
    multiline: bool,
) -> Vec<SearchGroup> {
    let (lines, _) = content_lines(stdout, head_limit, false);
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

    #[test]
    fn parse_search_groups_keeps_date_prefixed_heading_as_path() {
        let groups = parse_search_groups(
            "2026-09-03-note.md\n2-before\n3:needle\nplain.rs\n1:needle\n",
            200,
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
        let groups = parse_search_groups("123-README\n1:needle\n", 200, "needle", false, false);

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
        let props = schema["properties"].as_object().expect("properties");
        for key in [
            "pattern",
            "path",
            "glob",
            "-B",
            "-A",
            "-C",
            "-i",
            "type",
            "head_limit",
            "multiline",
        ] {
            assert!(props.contains_key(key), "missing {key} in {schema}");
        }
        assert!(!props.contains_key("output_mode"));
        for key in ["-B", "-A", "-C", "head_limit"] {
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
    fn grep_args_accept_string_integers() {
        let args: GrepArgs = serde_json::from_value(serde_json::json!({
            "pattern": "x",
            "-B": "3",
            "-A": "2",
            "-C": "1",
            "head_limit": "10"
        }))
        .unwrap();
        assert_eq!(args.before_context, Some(3));
        assert_eq!(args.after_context, Some(2));
        assert_eq!(args.context, Some(1));
        assert_eq!(args.head_limit, Some(10));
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
            read_guard: Some(read_guard.clone()),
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
                    target_directory: ".".into(),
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
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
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
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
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
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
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
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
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
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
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
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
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
}
