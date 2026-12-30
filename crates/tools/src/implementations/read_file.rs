#[cfg(test)]
use std::io::Read;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::paths::resolve_session_path;
use crate::schema::IntegerSchema;
use crate::tool::{permission_denied, ClassifierProjection, Tool, ToolContext, ToolRunResult};
use crate::{clamp_display_text, ReadDisplay, ToolDisplayData, MAX_DISPLAY_BYTES};

fn schema_default_offset() -> Option<i64> {
    Some(1)
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadFileArgs {
    #[schemars(description = "Workspace-relative or absolute file path.")]
    pub file_path: String,
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_i64"
    )]
    #[schemars(
        with = "IntegerSchema",
        default = "schema_default_offset",
        description = "First line (1-based, negative from end). Ignored for images."
    )]
    pub offset: Option<i64>,
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_usize"
    )]
    #[schemars(
        with = "IntegerSchema",
        description = "Maximum lines to read (default 1000)."
    )]
    pub limit: Option<usize>,
}

pub const DEFAULT_READ_LINE_LIMIT: usize = 1000;

impl ReadFileArgs {
    /// The zero-based half-open line selection, also used to validate replay.
    pub fn line_range(&self, total: usize) -> std::ops::Range<usize> {
        let start = match self.offset.unwrap_or(1) {
            n if n < 0 => total.saturating_sub(n.unsigned_abs() as usize),
            n => (n as usize).saturating_sub(1),
        }
        .min(total);
        start
            ..start
                .saturating_add(self.limit.unwrap_or(DEFAULT_READ_LINE_LIMIT))
                .min(total)
    }
}

pub struct ReadFileTool;

#[async_trait]
impl Tool for ReadFileTool {
    type Args = ReadFileArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "read_file"
    }

    fn search_hint(&self) -> &'static str {
        "read view cat file contents lines"
    }

    fn description(&self) -> &'static str {
        "Read a UTF-8 text file (as LINE|CONTENT) or view a PNG, JPEG, GIF, or WebP image. \
         Output is truncated to 1000 lines or 16KB (16384 bytes) by default; use offset and limit to read further."
    }

    fn classifier_input(&self, args: &Self::Args) -> String {
        self.classifier_projection(args).text
    }

    fn classifier_projection(&self, args: &Self::Args) -> ClassifierProjection {
        let file_path = crate::classifier_input::redact_and_bound(
            &args.file_path,
            crate::classifier_input::MAX_STRING_CHARS,
        );
        let mut obj = serde_json::Map::new();
        obj.insert(
            "file_path".into(),
            serde_json::Value::String(file_path.text),
        );
        if let Some(offset) = args.offset {
            obj.insert("offset".into(), serde_json::json!(offset));
        }
        if let Some(limit) = args.limit {
            obj.insert("limit".into(), serde_json::json!(limit));
        }
        ClassifierProjection {
            text: serde_json::Value::Object(obj).to_string(),
            truncated: file_path.truncated,
        }
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let path = resolve_session_path(&ctx.cwd, ctx.home_dir.as_deref(), &args.file_path);
        if ctx
            .read_guard
            .as_ref()
            .is_some_and(|g| g.blocks_read(&path, &ctx.read_phase))
        {
            let display_path = ctx.format_display_path(&path);
            let mut res = permission_denied("");
            res.summary = crate::path_failure_summary(&display_path, "permission denied");
            return res;
        }
        if let Some(observer) = ctx.snapshot.as_ref() {
            let _ =
                observer.capture_read_with_home(&ctx.cwd, ctx.home_dir.as_deref(), &args.file_path);
        }
        let bytes = match ctx.read_binary_snapshot(&path).await {
            Ok(bytes) => bytes,
            // A client text file has no binary proof. Read the same backend's
            // text, which is the unsaved editor buffer when the client offers it.
            Err(err) if err.kind() == crate::BackendErrorKind::Cancelled => {
                let display_path = ctx.format_display_path(&path);
                return ToolRunResult::from_outcome(
                    protocol::InvocationOutcome::Cancelled,
                    "cancelled",
                    crate::path_failure_summary(&display_path, "cancelled"),
                );
            }
            Err(err) if err.kind() == crate::BackendErrorKind::Unsupported => {
                match ctx.read_text_snapshot(&path).await {
                    Ok(crate::TextSnapshot::Present { text, .. }) => text.into_bytes(),
                    Ok(crate::TextSnapshot::Missing) => {
                        return failed_read(
                            ctx,
                            &path,
                            std::io::Error::new(std::io::ErrorKind::NotFound, "file not found"),
                        );
                    }
                    Err(err) if err.kind() == crate::BackendErrorKind::Cancelled => {
                        let display_path = ctx.format_display_path(&path);
                        return ToolRunResult::from_outcome(
                            protocol::InvocationOutcome::Cancelled,
                            "cancelled",
                            crate::path_failure_summary(&display_path, "cancelled"),
                        );
                    }
                    Err(err) => {
                        return failed_read(ctx, &path, std::io::Error::other(err.user_message()));
                    }
                }
            }
            Err(err) => return failed_read(ctx, &path, std::io::Error::other(err.user_message())),
        };
        if image_magic(&bytes) {
            return image_read_result(ctx, &path, &bytes);
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            let path = ctx.format_display_path(&path);
            let message = format!(
                "\"{path}\" is not a supported UTF-8 text file. Use a tool for its file format."
            );
            let summary = crate::path_failure_summary(&path, "not UTF-8 text");
            return ToolRunResult::new(false, message, summary);
        };
        text_read_result(ctx, &args, &path, text)
    }
}

fn failed_read(ctx: &ToolContext, path: &std::path::Path, err: std::io::Error) -> ToolRunResult {
    let display_path = ctx.format_display_path(path);
    let reason = err.to_string();
    ToolRunResult::new(
        false,
        format!("failed to read {display_path}: {reason}"),
        crate::path_failure_summary(&display_path, &reason),
    )
}

fn text_read_result(
    ctx: &ToolContext,
    args: &ReadFileArgs,
    path: &std::path::Path,
    text: &str,
) -> ToolRunResult {
    let display_path = ctx.format_display_path(path);
    let local_command_path = ctx
        .is_local_native_file_io()
        .then(|| crate::paths::format_session_display_path(&ctx.cwd, None, path));
    let lines: Vec<_> = text.lines().collect();
    let total = lines.len();
    let std::ops::Range { start, end } = args.line_range(total);
    let (prompt_text, content, last_shown, truncated) = render_lines(
        &lines[start..end],
        start + 1,
        total,
        args.limit.is_some(),
        local_command_path.as_deref(),
    );
    let range = if start < end && last_shown > start {
        format!("{}-{last_shown}", start + 1)
    } else {
        "0".to_string()
    };
    let start_line = if start < end { start + 1 } else { 0 };
    let result = ToolRunResult::new(
        true,
        prompt_text,
        format!("{display_path} ({range} of {total})"),
    )
    .with_display(ToolDisplayData::Read(ReadDisplay {
        path: clamp_display_text(&display_path, MAX_DISPLAY_BYTES),
        start_line,
        total_lines: total,
        content,
        truncated,
    }));
    with_read_proof(
        ctx,
        path,
        text,
        (start < end).then_some(start + 1..=end),
        result,
    )
}

/// Format the continuation footer for `read_file` and replay verification.
pub fn continuation_notice(first: usize, last: usize, total: usize, user_limited: bool) -> String {
    if user_limited && last < total {
        let remaining = total - last;
        let noun = if remaining == 1 { "line" } else { "lines" };
        format!(
            "[{remaining} more {noun} in file. Use offset={} to continue.]",
            last + 1
        )
    } else {
        format!(
            "[Showing lines {first}-{last} of {total}. Use offset={} to continue.]",
            last + 1
        )
    }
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

fn shell_quote_path(path: &str) -> String {
    if path.is_empty() || path.len() > 512 || path.contains(['\n', '\r']) {
        return "<file>".to_string();
    }
    let safe = if path.starts_with('/') || path.starts_with("./") || path.starts_with("../") {
        std::borrow::Cow::Borrowed(path)
    } else {
        std::borrow::Cow::Owned(format!("./{path}"))
    };
    format!("'{}'", safe.replace('\'', "'\\''"))
}

fn single_line_notice(
    line_no: usize,
    line_bytes: usize,
    total: usize,
    local_command_path: Option<&str>,
    next_byte: usize,
    budget_tight_for_notice: bool,
) -> String {
    let size = format_byte_size(line_bytes);
    let limit_kb = format_byte_size(MAX_DISPLAY_BYTES);
    let header = if budget_tight_for_notice {
        format!(
            "Line {line_no} is {size}, truncated to leave room for notice within {limit_kb} ({MAX_DISPLAY_BYTES} bytes) limit."
        )
    } else {
        format!("Line {line_no} is {size}, exceeds {limit_kb} ({MAX_DISPLAY_BYTES} bytes) limit.")
    };
    let more = if line_no < total {
        format!(" Use offset={} for remaining lines.", line_no + 1)
    } else {
        String::new()
    };
    match local_command_path {
        Some(command_path) => {
            let quoted = shell_quote_path(command_path);
            format!(
                "\n[{header} Use bash: sed -n '{line_no}p' {quoted} | tail -c +{next_byte} | head -c {MAX_DISPLAY_BYTES} \
                 (if bash is unavailable, the rest of this line cannot be read; note this truncation in your response).{more}]"
            )
        }
        None => format!(
            "\n[{header} The rest of this line cannot be read via read_file on a non-local file backend; \
             note this truncation in your response.{more}]"
        ),
    }
}

fn render_single_line_truncated(
    numbered: &mut String,
    raw: &mut String,
    idx: usize,
    number: usize,
    line: &str,
    fixed_notice: Option<&str>,
    notice_params: Option<(usize, Option<&str>, bool)>,
) {
    let probe_notice;
    let max_notice_len = match (fixed_notice, notice_params) {
        (Some(n), _) => n.len(),
        (None, Some((total, local_command_path, tight))) => {
            probe_notice = single_line_notice(
                number,
                line.len(),
                total,
                local_command_path,
                MAX_DISPLAY_BYTES + 1,
                tight,
            );
            probe_notice.len()
        }
        (None, None) => 0,
    };
    let content_budget = MAX_DISPLAY_BYTES.saturating_sub(max_notice_len);
    if idx != 0 {
        numbered.push('\n');
    }
    numbered.push_str(&format!("{number}|"));
    let slice_budget = content_budget.saturating_sub(numbered.len());
    let end = crate::paths::floor_char_boundary(line, slice_budget);
    numbered.push_str(&line[..end]);
    if raw.len() <= MAX_DISPLAY_BYTES {
        if idx != 0 {
            raw.push('\n');
        }
        raw.push_str(&line[..end]);
    }
    if let Some(notice) = fixed_notice {
        numbered.push_str(notice);
    } else if let Some((total, local_command_path, tight)) = notice_params {
        let notice = single_line_notice(
            number,
            line.len(),
            total,
            local_command_path,
            end + 1,
            tight,
        );
        numbered.push_str(&notice);
    }
    let raw_end = crate::paths::floor_char_boundary(raw, MAX_DISPLAY_BYTES);
    raw.truncate(raw_end);
}

fn render_lines(
    lines: &[&str],
    first: usize,
    total: usize,
    user_limited: bool,
    local_command_path: Option<&str>,
) -> (String, String, usize, bool) {
    if lines.is_empty() {
        return (String::new(), String::new(), 0, false);
    }

    let mut numbered = String::new();
    let mut raw = String::new();
    let mut numbered_ends = Vec::with_capacity(lines.len());
    let mut raw_ends = Vec::with_capacity(lines.len());

    for (idx, line) in lines.iter().enumerate() {
        let number = first + idx;
        let prefix = format!("{number}|");
        let sep = usize::from(idx != 0);
        if prefix.len() + line.len() > MAX_DISPLAY_BYTES {
            let probe = single_line_notice(
                number,
                line.len(),
                total,
                local_command_path,
                MAX_DISPLAY_BYTES + 1,
                false,
            );
            let content_budget = MAX_DISPLAY_BYTES.saturating_sub(probe.len());
            if idx == 0 || content_budget.saturating_sub(numbered.len() + sep + prefix.len()) >= 64
            {
                render_single_line_truncated(
                    &mut numbered,
                    &mut raw,
                    idx,
                    number,
                    line,
                    None,
                    Some((total, local_command_path, false)),
                );
                return (numbered, raw, number, true);
            }
            break;
        }
        if numbered.len() + sep + prefix.len() + line.len() > MAX_DISPLAY_BYTES {
            break;
        }
        if idx != 0 {
            numbered.push('\n');
        }
        numbered.push_str(&prefix);
        numbered.push_str(line);
        numbered_ends.push(numbered.len());
        if raw.len() <= MAX_DISPLAY_BYTES {
            if idx != 0 {
                raw.push('\n');
            }
            raw.push_str(line);
        }
        raw_ends.push(raw.len());
    }

    let mut shown_count = numbered_ends.len();
    let selected_end = first + lines.len() - 1;
    if shown_count == lines.len() {
        if selected_end >= total {
            let raw_end = crate::paths::floor_char_boundary(&raw, MAX_DISPLAY_BYTES);
            raw.truncate(raw_end);
            return (numbered, raw, selected_end, false);
        }
        let footer = continuation_notice(first, selected_end, total, user_limited);
        if numbered.len() + 1 + footer.len() <= MAX_DISPLAY_BYTES {
            numbered.push('\n');
            numbered.push_str(&footer);
            let raw_end = crate::paths::floor_char_boundary(&raw, MAX_DISPLAY_BYTES);
            raw.truncate(raw_end);
            return (numbered, raw, selected_end, false);
        }
    }

    while shown_count > 0 {
        let last = first + shown_count - 1;
        let footer = continuation_notice(first, last, total, false);
        if numbered_ends[shown_count - 1] + 1 + footer.len() <= MAX_DISPLAY_BYTES {
            numbered.truncate(numbered_ends[shown_count - 1]);
            numbered.push('\n');
            numbered.push_str(&footer);
            let raw_cap = raw_ends[shown_count - 1].min(MAX_DISPLAY_BYTES);
            let raw_end = crate::paths::floor_char_boundary(&raw, raw_cap);
            raw.truncate(raw_end);
            return (numbered, raw, last, true);
        }
        shown_count -= 1;
    }

    // Even line `first` alone plus a continuation notice could not fit.
    numbered.clear();
    raw.clear();
    let limit_kb = format_byte_size(MAX_DISPLAY_BYTES);
    if lines[0].len() > MAX_DISPLAY_BYTES {
        render_single_line_truncated(
            &mut numbered,
            &mut raw,
            0,
            first,
            lines[0],
            None,
            Some((total, local_command_path, false)),
        );
    } else if first < total {
        render_single_line_truncated(
            &mut numbered,
            &mut raw,
            0,
            first,
            lines[0],
            None,
            Some((total, local_command_path, true)),
        );
    } else {
        let notice = format!(
            "\n[Line {first} is {} and with prefix reaches {limit_kb} ({MAX_DISPLAY_BYTES} bytes) limit.]",
            format_byte_size(lines[0].len()),
        );
        render_single_line_truncated(
            &mut numbered,
            &mut raw,
            0,
            first,
            lines[0],
            Some(&notice),
            None,
        );
    }
    (numbered, raw, first, true)
}

fn with_read_proof(
    ctx: &ToolContext,
    path: &std::path::Path,
    text: &str,
    covered_range: Option<std::ops::RangeInclusive<usize>>,
    result: ToolRunResult,
) -> ToolRunResult {
    if !text.is_empty() && covered_range.is_none() {
        return result;
    }
    let Some(key) = ctx.file_read_key(path) else {
        return result;
    };
    let Some(ToolDisplayData::Read(display)) = &result.display else {
        return result;
    };
    let digest = crate::file_read_digest(text);
    // Match the shell's final ToolResultItem.content. A pre-clipped long line
    // is already within budget, but still counts as truncated for replay.
    let clipped = (result.prompt_text.len() > MAX_DISPLAY_BYTES)
        .then(|| crate::truncate_head_tail(&result.prompt_text, MAX_DISPLAY_BYTES));
    let truncated_for_context = display.truncated || clipped.is_some();
    let display_digest = numbered_digest(
        digest,
        display.total_lines,
        covered_range.as_ref(),
        truncated_for_context,
        clipped.as_deref().unwrap_or(&result.prompt_text),
    );
    let proof = crate::FileReadEvidence::Read {
        key,
        digest,
        total_lines: display.total_lines,
        covered_range,
        truncated_for_context,
        raw_digest: None,
        raw_len: None,
        byte_range: None,
        display_digest: Some(display_digest),
    };
    result.with_file_read_evidence(Some(proof))
}

fn numbered_digest(
    digest: [u8; 32],
    total_lines: usize,
    range: Option<&std::ops::RangeInclusive<usize>>,
    truncated: bool,
    content: &str,
) -> [u8; 32] {
    let mut hash = Sha256::new()
        .chain_update(b"read_file:numbered:v1")
        .chain_update(digest)
        .chain_update([u8::from(truncated), u8::from(range.is_some())]);
    let (start, end) = range.map_or((0, 0), |r| (*r.start(), *r.end()));
    for n in [total_lines, start, end] {
        hash.update((n as u64).to_le_bytes());
    }
    hash.chain_update(content).finalize().into()
}

// Older numbered reads also bound the raw snapshot and byte coordinates.
fn page_digest(
    digest: [u8; 32],
    raw: [u8; 32],
    len: usize,
    lines: usize,
    span: &std::ops::Range<usize>,
    content: &str,
) -> [u8; 32] {
    let mut hash = Sha256::new().chain_update(digest).chain_update(raw);
    for n in [len, lines, span.start, span.end] {
        hash.update((n as u64).to_le_bytes());
    }
    hash.chain_update(content).finalize().into()
}

impl crate::FileReadEvidence {
    /// Verify the retained model-visible text before admitting a numbered read.
    pub fn matches_read_content(&self, content: &str) -> bool {
        let Self::Read {
            digest,
            total_lines,
            covered_range,
            raw_digest,
            raw_len,
            byte_range,
            display_digest,
            truncated_for_context,
            ..
        } = self
        else {
            return false;
        };
        match (raw_digest, raw_len, byte_range, display_digest) {
            (None, None, None, Some(expected)) => {
                *expected
                    == numbered_digest(
                        *digest,
                        *total_lines,
                        covered_range.as_ref(),
                        *truncated_for_context,
                        content,
                    )
            }
            (None, None, None, None) => true, // Legacy numbered reads.
            (Some(_), Some(_), None, None) => *truncated_for_context,
            (Some(raw), Some(len), Some(span), Some(expected)) => {
                !truncated_for_context
                    && content.len() <= MAX_DISPLAY_BYTES
                    && span.start <= span.end
                    && span.end <= *len
                    && *expected == page_digest(*digest, *raw, *len, *total_lines, span, content)
            }
            _ => false,
        }
    }
}

fn image_read_result(ctx: &ToolContext, path: &std::path::Path, bytes: &[u8]) -> ToolRunResult {
    let display_path = ctx.format_display_path(path);
    let fitted = match protocol::fit_image(bytes) {
        Ok(fitted) => fitted,
        Err(message) => {
            let summary = crate::path_failure_summary(&display_path, message);
            return ToolRunResult::new(false, message, summary);
        }
    };
    let prompt_text = format!(
        "{} {}x{}\n{display_path}",
        fitted.mime, fitted.decoded_width, fitted.decoded_height
    );
    let summary = format!("{display_path} (image)");
    match ctx.image_store.as_ref() {
        None => {
            let omitted = format!("{prompt_text}\n[omitted image: image storage unavailable]");
            image_success(omitted, summary, &display_path, Vec::new())
        }
        Some(store) => match store.store_fitted(&fitted) {
            Ok(stored) => {
                let images = vec![protocol::ImageRef::path(
                    stored.to_string_lossy().into_owned(),
                )];
                image_success(prompt_text, summary, &display_path, images)
            }
            Err(message) => {
                let summary = crate::path_failure_summary(&display_path, &message);
                ToolRunResult::new(false, message, summary)
            }
        },
    }
}

fn image_success(
    prompt_text: String,
    summary: String,
    display_path: &str,
    images: Vec<protocol::ImageRef>,
) -> ToolRunResult {
    let content = prompt_text.clone();
    ToolRunResult::new(true, prompt_text, summary)
        .with_display(ToolDisplayData::Read(ReadDisplay {
            path: clamp_display_text(display_path, MAX_DISPLAY_BYTES),
            start_line: 0,
            total_lines: 0,
            content,
            truncated: false,
        }))
        .with_images(images)
}

const IMAGE_MAGIC_LEN: usize = 12;

fn image_magic(input: &[u8]) -> bool {
    if input.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return true;
    }
    if input.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return true;
    }
    if input.starts_with(b"GIF87a") || input.starts_with(b"GIF89a") {
        return true;
    }
    if input.len() >= IMAGE_MAGIC_LEN && input.starts_with(b"RIFF") && &input[8..12] == b"WEBP" {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::{
        ApprovalScope, ApprovedAccessSet, AskMatch, PermissionPolicy, PermissionRule,
        ReadGuardPhase, ReadPathGuard, RuleAction, RuleTool, SessionPolicy, WritePathGuard,
    };
    use crate::tool::Tool;
    use crate::ToolDisplayData;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn read_file_schema_only_exposes_file_and_line_selectors() {
        let schema = ReadFileTool.parameters_schema();
        let properties = schema["properties"].as_object().unwrap();
        assert_eq!(properties.len(), 3);
        for field in ["file_path", "offset", "limit"] {
            assert!(properties.contains_key(field));
        }
        assert_eq!(schema["required"], serde_json::json!(["file_path"]));
        assert!(serde_json::from_value::<ReadFileArgs>(serde_json::json!({
            "file_path": "input", "unknown_selector": 1
        }))
        .is_err());
        assert!(serde_json::from_value::<ReadFileArgs>(serde_json::json!({
            "target_file": "input"
        }))
        .is_err());
    }

    async fn read_text(text: &str, offset: Option<i64>, limit: Option<usize>) -> ToolRunResult {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("input"), text).unwrap();
        let ctx = ToolContext::new(dir.path().to_owned(), CancellationToken::new())
            .with_file_reads(Default::default(), Default::default());
        ReadFileTool
            .run(
                &ctx,
                ReadFileArgs {
                    file_path: "input".into(),
                    offset,
                    limit,
                },
            )
            .await
    }

    #[tokio::test]
    async fn long_line_keeps_number_and_bash_hint_within_the_model_budget() {
        let text = format!("first\r\n{}\r\nlast", "界🙂".repeat(6_000));
        let out = read_text(&text, Some(2), Some(1)).await;
        assert!(out.ok);
        assert!(out.prompt_text.starts_with("2|界🙂"));
        assert!(out.prompt_text.len() <= MAX_DISPLAY_BYTES);
        assert!(out.prompt_text.contains("exceeds 16KB (16384 bytes) limit"));
        assert!(out
            .prompt_text
            .contains("Use bash: sed -n '2p' './input' | tail -c +"));
        assert!(out.prompt_text.contains(" | head -c 16384"));
        assert!(out.prompt_text.contains("if bash is unavailable"));
        assert!(out.prompt_text.contains("Use offset=3 for remaining lines"));
        let Some(ToolDisplayData::Read(display)) = out.display else {
            panic!("expected read display");
        };
        assert!(display.truncated);
        assert_eq!((display.start_line, display.total_lines), (2, 3));
        let mut proof = out.file_read_evidence.unwrap();
        assert!(proof.matches_read_content(&out.prompt_text));
        assert!(!proof.matches_read_content("2|界🙂"));
        assert!(matches!(
            &proof,
            crate::FileReadEvidence::Read {
                digest,
                total_lines: 3,
                covered_range: Some(range),
                truncated_for_context: true,
                raw_digest: None,
                raw_len: None,
                byte_range: None,
                display_digest: Some(_),
                ..
            } if *digest == crate::file_read_digest(&text) && *range == (2..=2)
        ));
        if let crate::FileReadEvidence::Read {
            truncated_for_context,
            ..
        } = &mut proof
        {
            *truncated_for_context = false;
        }
        assert!(!proof.matches_read_content(&out.prompt_text));
    }

    #[tokio::test]
    async fn long_line_cutoff_counts_line_numbers_and_preserves_the_first_line() {
        let exact = "x".repeat(MAX_DISPLAY_BYTES - "1|".len());
        let out = read_text(&exact, None, None).await;
        assert_eq!(out.prompt_text.len(), MAX_DISPLAY_BYTES);
        assert!(out.prompt_text.ends_with(&exact));
        assert!(matches!(
            out.file_read_evidence,
            Some(crate::FileReadEvidence::Read {
                truncated_for_context: false,
                ..
            })
        ));

        let text = format!("{}{exact}\nlast", "short\n".repeat(9));
        let out = read_text(&text, Some(9), None).await;
        assert!(out.prompt_text.starts_with("9|short\n10|x"));
        assert!(out.prompt_text.len() <= MAX_DISPLAY_BYTES);
        assert!(out.prompt_text.contains("exceeds 16KB (16384 bytes) limit"));
        assert!(out
            .prompt_text
            .contains("Use bash: sed -n '10p' './input' | tail -c +"));
        assert!(out.prompt_text.contains(" | head -c 16384"));
        assert!(out
            .prompt_text
            .contains("Use offset=11 for remaining lines"));
        assert_eq!(out.summary, "input (9-10 of 11)");
        let proof = out.file_read_evidence.unwrap();
        assert!(proof.matches_read_content(&out.prompt_text));
        assert!(matches!(
            proof,
            crate::FileReadEvidence::Read {
                covered_range: Some(range),
                truncated_for_context: true,
                ..
            } if range == (9..=11)
        ));
    }

    #[tokio::test]
    async fn earlier_normal_lines_do_not_trigger_misleading_later_long_line_hint() {
        let mut text = String::new();
        for _ in 0..300 {
            text.push_str(&"n".repeat(78));
            text.push('\n');
        }
        text.push_str(&"z".repeat(MAX_DISPLAY_BYTES + 2_000));

        // Reading from line 1 exhausts MAX_DISPLAY_BYTES before line 301, so the byte-truncation
        // footer points to continuation offset without claiming line 301 is rendered/clipped.
        let full = read_text(&text, None, None).await;
        assert!(full.prompt_text.len() <= MAX_DISPLAY_BYTES);
        assert!(!full.prompt_text.contains("Line 301 is "));
        assert!(full.prompt_text.contains("[Showing lines 1-"));
        assert!(full.prompt_text.contains("to continue.]"));

        // Reading line 301 directly hits that line inside budget and emits the accurate bash hint.
        let targeted = read_text(&text, Some(301), Some(1)).await;
        assert!(targeted.prompt_text.len() <= MAX_DISPLAY_BYTES);
        assert!(targeted
            .prompt_text
            .contains("exceeds 16KB (16384 bytes) limit"));
        assert!(targeted
            .prompt_text
            .contains("Use bash: sed -n '301p' './input' | tail -c +"));
        assert!(targeted.prompt_text.contains(" | head -c 16384"));
    }

    #[tokio::test]
    async fn multiline_read_digest_and_continuation_footer_fit_within_display_budget() {
        let text = "abcdefghijklmno\n".repeat(1_000);
        let out = read_text(&text, None, None).await;
        assert!(out.prompt_text.len() <= MAX_DISPLAY_BYTES);
        assert!(out.prompt_text.contains("[Showing lines 1-"));
        assert!(out.prompt_text.contains("of 1000. Use offset="));
        let proof = out.file_read_evidence.unwrap();
        assert!(proof.matches_read_content(&out.prompt_text));
        assert!(!proof.matches_read_content("1|abcdefghijklmno"));
        assert!(matches!(
            proof,
            crate::FileReadEvidence::Read {
                truncated_for_context: true,
                display_digest: Some(_),
                byte_range: None,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn read_file_description_and_truncation_notices_stay_consistent() {
        let desc = ReadFileTool.description();
        assert!(
            desc.contains(&format!("{DEFAULT_READ_LINE_LIMIT} lines")),
            "{desc}"
        );
        assert!(
            desc.contains(&format_byte_size(MAX_DISPLAY_BYTES)),
            "{desc}"
        );
        assert!(
            desc.contains(&format!("{MAX_DISPLAY_BYTES} bytes")),
            "{desc}"
        );
        assert!(desc.contains("offset") && desc.contains("limit"), "{desc}");
        assert!(!desc.contains("bash"), "{desc}");

        // 1. User limit stops early (plural and singular), without byte truncation.
        let five_lines = "a\nb\nc\nd\ne\n";
        let plural = read_text(five_lines, Some(1), Some(2)).await;
        assert_eq!(
            plural.prompt_text,
            "1|a\n2|b\n[3 more lines in file. Use offset=3 to continue.]"
        );
        let singular = read_text(five_lines, Some(1), Some(4)).await;
        assert_eq!(
            singular.prompt_text,
            "1|a\n2|b\n3|c\n4|d\n[1 more line in file. Use offset=5 to continue.]"
        );
        let eof = read_text(five_lines, Some(4), Some(10)).await;
        assert_eq!(eof.prompt_text, "4|d\n5|e");

        // 2. Single long line on final line with space in path quotes properly and omits extra offset.
        let dir = tempfile::tempdir().unwrap();
        let spaced = dir.path().join("my file.txt");
        let single_long = format!("head-{}", "x".repeat(MAX_DISPLAY_BYTES + 100));
        std::fs::write(&spaced, &single_long).unwrap();
        let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());
        let long_out = ReadFileTool
            .run(
                &ctx,
                ReadFileArgs {
                    file_path: "my file.txt".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(long_out.prompt_text.starts_with("1|head-"));
        assert!(long_out.prompt_text.len() <= MAX_DISPLAY_BYTES);
        assert!(long_out
            .prompt_text
            .contains("Use bash: sed -n '1p' './my file.txt' | tail -c +"));
        assert!(long_out.prompt_text.contains(" | head -c 16384"));
        assert!(long_out.prompt_text.contains("if bash is unavailable"));
        assert!(!long_out.prompt_text.contains("Use offset="));
    }

    #[tokio::test]
    async fn outside_workspace_home_file_uses_expanded_single_quoted_path_in_sed_hint() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("workspace");
        let home = root.path().join("home");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(home.join(".agents")).unwrap();
        std::fs::create_dir_all(home.join("my docs")).unwrap();

        let big = home.join(".agents").join("big.json");
        let big_line = format!(
            "BIG-PREFIX-{}-BIG-TAIL",
            "a".repeat(MAX_DISPLAY_BYTES + 200)
        );
        std::fs::write(&big, &big_line).unwrap();

        let spaced = home.join("my docs").join("it's big.json");
        let spaced_line = format!(
            "SPACED-PREFIX-{}-SPACED-TAIL",
            "b".repeat(MAX_DISPLAY_BYTES + 200)
        );
        std::fs::write(&spaced, &spaced_line).unwrap();

        let near = home.join(".agents").join("near.json");
        let near_line = format!(
            "NEAR-PREFIX-{}-NEAR-TAIL",
            "c".repeat(MAX_DISPLAY_BYTES - 24)
        );
        std::fs::write(&near, format!("{near_line}\nsecond-line\n")).unwrap();

        let ctx = ToolContext::new(cwd.clone(), CancellationToken::new())
            .with_home_dir(Some(home.clone()));

        for (raw_arg, abs_file, expected_prefix, expected_tail) in [
            ("$HOME/.agents/big.json", &big, "1|BIG-PREFIX-", "-BIG-TAIL"),
            (
                "~/my docs/it's big.json",
                &spaced,
                "1|SPACED-PREFIX-",
                "-SPACED-TAIL",
            ),
            (
                "$HOME/.agents/near.json",
                &near,
                "1|NEAR-PREFIX-",
                "-NEAR-TAIL",
            ),
        ] {
            let out = ReadFileTool
                .run(
                    &ctx,
                    ReadFileArgs {
                        file_path: raw_arg.into(),
                        offset: None,
                        limit: None,
                    },
                )
                .await;
            assert!(out.ok, "{raw_arg}: {}", out.prompt_text);
            assert!(
                out.prompt_text.starts_with(expected_prefix),
                "{}",
                out.prompt_text
            );
            assert!(out.summary.starts_with("$HOME/"), "{}", out.summary);
            let Some(ToolDisplayData::Read(display)) = &out.display else {
                panic!("expected read display");
            };
            assert!(display.path.starts_with("$HOME/"), "{}", display.path);
            assert!(!out.prompt_text.contains("'$HOME/"), "{}", out.prompt_text);
            assert!(!out.prompt_text.contains("'~/"), "{}", out.prompt_text);

            let resolved_abs = crate::paths::format_session_display_path(&cwd, None, abs_file);
            assert!(
                std::path::Path::new(&resolved_abs).is_absolute(),
                "expected expanded absolute path: {resolved_abs}"
            );
            let expected_quoted = shell_quote_path(&resolved_abs);
            let expected_prefix_cmd = format!("sed -n '1p' {expected_quoted} | tail -c +");
            let bash_start = out
                .prompt_text
                .find("Use bash: ")
                .unwrap_or_else(|| panic!("missing bash hint in {}", out.prompt_text))
                + "Use bash: ".len();
            let bash_end = out.prompt_text[bash_start..]
                .find(" (if bash is unavailable")
                .map(|off| bash_start + off)
                .unwrap_or_else(|| panic!("missing bash hint suffix in {}", out.prompt_text));
            let actual_cmd = &out.prompt_text[bash_start..bash_end];
            assert!(
                actual_cmd.starts_with(&expected_prefix_cmd)
                    && actual_cmd.ends_with(&format!(" | head -c {MAX_DISPLAY_BYTES}")),
                "raw={raw_arg}\nexpected prefix={expected_prefix_cmd}\nactual={actual_cmd}"
            );

            #[cfg(unix)]
            {
                let cmd_out = std::process::Command::new("sh")
                    .arg("-c")
                    .arg(actual_cmd)
                    .current_dir(&cwd)
                    .output()
                    .unwrap();
                assert!(
                    cmd_out.status.success(),
                    "{actual_cmd}: {}",
                    String::from_utf8_lossy(&cmd_out.stderr)
                );
                let stdout = String::from_utf8_lossy(&cmd_out.stdout);
                assert!(stdout.contains(expected_tail), "stdout={stdout}");
            }
        }
    }

    #[tokio::test]
    async fn numbered_read_evidence_requires_a_selection_or_an_empty_file() {
        let text = "\u{feff}a\r\n\r\nb";
        let out = read_text(text, Some(2), Some(1)).await;
        let expected = "2|\n[1 more line in file. Use offset=3 to continue.]";
        assert_eq!(out.prompt_text, expected);
        let mut proof = out.file_read_evidence.unwrap();
        assert!(proof.matches_read_content(expected));
        assert!(!proof.matches_read_content("2|"));
        assert!(!proof.matches_read_content(""));
        assert!(!proof.matches_read_content("2|other"));
        let crate::FileReadEvidence::Read {
            digest,
            covered_range,
            ..
        } = &mut proof
        else {
            panic!("expected a numbered read");
        };
        assert_eq!(*digest, crate::file_read_digest("a\n\nb"));
        assert_eq!(*covered_range, Some(2..=2));
        *covered_range = Some(1..=2);
        assert!(!proof.matches_read_content(expected));

        let empty = read_text("", None, None).await;
        let proof = empty.file_read_evidence.unwrap();
        assert!(proof.matches_read_content(""));
        assert!(matches!(
            proof,
            crate::FileReadEvidence::Read {
                total_lines: 0,
                covered_range: None,
                truncated_for_context: false,
                ..
            }
        ));
        for (offset, limit) in [(Some(4), None), (None, Some(0))] {
            let out = read_text(text, offset, limit).await;
            assert!(out.prompt_text.is_empty());
            assert!(out.file_read_evidence.is_none());
        }
    }

    #[tokio::test]
    async fn legacy_numbered_read_verifies_page_digest_and_coordinates() {
        let text = "a\r\nb\r\n";
        let out = read_text(text, Some(2), None).await;
        let mut proof = crate::FileReadEvidence::Read {
            key: out.file_read_evidence.unwrap().key().clone(),
            digest: crate::file_read_digest(text),
            total_lines: 2,
            covered_range: Some(2..=2),
            truncated_for_context: false,
            raw_digest: Some(Sha256::digest(text).into()),
            raw_len: Some(text.len()),
            byte_range: Some(3..6),
            // Frozen legacy digest for the numbered result "2|b" over bytes 3..6.
            display_digest: Some([
                139, 191, 182, 229, 101, 92, 215, 191, 6, 20, 165, 141, 243, 167, 201, 75, 65, 231,
                57, 252, 200, 55, 179, 60, 74, 147, 184, 49, 54, 106, 69, 65,
            ]),
        };
        assert!(proof.matches_read_content("2|b"));
        assert!(!proof.matches_read_content("2|x"));
        if let crate::FileReadEvidence::Read { byte_range, .. } = &mut proof {
            *byte_range = Some(2..6);
        }
        assert!(!proof.matches_read_content("2|b"));
    }

    async fn read_lines_2_3_of_three_line_rust_file() -> ToolRunResult {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("app.rs"),
            "fn first() {}\nfn second() {}\nfn third() {}\n",
        )
        .unwrap();
        ReadFileTool
            .run(
                &ToolContext::new(dir.path().to_path_buf(), CancellationToken::new()),
                ReadFileArgs {
                    file_path: "app.rs".into(),
                    offset: Some(2),
                    limit: Some(2),
                },
            )
            .await
    }

    fn deny_env() -> SessionPolicy {
        let policy = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Read,
            pattern: Some("**/.env".into()),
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

    #[tokio::test]
    async fn read_file_run_honors_read_guard() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "SECRET=1").unwrap();
        let session = deny_env();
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
            write_guard: Some(WritePathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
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
        let read = ReadFileTool
            .run(
                &ctx,
                ReadFileArgs {
                    file_path: ".env".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(!read.ok);
        assert!(read.prompt_text.starts_with("permission denied"));
        assert!(!read.prompt_text.contains("SECRET"));
        assert!(read.images.is_empty());
    }

    #[tokio::test]
    async fn approved_ask_allows_exact_read_but_not_unapproved_children() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("secret.txt"), "secret-body").unwrap();
        std::fs::write(dir.path().join("sibling.txt"), "sibling-body").unwrap();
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
        let secret = dir.path().join("secret.txt");
        let preview = ToolContext {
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
        let preview_read = ReadFileTool
            .run(
                &preview,
                ReadFileArgs {
                    file_path: "secret.txt".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(preview_read.prompt_text.starts_with("permission denied"));
        let canonical = crate::paths::canonicalize_nearest_existing(&secret).unwrap();
        let eval = policy.evaluate_all(
            &[crate::rules::ToolAccess::Read(Some(secret.clone()))],
            dir.path(),
        );
        let set = ApprovedAccessSet::for_call("call-1", "read_file", &eval.ask_matches);
        assert!(!eval.ask_matches.is_empty());
        assert!(matches!(eval.ask_matches[0].scope, ApprovalScope::Exact(_)));
        let execute = preview.with_read_phase(ReadGuardPhase::Execute(set.clone()));
        let allowed = ReadFileTool
            .run(
                &execute,
                ReadFileArgs {
                    file_path: "secret.txt".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(allowed.ok, "{}", allowed.prompt_text);
        assert!(allowed.prompt_text.contains("secret-body"));
        let sibling = ReadFileTool
            .run(
                &execute,
                ReadFileArgs {
                    file_path: "sibling.txt".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(
            sibling.prompt_text.starts_with("permission denied"),
            "exact token must not cover sibling.txt: {}",
            sibling.prompt_text
        );
        let _ = canonical;
        let _ = AskMatch {
            rule_index: 0,
            scope: ApprovalScope::CallWide,
        };
    }

    #[tokio::test]
    async fn bypass_approves_ask_for_exact_access_but_never_deny() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("secret.txt"), "ask-body").unwrap();
        let ask = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Ask,
            tool: RuleTool::Read,
            pattern: Some("**/secret.txt".into()),
        }])
        .unwrap();
        let session = SessionPolicy {
            policy: ask.clone(),
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: crate::rules::BashEnforcement::Unrestricted,
            sandbox_available: false,
        };
        let eval = ask.evaluate_all(
            &[crate::rules::ToolAccess::Read(Some(
                dir.path().join("secret.txt"),
            ))],
            dir.path(),
        );
        let execute = ToolContext {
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
            read_phase: ReadGuardPhase::Execute(ApprovedAccessSet::for_call(
                "c1",
                "read_file",
                &eval.ask_matches,
            )),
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
        let allowed = ReadFileTool
            .run(
                &execute,
                ReadFileArgs {
                    file_path: "secret.txt".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(allowed.ok, "{}", allowed.prompt_text);

        let deny = deny_env();
        std::fs::write(dir.path().join(".env"), "SECRET=1").unwrap();
        let denied = ToolContext {
            cwd: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
            output: None,
            output_observer: None,
            workspace: None,
            read_guard: Some(ReadPathGuard::from_policy(&deny, dir.path().to_path_buf())),
            file_read_path_mode: crate::FileReadPathMode::default(),
            file_reads: None,
            read_phase: ReadGuardPhase::Execute(ApprovedAccessSet::for_call(
                "c1",
                "read_file",
                &[],
            )),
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
        let blocked = ReadFileTool
            .run(
                &denied,
                ReadFileArgs {
                    file_path: ".env".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(blocked.prompt_text.starts_with("permission denied"));
        assert!(!blocked.prompt_text.contains("SECRET"));
    }

    #[tokio::test]
    async fn patternless_read_ask_is_call_wide_but_child_rule_is_still_enforced() {
        use crate::implementations::grep::{GrepArgs, GrepTool};
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("public.txt"), "hello public").unwrap();
        std::fs::write(dir.path().join("secret.txt"), "hello secret").unwrap();
        let policy = PermissionPolicy::compile(&[
            PermissionRule {
                action: RuleAction::Ask,
                tool: RuleTool::Read,
                pattern: None,
            },
            PermissionRule {
                action: RuleAction::Ask,
                tool: RuleTool::Read,
                pattern: Some("**/secret.txt".into()),
            },
        ])
        .unwrap();
        let session = SessionPolicy {
            policy: policy.clone(),
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: crate::rules::BashEnforcement::Unrestricted,
            sandbox_available: false,
        };
        let pathless = policy.evaluate_all(&[crate::rules::ToolAccess::Read(None)], dir.path());
        assert!(matches!(
            pathless.verdict,
            Some(crate::rules::PolicyVerdict::Ask(_))
        ));
        assert!(pathless
            .ask_matches
            .iter()
            .any(|m| matches!(m.scope, ApprovalScope::CallWide)));
        let set = ApprovedAccessSet::for_call("grep-1", "grep", &pathless.ask_matches);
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
        let result = GrepTool
            .run(
                &ctx,
                GrepArgs {
                    pattern: "hello".into(),
                    ..Default::default()
                },
            )
            .await;
        assert!(result.prompt_text.contains("public"));
        assert!(
            !result.prompt_text.contains("secret"),
            "child-specific Ask must stay skipped: {}",
            result.prompt_text
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_file_extra_root_does_not_follow_leaf_symlink() {
        let cwd = tempfile::tempdir().unwrap();
        let extra = tempfile::tempdir().unwrap();
        let target = extra.path().join("public.txt");
        let outside = tempfile::tempdir().unwrap();
        let sentinel = outside.path().join("secret.txt");
        std::fs::write(&sentinel, "TOCTOU-SENTINEL").unwrap();
        std::os::unix::fs::symlink(&sentinel, &target).unwrap();
        let session = SessionPolicy {
            policy: PermissionPolicy::compile(&[PermissionRule {
                action: RuleAction::Deny,
                tool: RuleTool::Read,
                pattern: Some("**/.env".into()),
            }])
            .unwrap(),
            writable_roots: vec![extra.path().to_path_buf()],
            enforce_workspace_boundary: true,
            bash_enforcement: crate::rules::BashEnforcement::Unrestricted,
            sandbox_available: false,
        };
        let ctx = ToolContext {
            cwd: cwd.path().to_path_buf(),
            cancel: CancellationToken::new(),
            output: None,
            output_observer: None,
            workspace: None,
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                cwd.path().to_path_buf(),
            )),
            file_read_path_mode: crate::FileReadPathMode::default(),
            file_reads: None,
            read_phase: ReadGuardPhase::Preview,
            write_guard: Some(WritePathGuard::from_policy(
                &session,
                cwd.path().to_path_buf(),
            )),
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
        let result = ReadFileTool
            .run(
                &ctx,
                ReadFileArgs {
                    file_path: target.to_string_lossy().into_owned(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(
            !result.prompt_text.contains("TOCTOU-SENTINEL"),
            "extra-root read_file must not follow a leaf symlink: {}",
            result.prompt_text
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_file_outside_roots_does_not_follow_leaf_swapped_to_denied_env() {
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join(".env"), "SECRET=1").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("public.txt");
        std::fs::write(&target, "safe").unwrap();
        let session = deny_env();
        let ctx = ToolContext {
            cwd: cwd.path().to_path_buf(),
            cancel: CancellationToken::new(),
            output: None,
            output_observer: None,
            workspace: None,
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                cwd.path().to_path_buf(),
            )),
            file_read_path_mode: crate::FileReadPathMode::default(),
            file_reads: None,
            read_phase: ReadGuardPhase::Preview,
            write_guard: Some(WritePathGuard::from_policy(
                &session,
                cwd.path().to_path_buf(),
            )),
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
        let env_path = cwd.path().join(".env");
        crate::anchored::fault::set_before_open_for(target.clone(), move || {
            std::fs::remove_file(&swap_target).unwrap();
            std::os::unix::fs::symlink(&env_path, &swap_target).unwrap();
        });
        let result = ReadFileTool
            .run(
                &ctx,
                ReadFileArgs {
                    file_path: target.to_string_lossy().into_owned(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(
            !result.prompt_text.contains("SECRET"),
            "out-of-root read_file must not follow a swapped leaf to a denied path: {}",
            result.prompt_text
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_file_outside_roots_still_reads_a_regular_file() {
        let cwd = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("note.txt");
        std::fs::write(&target, "hello-outside").unwrap();
        let session = deny_env();
        let ctx = ToolContext {
            cwd: cwd.path().to_path_buf(),
            cancel: CancellationToken::new(),
            output: None,
            output_observer: None,
            workspace: None,
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                cwd.path().to_path_buf(),
            )),
            file_read_path_mode: crate::FileReadPathMode::default(),
            file_reads: None,
            read_phase: ReadGuardPhase::Preview,
            write_guard: Some(WritePathGuard::from_policy(
                &session,
                cwd.path().to_path_buf(),
            )),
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
        let result = ReadFileTool
            .run(
                &ctx,
                ReadFileArgs {
                    file_path: target.to_string_lossy().into_owned(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(result.ok, "{}", result.prompt_text);
        assert!(
            result.prompt_text.contains("hello-outside"),
            "{}",
            result.prompt_text
        );
    }

    #[tokio::test]
    async fn read_display_uses_absolute_range_and_raw_content() {
        let result = read_lines_2_3_of_three_line_rust_file().await;
        let ToolDisplayData::Read(display) = result.display.expect("read display") else {
            panic!("expected read display");
        };
        assert_eq!(display.start_line, 2);
        assert_eq!(display.total_lines, 3);
        assert!(!display.content.contains('|') || !display.content.starts_with("2|"));
        assert!(result.prompt_text.contains("2|"));
    }

    #[tokio::test]
    async fn read_display_offset_past_eof_is_empty_slice() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("app.rs"),
            "fn first() {}\nfn second() {}\nfn third() {}\n",
        )
        .unwrap();
        let result = ReadFileTool
            .run(
                &ToolContext::new(dir.path().to_path_buf(), CancellationToken::new()),
                ReadFileArgs {
                    file_path: "app.rs".into(),
                    offset: Some(10),
                    limit: Some(5),
                },
            )
            .await;
        let ToolDisplayData::Read(display) = result.display.expect("read display") else {
            panic!("expected read display");
        };
        assert_eq!(display.start_line, 0);
        assert_eq!(display.total_lines, 3);
        assert!(display.content.is_empty());
    }

    #[tokio::test]
    async fn read_display_last_empty_line_keeps_start_line() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("app.rs"),
            "fn first() {}\nfn second() {}\n\n",
        )
        .unwrap();
        let result = ReadFileTool
            .run(
                &ToolContext::new(dir.path().to_path_buf(), CancellationToken::new()),
                ReadFileArgs {
                    file_path: "app.rs".into(),
                    offset: Some(3),
                    limit: Some(1),
                },
            )
            .await;
        let ToolDisplayData::Read(display) = result.display.expect("read display") else {
            panic!("expected read display");
        };
        assert_eq!(display.start_line, 3);
        assert_eq!(display.total_lines, 3);
        assert!(display.content.is_empty());
    }

    use std::sync::Arc;

    use protocol::ImageRef;

    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xE0,
        0x51, 0xB2, 0x00, 0x00, 0x00, 0xA4, 0x00, 0x67, 0x98, 0xD0, 0xE0, 0x98, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    struct SnapshotStore {
        dir: std::path::PathBuf,
    }

    impl crate::tool::ImageStore for SnapshotStore {
        fn store_fitted(
            &self,
            fitted: &protocol::FittedImage,
        ) -> Result<std::path::PathBuf, String> {
            std::fs::create_dir_all(&self.dir).map_err(|err| err.to_string())?;
            let path = self.dir.join("snap.png");
            std::fs::write(&path, &fitted.bytes).map_err(|err| err.to_string())?;
            Ok(path)
        }
    }

    fn ctx_with_store(cwd: &std::path::Path, store_dir: std::path::PathBuf) -> ToolContext {
        ToolContext::new(cwd.to_path_buf(), CancellationToken::new())
            .with_image_store(Arc::new(SnapshotStore { dir: store_dir }))
    }

    #[tokio::test]
    async fn read_file_png_returns_snapshot_not_workspace_path() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("ws");
        std::fs::create_dir(&cwd).unwrap();
        let workspace_file = cwd.join("pic.png");
        std::fs::write(&workspace_file, TINY_PNG).unwrap();
        let ctx = ctx_with_store(&cwd, root.path().join("session.jsonl.images"));
        let result = ReadFileTool
            .run(
                &ctx,
                ReadFileArgs {
                    file_path: "pic.png".into(),
                    offset: Some(2),
                    limit: Some(1),
                },
            )
            .await;
        assert!(result.ok, "{}", result.prompt_text);
        assert_eq!(result.prompt_text, "image/png 1x1\npic.png");
        assert_eq!(result.summary, "pic.png (image)");
        assert_eq!(result.images.len(), 1);
        let ImageRef::Path { path } = &result.images[0] else {
            panic!("expected path image ref, got {:?}", result.images);
        };
        let stored = std::path::Path::new(path);
        let parent = stored.parent().expect("snapshot parent");
        let parent_name = parent.file_name().and_then(|name| name.to_str()).unwrap();
        assert!(parent_name.ends_with(".images"), "{parent_name}");
        assert_ne!(parent, cwd.as_path());
        assert_ne!(stored, workspace_file.as_path());
        assert_eq!(std::fs::read(stored).unwrap(), TINY_PNG);
        let ToolDisplayData::Read(display) = result.display.expect("read display") else {
            panic!("expected read display");
        };
        assert_eq!(display.content, result.prompt_text);
    }

    #[tokio::test]
    async fn read_file_wide_png_reports_decoded_size() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("ws");
        std::fs::create_dir(&cwd).unwrap();
        let png = wide_png(3000, 10);
        std::fs::write(cwd.join("wide.png"), &png).unwrap();
        let ctx = ctx_with_store(&cwd, root.path().join("session.jsonl.images"));
        let result = ReadFileTool
            .run(
                &ctx,
                ReadFileArgs {
                    file_path: "wide.png".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(result.ok, "{}", result.prompt_text);
        assert_eq!(result.prompt_text.lines().next(), Some("image/png 3000x10"));
        let ImageRef::Path { path } = &result.images[0] else {
            panic!("expected path image ref, got {:?}", result.images);
        };
        let stored = std::fs::read(path).unwrap();
        let (width, height) = png_ihdr_size(&stored);
        assert!(
            width <= 2048 && height <= 2048 && width < 3000,
            "stored snapshot must be scaled, got {width}x{height}"
        );
    }

    fn wide_png(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbImage::from_pixel(width, height, image::Rgb([12, 34, 56]));
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgb8(image)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("encode wide png");
        bytes
    }

    fn png_ihdr_size(bytes: &[u8]) -> (u32, u32) {
        assert!(bytes.len() >= 24, "stored image is not a png header");
        assert!(bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]));
        let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        (width, height)
    }

    #[tokio::test]
    async fn read_file_omit_line_when_store_missing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pic.png"), TINY_PNG).unwrap();
        let result = ReadFileTool
            .run(
                &ToolContext::new(dir.path().to_path_buf(), CancellationToken::new())
                    .with_file_reads(
                        crate::FileReadPathMode::Native,
                        crate::FileReadState::default(),
                    ),
                ReadFileArgs {
                    file_path: "pic.png".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(result.ok, "{}", result.prompt_text);
        assert!(result.images.is_empty());
        assert!(result.file_read_evidence.is_none());
        assert_eq!(
            result.prompt_text,
            "image/png 1x1\npic.png\n[omitted image: image storage unavailable]"
        );
        let ToolDisplayData::Read(display) = result.display.expect("read display") else {
            panic!("expected read display");
        };
        assert_eq!(display.content, result.prompt_text);
    }

    #[tokio::test]
    async fn read_file_too_large_png_returns_exact_error() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("ws");
        std::fs::create_dir(&cwd).unwrap();
        let mut bytes = vec![0u8; protocol::MAX_RAW_IMAGE_BYTES + 1];
        bytes[..8].copy_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        std::fs::write(cwd.join("pic.png"), &bytes).unwrap();
        let ctx = ctx_with_store(&cwd, root.path().join("session.jsonl.images"));
        let result = ReadFileTool
            .run(
                &ctx,
                ReadFileArgs {
                    file_path: "pic.png".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(!result.ok);
        assert_eq!(result.prompt_text, "image is too large");
        assert!(result.images.is_empty());
    }

    #[tokio::test]
    async fn read_file_invalid_image_data_returns_exact_error() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("ws");
        std::fs::create_dir(&cwd).unwrap();
        let mut bytes = vec![0u8; 32];
        bytes[..8].copy_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        std::fs::write(cwd.join("pic.png"), &bytes).unwrap();
        let ctx = ctx_with_store(&cwd, root.path().join("session.jsonl.images"));
        let result = ReadFileTool
            .run(
                &ctx,
                ReadFileArgs {
                    file_path: "pic.png".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(!result.ok);
        assert_eq!(result.prompt_text, "invalid image data");
        assert!(result.images.is_empty());
    }

    #[tokio::test]
    async fn read_file_text_over_32_mib_negative_offset() {
        let dir = tempfile::tempdir().unwrap();
        let mut file = std::fs::File::create(dir.path().join("big.txt")).unwrap();
        let chunk = vec![b'a'; 1024 * 1024];
        for _ in 0..33 {
            std::io::Write::write_all(&mut file, &chunk).unwrap();
        }
        std::io::Write::write_all(&mut file, b"\nTAIL_MARKER\n").unwrap();
        drop(file);
        let result = ReadFileTool
            .run(
                &ToolContext::new(dir.path().to_path_buf(), CancellationToken::new()),
                ReadFileArgs {
                    file_path: "big.txt".into(),
                    offset: Some(-1),
                    limit: None,
                },
            )
            .await;
        assert!(result.ok, "{}", result.summary);
        assert!(result.images.is_empty());
        assert_eq!(result.prompt_text, "2|TAIL_MARKER");
        assert_eq!(result.summary, "big.txt (2-2 of 2)");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_file_symlink_swap_keeps_original_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let decoy = dir.path().join("decoy");
        std::fs::create_dir(&real).unwrap();
        std::fs::create_dir(&decoy).unwrap();
        std::fs::write(real.join("pic.png"), TINY_PNG).unwrap();
        std::fs::write(decoy.join("pic.png"), b"swapped-not-original").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());
        let path = crate::paths::resolve_path(&ctx.cwd, "link/pic.png");
        let mut file = ctx.open_guarded(&path).unwrap();
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&decoy, &link).unwrap();

        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, TINY_PNG);

        let store_dir = dir.path().join("session.jsonl.images");
        let tool_ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new())
            .with_image_store(Arc::new(SnapshotStore { dir: store_dir }));
        let result = ReadFileTool
            .run(
                &tool_ctx,
                ReadFileArgs {
                    file_path: "real/pic.png".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(result.ok, "{}", result.prompt_text);
        let ImageRef::Path { path } = &result.images[0] else {
            panic!("expected path image ref, got {:?}", result.images);
        };
        let stored = std::path::PathBuf::from(path);
        assert_eq!(std::fs::read(&stored).unwrap(), TINY_PNG);
        assert_ne!(std::fs::read(decoy.join("pic.png")).unwrap(), TINY_PNG);
        let parent_name = stored
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str())
            .unwrap();
        assert!(parent_name.ends_with(".images"), "{parent_name}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remote_read_file_uses_lexical_display_path_without_following_host_symlinks() {
        struct RemoteMissingBackend;

        #[async_trait::async_trait]
        impl crate::FileBackend for RemoteMissingBackend {
            fn authority(&self) -> String {
                "remote-host".to_string()
            }
            async fn resolve(
                &self,
                path: &std::path::Path,
                _: crate::FileIntent,
                _: &crate::BackendOperationContext,
            ) -> crate::BackendResult<crate::PathIdentity> {
                Ok(crate::PathIdentity {
                    authority: self.authority(),
                    namespace: "remote".into(),
                    logical_path: path.to_path_buf(),
                    verified: "v1".into(),
                })
            }
            async fn list_dir(
                &self,
                _: &crate::PathIdentity,
                _: &crate::BackendOperationContext,
            ) -> crate::BackendResult<Vec<crate::DirectoryEntry>> {
                Err(crate::BackendError::not_found("missing"))
            }
            async fn read_text(
                &self,
                _: &crate::PathIdentity,
                _: &crate::BackendOperationContext,
            ) -> crate::BackendResult<crate::TextSnapshot> {
                Ok(crate::TextSnapshot::Missing)
            }
            async fn write_text(
                &self,
                _: &crate::PathIdentity,
                _: &str,
                _: crate::WritePrecondition,
                _: &crate::BackendOperationContext,
            ) -> crate::BackendResult<crate::WriteReceipt> {
                Err(crate::BackendError::unsupported("write"))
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
        let real = dir.path().join("real");
        let link = dir.path().join("link");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("pic.png"), TINY_PNG).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let ctx = ToolContext::new(link, CancellationToken::new())
            .with_files(Arc::new(RemoteMissingBackend));
        let result = ReadFileTool
            .run(
                &ctx,
                ReadFileArgs {
                    file_path: real.join("pic.png").to_string_lossy().into_owned(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(!result.ok);
        assert!(
            result.prompt_text.contains("/real/pic.png"),
            "expected lexical path without host symlink canonicalization, got: {}",
            result.prompt_text
        );
    }

    #[tokio::test]
    async fn read_file_i64_min_offset_reads_from_first_line() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "first\nsecond\n").unwrap();
        let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());
        let result = ReadFileTool
            .run(
                &ctx,
                ReadFileArgs {
                    file_path: "a.txt".into(),
                    offset: Some(i64::MIN),
                    limit: None,
                },
            )
            .await;
        assert!(result.ok, "{}", result.summary);
        assert!(
            result.prompt_text.contains("1|first"),
            "{}",
            result.prompt_text
        );
        assert!(
            result.prompt_text.contains("2|second"),
            "{}",
            result.prompt_text
        );
    }

    #[tokio::test]
    async fn read_file_failure_summaries_include_path_and_reason() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_path_buf();
        std::fs::write(cwd.join("bin.dat"), [0xff, 0xfe, 0xfd]).unwrap();
        // PNG signature followed by corrupt payload triggers fit_image failure.
        std::fs::write(cwd.join("bad.png"), b"\x89PNG\r\n\x1a\nnot-a-valid-png").unwrap();

        let ctx = ToolContext::new(cwd.clone(), CancellationToken::new());

        let missing = ReadFileTool
            .run(
                &ctx,
                ReadFileArgs {
                    file_path: "src/missing.rs".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(!missing.ok);
        assert!(
            missing.summary.starts_with("src/missing.rs ("),
            "{}",
            missing.summary
        );
        assert!(
            !missing.summary.contains("read_file failed"),
            "{}",
            missing.summary
        );
        assert!(
            !missing.summary.contains("(os error"),
            "{}",
            missing.summary
        );

        let non_utf8 = ReadFileTool
            .run(
                &ctx,
                ReadFileArgs {
                    file_path: "bin.dat".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(!non_utf8.ok);
        assert_eq!(non_utf8.summary, "bin.dat (not UTF-8 text)");

        let bad_img = ReadFileTool
            .run(
                &ctx,
                ReadFileArgs {
                    file_path: "bad.png".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(!bad_img.ok);
        assert!(
            bad_img.summary.starts_with("bad.png ("),
            "{}",
            bad_img.summary
        );
        assert!(
            !bad_img.summary.contains("read_file failed"),
            "{}",
            bad_img.summary
        );

        let session = crate::rules::SessionPolicy {
            policy: crate::rules::PermissionPolicy::compile(&[crate::rules::PermissionRule {
                action: crate::rules::RuleAction::Deny,
                tool: crate::rules::RuleTool::Read,
                pattern: Some("secret.txt".into()),
            }])
            .unwrap(),
            ..crate::rules::SessionPolicy::default()
        };
        let guarded_ctx = ToolContext::new(cwd.clone(), CancellationToken::new()).with_guards(
            Some(crate::rules::ReadPathGuard::from_policy(&session, cwd)),
            None,
        );
        let denied = ReadFileTool
            .run(
                &guarded_ctx,
                ReadFileArgs {
                    file_path: "secret.txt".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(!denied.ok);
        assert_eq!(denied.summary, "secret.txt (permission denied)");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn leading_dash_filename_uses_dot_slash_prefix_and_reads_continuation_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let file_name = "-e1p;e touch pwned";
        let prefix = "HEAD_PART-";
        let tail = "-CONTINUATION_MARKER";
        let full_line = format!("{prefix}{}{tail}", "x".repeat(MAX_DISPLAY_BYTES + 200));
        std::fs::write(dir.path().join(file_name), &full_line).unwrap();

        let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());
        let out = ReadFileTool
            .run(
                &ctx,
                ReadFileArgs {
                    file_path: file_name.into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(out.ok, "{}", out.prompt_text);
        let bash_start = out.prompt_text.find("Use bash: ").unwrap() + "Use bash: ".len();
        let bash_end = bash_start
            + out.prompt_text[bash_start..]
                .find(" (if bash is unavailable")
                .unwrap();
        let cmd = &out.prompt_text[bash_start..bash_end];
        assert!(
            cmd.contains("'./-e1p;e touch pwned'"),
            "missing ./ prefix in sed command: {cmd}"
        );
        assert!(cmd.contains("| tail -c +"), "{cmd}");

        let cmd_out = std::process::Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(
            cmd_out.status.success(),
            "{cmd}: {}",
            String::from_utf8_lossy(&cmd_out.stderr)
        );
        assert!(
            !dir.path().join("pwned").exists(),
            "sed must not interpret filename as script option"
        );
        let stdout = String::from_utf8_lossy(&cmd_out.stdout);
        assert!(
            stdout.starts_with("xxx"),
            "expected continuation slice, got: {stdout}"
        );
        assert!(stdout.contains(tail), "stdout={stdout}");
    }

    #[tokio::test]
    async fn non_local_backend_omits_local_sed_command_on_truncated_line() {
        struct RemoteLongLineBackend(String);

        #[async_trait::async_trait]
        impl crate::FileBackend for RemoteLongLineBackend {
            fn authority(&self) -> String {
                "remote-host".to_string()
            }
            async fn resolve(
                &self,
                path: &std::path::Path,
                _: crate::FileIntent,
                _: &crate::BackendOperationContext,
            ) -> crate::BackendResult<crate::PathIdentity> {
                Ok(crate::PathIdentity {
                    authority: self.authority(),
                    namespace: "remote".into(),
                    logical_path: path.to_path_buf(),
                    verified: "v1".into(),
                })
            }
            async fn list_dir(
                &self,
                _: &crate::PathIdentity,
                _: &crate::BackendOperationContext,
            ) -> crate::BackendResult<Vec<crate::DirectoryEntry>> {
                Err(crate::BackendError::unsupported("list"))
            }
            async fn read_text(
                &self,
                _: &crate::PathIdentity,
                _: &crate::BackendOperationContext,
            ) -> crate::BackendResult<crate::TextSnapshot> {
                Ok(crate::TextSnapshot::Present {
                    text: self.0.clone(),
                    revision: crate::TextRevision { token: "r1".into() },
                })
            }
            async fn write_text(
                &self,
                _: &crate::PathIdentity,
                _: &str,
                _: crate::WritePrecondition,
                _: &crate::BackendOperationContext,
            ) -> crate::BackendResult<crate::WriteReceipt> {
                Err(crate::BackendError::unsupported("write"))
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
        let long_line = format!("1-{}", "a".repeat(MAX_DISPLAY_BYTES + 500));
        let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new()).with_files(
            std::sync::Arc::new(RemoteLongLineBackend(format!("{long_line}\nsecond"))),
        );
        let out = ReadFileTool
            .run(
                &ctx,
                ReadFileArgs {
                    file_path: "remote.log".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(out.ok, "{}", out.prompt_text);
        assert!(!out.prompt_text.contains("sed -n"), "{}", out.prompt_text);
        assert!(
            out.prompt_text.contains("non-local file backend"),
            "{}",
            out.prompt_text
        );
        assert!(
            out.prompt_text
                .contains("Use offset=2 for remaining lines."),
            "{}",
            out.prompt_text
        );
    }
}
