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
pub struct ReadFileArgs {
    #[schemars(
        description = "The path of the file to read. You can use either a relative path in the workspace or an absolute path. If an absolute path is provided, it will be preserved as is."
    )]
    pub target_file: String,
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_i64"
    )]
    #[schemars(
        with = "IntegerSchema",
        default = "schema_default_offset",
        description = "Optional 1-based line number to start reading from (negative counts from the end, e.g. -20 reads the last 20 lines). Ignored for image files."
    )]
    pub offset: Option<i64>,
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_usize"
    )]
    #[schemars(
        with = "IntegerSchema",
        description = "The number of lines to read. Only provide if the file is too large to read at once."
    )]
    pub limit: Option<usize>,
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_usize"
    )]
    #[schemars(
        with = "IntegerSchema",
        description = "Zero-based raw UTF-8 byte offset for long lines. Do not combine with offset or limit."
    )]
    pub byte_offset: Option<usize>,
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_usize"
    )]
    #[schemars(
        with = "IntegerSchema",
        description = "Positive maximum number of bytes to read with byte_offset. Defaults to the remaining output budget."
    )]
    pub byte_limit: Option<usize>,
}

impl ReadFileArgs {
    fn validate_selectors(&self) -> Result<(), &'static str> {
        if self.byte_offset.is_some() && (self.offset.is_some() || self.limit.is_some()) {
            return Err("Use byte_offset without line offset or limit.");
        }
        if self.byte_offset.is_none() && self.byte_limit.is_some() {
            return Err("byte_limit requires byte_offset.");
        }
        if self.byte_limit == Some(0) {
            return Err("byte_limit must be positive.");
        }
        Ok(())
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
        "Read a file.\n\n\
         Usage:\n\
         - The target_file parameter can be a relative path in the workspace or an absolute path\n\
         - By default, it reads up to 1000 lines starting from the beginning of the file\n\
         - Line numbers (1-based) appear as LINE_NUMBER|LINE_CONTENT on every returned line. offset is 1-indexed; negative counts from the end\n\
         - For long UTF-8 lines, use byte_offset=0 and optional positive byte_limit without offset or limit. Continue at next_byte_offset until it is absent. The first line is a header followed by the exact bytes\n\
         - Supports text files (1-based LINE_NUMBER| prefix) and common images (PNG, JPEG, GIF, WebP)."
    }

    fn classifier_input(&self, args: &Self::Args) -> String {
        self.classifier_projection(args).text
    }

    fn classifier_projection(&self, args: &Self::Args) -> ClassifierProjection {
        let target_file = crate::classifier_input::redact_and_bound(
            &args.target_file,
            crate::classifier_input::MAX_STRING_CHARS,
        );
        let mut obj = serde_json::Map::new();
        obj.insert(
            "target_file".into(),
            serde_json::Value::String(target_file.text),
        );
        if let Some(offset) = args.offset {
            obj.insert("offset".into(), serde_json::json!(offset));
        }
        if let Some(limit) = args.limit {
            obj.insert("limit".into(), serde_json::json!(limit));
        }
        if let Some(offset) = args.byte_offset {
            obj.insert("byte_offset".into(), serde_json::json!(offset));
        }
        if let Some(limit) = args.byte_limit {
            obj.insert("byte_limit".into(), serde_json::json!(limit));
        }
        ClassifierProjection {
            text: serde_json::Value::Object(obj).to_string(),
            truncated: target_file.truncated,
        }
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let path = resolve_session_path(&ctx.cwd, ctx.home_dir.as_deref(), &args.target_file);
        if ctx
            .read_guard
            .as_ref()
            .is_some_and(|g| g.blocks_read(&path, &ctx.read_phase))
        {
            return permission_denied("");
        }
        if let Err(message) = args.validate_selectors() {
            return ToolRunResult::new(false, message, "read_file failed");
        }
        if let Some(observer) = ctx.snapshot.as_ref() {
            let _ = observer.capture_read_with_home(
                &ctx.cwd,
                ctx.home_dir.as_deref(),
                &args.target_file,
            );
        }
        let (bytes, revision) = match ctx.read_binary_snapshot(&path).await {
            Ok(bytes) => (bytes, None),
            // A client text file has no binary proof. Read the same backend's
            // text, which is the unsaved editor buffer when the client offers it.
            Err(err) if err.kind() == crate::BackendErrorKind::Cancelled => {
                return ToolRunResult::from_outcome(
                    protocol::InvocationOutcome::Cancelled,
                    "cancelled",
                    "cancelled",
                );
            }
            Err(err) if err.kind() == crate::BackendErrorKind::Unsupported => {
                match ctx.read_text_snapshot(&path).await {
                    Ok(crate::TextSnapshot::Present { text, revision }) => {
                        (text.into_bytes(), Some(revision))
                    }
                    Ok(crate::TextSnapshot::Missing) => {
                        return failed_read(
                            ctx,
                            &path,
                            std::io::Error::new(std::io::ErrorKind::NotFound, "file not found"),
                        );
                    }
                    Err(err) if err.kind() == crate::BackendErrorKind::Cancelled => {
                        return ToolRunResult::from_outcome(
                            protocol::InvocationOutcome::Cancelled,
                            "cancelled",
                            "cancelled",
                        );
                    }
                    Err(err) => {
                        return failed_read(ctx, &path, std::io::Error::other(err.user_message()));
                    }
                }
            }
            Err(err) => return failed_read(ctx, &path, std::io::Error::other(err.user_message())),
        };
        let image = image_magic(&bytes);
        if image && args.byte_offset.is_none() {
            return image_read_result(ctx, &path, &bytes);
        }
        let Some(text) = std::str::from_utf8(&bytes).ok().filter(|_| !image) else {
            let path = ctx.format_display_path(&path);
            let message = format!(
                "\"{path}\" is not a supported UTF-8 text file. Use a tool for its file format."
            );
            return ToolRunResult::new(false, message, "read_file failed");
        };
        text_read_result(ctx, &args, &path, text, revision)
    }
}

fn failed_read(ctx: &ToolContext, path: &std::path::Path, err: std::io::Error) -> ToolRunResult {
    let display_path = ctx.format_display_path(path);
    ToolRunResult::new(
        false,
        format!("failed to read {display_path}: {err}"),
        "read_file failed",
    )
}

fn text_read_result(
    ctx: &ToolContext,
    args: &ReadFileArgs,
    path: &std::path::Path,
    text: &str,
    revision: Option<crate::TextRevision>,
) -> ToolRunResult {
    let display_path = ctx.format_display_path(path);
    if let Some(start) = args.byte_offset {
        let (span, prompt_text) = match byte_page(text, start, args.byte_limit) {
            Ok(page) => page,
            Err(message) => return ToolRunResult::new(false, message, "read_file failed"),
        };
        let result = ToolRunResult::new(
            true,
            prompt_text,
            format!(
                "{display_path} (bytes {start}..{} of {})",
                span.end,
                text.len()
            ),
        )
        .with_display(ToolDisplayData::Read(ReadDisplay {
            path: clamp_display_text(&display_path, MAX_DISPLAY_BYTES),
            start_line: 0,
            total_lines: text.lines().count(),
            content: text[span.clone()].to_owned(),
            truncated: false,
        }));
        return with_read_proof(ctx, path, text, revision, None, span, result);
    }
    let lines: Vec<_> = text.lines().collect();
    let total = lines.len();
    let start = match args.offset {
        None | Some(0) | Some(1) => 0usize,
        Some(n) if n > 0 => (n as usize).saturating_sub(1),
        Some(n) => {
            let from_end = n.unsigned_abs() as usize;
            total.saturating_sub(from_end)
        }
    };
    let limit = args.limit.unwrap_or(1000);
    let end = start.saturating_add(limit).min(lines.len());
    let start = start.min(end);
    let prompt_text = lines[start..end]
        .iter()
        .enumerate()
        .map(|(i, line)| format!("{}|{line}", start + i + 1))
        .collect::<Vec<_>>()
        .join("\n");
    let range = if start < end {
        format!("{}-{end}", start + 1)
    } else {
        "0".to_string()
    };
    let raw_content = lines[start..end].join("\n");
    let truncated = raw_content.len() > MAX_DISPLAY_BYTES;
    let content = clamp_display_text(&raw_content, MAX_DISPLAY_BYTES);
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
    // Include each complete line's actual terminator, including CRLF.
    let mut raw = text.split_inclusive('\n');
    let first = raw.by_ref().take(start).map(str::len).sum::<usize>();
    let past = first + raw.take(end - start).map(str::len).sum::<usize>();
    with_read_proof(
        ctx,
        path,
        text,
        revision,
        (start < end).then_some(start + 1..=end),
        first..past,
        result,
    )
}

fn byte_header(start: usize, end: usize, len: usize) -> String {
    if end < len {
        format!("[bytes {start}..{end} of {len}, next_byte_offset={end}]\n")
    } else {
        format!("[bytes {start}..{end} of {len}]\n")
    }
}

fn byte_page(
    text: &str,
    start: usize,
    limit: Option<usize>,
) -> Result<(std::ops::Range<usize>, String), &'static str> {
    if !text.is_char_boundary(start) {
        return Err("byte_offset must be a UTF-8 character boundary within the file.");
    }
    let budget = limit.unwrap_or(MAX_DISPLAY_BYTES).min(MAX_DISPLAY_BYTES);
    let mut end = text.len().min(start.saturating_add(budget));
    loop {
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        if end == start && start < text.len() {
            return Err("Increase byte_limit to fit at least one UTF-8 character.");
        }
        let mut header = byte_header(start, end, text.len());
        let available = MAX_DISPLAY_BYTES - header.len();
        if end - start <= available {
            header.push_str(&text[start..end]);
            return Ok((start..end, header));
        }
        end = start + available;
    }
}

fn with_read_proof(
    ctx: &ToolContext,
    path: &std::path::Path,
    text: &str,
    revision: Option<crate::TextRevision>,
    covered_range: Option<std::ops::RangeInclusive<usize>>,
    span: std::ops::Range<usize>,
    result: ToolRunResult,
) -> ToolRunResult {
    let Some(key) = ctx
        .file_read_key(path)
        .filter(|_| text.is_empty() || !span.is_empty())
    else {
        return result;
    };
    let Some(ToolDisplayData::Read(display)) = &result.display else {
        return result;
    };
    let digest = crate::file_read_digest(text);
    let raw_digest = Sha256::digest(text).into();
    let truncated_for_context = result.prompt_text.len() > MAX_DISPLAY_BYTES;
    let local_cache = ctx
        .is_local_native_file_io()
        .then(|| crate::LocalReadCache {
            key: key.clone(),
            digest,
            local_stat: crate::local_stat_if_matching_len(path, text.len() as u64),
            revision,
        });
    let proof = crate::FileReadEvidence::Read {
        key,
        digest,
        total_lines: display.total_lines,
        covered_range,
        truncated_for_context,
        raw_digest: Some(raw_digest),
        raw_len: Some(text.len()),
        display_digest: (!truncated_for_context).then(|| {
            page_digest(
                digest,
                raw_digest,
                text.len(),
                display.total_lines,
                &span,
                &result.prompt_text,
            )
        }),
        byte_range: (!truncated_for_context).then_some(span),
    };
    result
        .with_file_read_evidence(Some(proof))
        .with_local_read_cache(local_cache)
}

// Bind the visible page to its precise snapshot and coordinates. A partial
// numbered result alone cannot reconstruct the file's original line endings.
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
    /// Verify a retained tool result before replaying its byte or line coverage.
    pub fn matches_read_content(&self, content: &str) -> bool {
        let Self::Read {
            digest,
            total_lines,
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

impl ReadFileArgs {
    /// Check the selector, exact byte framing, and raw body of a retained page.
    pub fn matches_byte_page(
        &self,
        proof: &crate::FileReadEvidence,
        body: &str,
        content: &str,
    ) -> bool {
        let crate::FileReadEvidence::Read {
            byte_range: Some(span),
            raw_len: Some(len),
            raw_digest: Some(raw),
            covered_range: None,
            total_lines,
            digest,
            ..
        } = proof
        else {
            return false;
        };
        self.validate_selectors().is_ok()
            && self.byte_offset == Some(span.start)
            && span.start.checked_add(body.len()) == Some(span.end)
            && span.end <= *len
            && (!body.is_empty() || *len == 0)
            && self.byte_limit.is_none_or(|n| body.len() <= n)
            && content.strip_prefix(&byte_header(span.start, span.end, *len)) == Some(body)
            && (body.len() != *len
                || (crate::file_read_digest(body) == *digest
                    && <[u8; 32]>::from(Sha256::digest(body)) == *raw
                    && body.lines().count() == *total_lines))
    }
}

fn image_read_result(ctx: &ToolContext, path: &std::path::Path, bytes: &[u8]) -> ToolRunResult {
    let fitted = match protocol::fit_image(bytes) {
        Ok(fitted) => fitted,
        Err(message) => return ToolRunResult::new(false, message, "read_file failed"),
    };
    let display_path = ctx.format_display_path(path);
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
            Err(message) => ToolRunResult::new(false, message, "read_file failed"),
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

    async fn read_page(ctx: &ToolContext, mut args: serde_json::Value) -> ToolRunResult {
        args["target_file"] = "page".into();
        ReadFileTool
            .run(ctx, serde_json::from_value(args).unwrap())
            .await
    }

    #[tokio::test]
    async fn byte_pages_preserve_utf8_boundaries_and_reject_invalid_selectors() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path().to_owned(), CancellationToken::new())
            .with_file_reads(Default::default(), Default::default());
        std::fs::write(dir.path().join("page"), "a界🙂z").unwrap();
        let first = read_page(&ctx, json!({"byte_offset":0,"byte_limit":6})).await;
        assert_eq!(
            first.prompt_text,
            "[bytes 0..4 of 9, next_byte_offset=4]\na界"
        );
        let last = read_page(&ctx, json!({"byte_offset":4})).await;
        assert_eq!(last.prompt_text, "[bytes 4..9 of 9]\n🙂z");
        for args in [
            json!({"byte_limit":1}),
            json!({"offset":1,"byte_offset":0}),
            json!({"limit":1,"byte_offset":0}),
            json!({"byte_offset":0,"byte_limit":0}),
            json!({"byte_offset":2}),
            json!({"byte_offset":4,"byte_limit":3}),
            json!({"byte_offset":10}),
        ] {
            let out = read_page(&ctx, args.clone()).await;
            assert!(!out.ok && out.file_read_evidence.is_none(), "{args}");
            assert!(out.prompt_text.contains("byte_"), "{}", out.prompt_text);
        }
        let eof = read_page(&ctx, json!({"byte_offset":9})).await;
        assert!(eof.file_read_evidence.is_none());
        std::fs::write(dir.path().join("page"), [0xff]).unwrap();
        let binary = read_page(&ctx, json!({"byte_offset":0})).await;
        assert!(!binary.ok && binary.prompt_text.contains("UTF-8"));
    }

    #[tokio::test]
    async fn long_json_can_be_read_before_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::FileReadState::default();
        let ctx = ToolContext::new(dir.path().to_owned(), CancellationToken::new())
            .with_file_reads(Default::default(), state.clone());
        let text = format!("\"{}ab\"", "🙂".repeat(12_374));
        assert_eq!(text.len(), 49_500);
        std::fs::write(dir.path().join("page"), &text).unwrap();
        let clipped = read_page(&ctx, serde_json::json!({}))
            .await
            .file_read_evidence
            .unwrap();
        state.apply(&clipped);
        assert_eq!(
            state.get(clipped.key()).unwrap().missing_bytes(),
            Some(0..49_500)
        );
        let mut body = String::new();
        while body.len() < text.len() {
            let start = body.len();
            let out = read_page(&ctx, serde_json::json!({"byte_offset":start})).await;
            assert!(out.ok && out.prompt_text.len() <= 16 * 1024);
            let (header, chunk) = out.prompt_text.split_once('\n').unwrap();
            assert!(!chunk.is_empty());
            body.push_str(chunk);
            let end = body.len();
            let last = end == text.len();
            if last {
                assert_eq!(header, format!("[bytes {start}..49500 of 49500]"));
            } else {
                assert_eq!(
                    header,
                    format!("[bytes {start}..{end} of 49500, next_byte_offset={end}]")
                );
            }
            let proof = out.file_read_evidence.unwrap();
            state.apply(&proof);
            assert_eq!(state.get(proof.key()).unwrap().full_read, last);
        }
        assert_eq!(body, text);
        state.apply(&clipped);
        assert!(state.get(clipped.key()).unwrap().full_read);
    }

    #[tokio::test]
    async fn byte_pages_do_not_mix_raw_versions() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let state = crate::FileReadState::default();
        let ctx = ToolContext::new(dir.path().to_owned(), CancellationToken::new())
            .with_file_reads(Default::default(), state.clone());
        let file = dir.path().join("page");
        for old in ["\u{feff}a\nb\nc", "a\nb\r\nc", "a\nb\nc"] {
            std::fs::write(&file, old).unwrap();
            let head = read_page(&ctx, json!({"byte_offset":0,"byte_limit":3}))
                .await
                .file_read_evidence
                .unwrap();
            state.apply(&head);
            let previous = state.get(head.key()).unwrap();
            std::fs::write(&file, "a\r\nb\nc").unwrap();
            let tail = read_page(&ctx, json!({"byte_offset":3}))
                .await
                .file_read_evidence
                .unwrap();
            state.apply(&tail);
            let mut entry = state.get(head.key()).unwrap();
            assert_eq!(entry.digest, previous.digest);
            entry.merge_coverage(&previous);
            assert_eq!(entry.missing_bytes(), Some(0..3));
            let line = read_page(&ctx, json!({"offset":1,"limit":1}))
                .await
                .file_read_evidence
                .unwrap();
            state.apply(&line);
            assert!(state.get(head.key()).unwrap().full_read);
            state.remove(head.key());
        }
    }

    #[tokio::test]
    async fn byte_pages_replay_checks_retained_content_and_coordinates() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path().to_owned(), CancellationToken::new())
            .with_file_reads(Default::default(), Default::default());
        std::fs::write(dir.path().join("page"), "ab\r\ncd").unwrap();
        let params = json!({"target_file":"page","byte_offset":1,"byte_limit":3});
        let out = read_page(&ctx, params.clone()).await;
        let mut args: ReadFileArgs = serde_json::from_value(params.clone()).unwrap();
        let projected = ReadFileTool.classifier_projection(&args);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&projected.text).unwrap(),
            params
        );
        let proof = out.file_read_evidence.unwrap();
        assert!(proof.matches_read_content(&out.prompt_text));
        assert!(args.matches_byte_page(&proof, "b\r\n", &out.prompt_text));
        assert!(!proof.matches_read_content(out.prompt_text.trim_end()));
        assert!(!proof.matches_read_content(&out.prompt_text.replace("b\r\n", "x\r\n")));
        assert!(!args.matches_byte_page(&proof, "b\n", &out.prompt_text));
        args.byte_offset = Some(0);
        assert!(!args.matches_byte_page(&proof, "b\r\n", &out.prompt_text));
        let mut metadata = serde_json::to_value(proof).unwrap();
        metadata["byte_range"]["start"] = json!(0);
        let altered: crate::FileReadEvidence = serde_json::from_value(metadata).unwrap();
        assert!(!altered.matches_read_content(&out.prompt_text));
    }

    #[tokio::test]
    async fn byte_pages_drop_offsets_after_a_length_changing_edit() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let state = crate::FileReadState::default();
        let ctx = ToolContext::new(dir.path().to_owned(), CancellationToken::new())
            .with_file_reads(Default::default(), state.clone());
        std::fs::write(dir.path().join("page"), "ab\ncd").unwrap();
        let page = read_page(&ctx, json!({"byte_offset":0,"byte_limit":3}))
            .await
            .file_read_evidence
            .unwrap();
        state.apply(&page);
        state.apply(&crate::FileReadEvidence::Replace {
            key: page.key().clone(),
            before_digest: crate::file_read_digest("ab\ncd"),
            after_digest: crate::file_read_digest("xyz\ncd"),
            total_lines: 2,
            retain_partial_ranges: true,
        });
        let entry = state.get(page.key()).unwrap();
        assert!(!entry.full_read);
        assert_eq!(entry.missing_bytes(), None);
    }

    #[tokio::test]
    async fn byte_pages_merge_only_delivered_ranges() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let state = crate::FileReadState::default();
        let ctx = ToolContext::new(dir.path().to_owned(), CancellationToken::new())
            .with_file_reads(Default::default(), state.clone());
        std::fs::write(dir.path().join("page"), "a\r\nbcde\nz").unwrap();
        let line = read_page(&ctx, json!({"offset":-1}))
            .await
            .file_read_evidence
            .unwrap();
        state.apply(&line);
        assert_eq!(state.get(line.key()).unwrap().missing_bytes(), None);
        for (start, limit, gap) in [
            (4, 4, Some(0..4)),
            (4, 4, Some(0..4)),
            (0, 3, Some(3..4)),
            (2, 4, None),
        ] {
            let page = read_page(&ctx, json!({"byte_offset":start,"byte_limit":limit})).await;
            state.apply(&page.file_read_evidence.unwrap());
            let entry = state.get(line.key()).unwrap();
            assert_eq!(entry.missing_bytes(), gap);
            assert_eq!(entry.full_read, gap.is_none());
        }
        std::fs::write(dir.path().join("page"), "").unwrap();
        let empty = read_page(&ctx, json!({"byte_offset":0})).await;
        state.apply(&empty.file_read_evidence.unwrap());
        assert!(state.get(line.key()).unwrap().full_read);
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
                    target_file: "app.rs".into(),
                    offset: Some(2),
                    limit: Some(2),
                    byte_offset: None,
                    byte_limit: None,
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
                    target_file: ".env".into(),
                    offset: None,
                    limit: None,
                    byte_offset: None,
                    byte_limit: None,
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
                    target_file: "secret.txt".into(),
                    offset: None,
                    limit: None,
                    byte_offset: None,
                    byte_limit: None,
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
                    target_file: "secret.txt".into(),
                    offset: None,
                    limit: None,
                    byte_offset: None,
                    byte_limit: None,
                },
            )
            .await;
        assert!(allowed.ok, "{}", allowed.prompt_text);
        assert!(allowed.prompt_text.contains("secret-body"));
        let sibling = ReadFileTool
            .run(
                &execute,
                ReadFileArgs {
                    target_file: "sibling.txt".into(),
                    offset: None,
                    limit: None,
                    byte_offset: None,
                    byte_limit: None,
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
                    target_file: "secret.txt".into(),
                    offset: None,
                    limit: None,
                    byte_offset: None,
                    byte_limit: None,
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
                    target_file: ".env".into(),
                    offset: None,
                    limit: None,
                    byte_offset: None,
                    byte_limit: None,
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
                    target_file: target.to_string_lossy().into_owned(),
                    offset: None,
                    limit: None,
                    byte_offset: None,
                    byte_limit: None,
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
                    target_file: target.to_string_lossy().into_owned(),
                    offset: None,
                    limit: None,
                    byte_offset: None,
                    byte_limit: None,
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
                    target_file: target.to_string_lossy().into_owned(),
                    offset: None,
                    limit: None,
                    byte_offset: None,
                    byte_limit: None,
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
                    target_file: "app.rs".into(),
                    offset: Some(10),
                    limit: Some(5),
                    byte_offset: None,
                    byte_limit: None,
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
                    target_file: "app.rs".into(),
                    offset: Some(3),
                    limit: Some(1),
                    byte_offset: None,
                    byte_limit: None,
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
                    target_file: "pic.png".into(),
                    offset: Some(2),
                    limit: Some(1),
                    byte_offset: None,
                    byte_limit: None,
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
                    target_file: "wide.png".into(),
                    offset: None,
                    limit: None,
                    byte_offset: None,
                    byte_limit: None,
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
                    target_file: "pic.png".into(),
                    offset: None,
                    limit: None,
                    byte_offset: None,
                    byte_limit: None,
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
                    target_file: "pic.png".into(),
                    offset: None,
                    limit: None,
                    byte_offset: None,
                    byte_limit: None,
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
                    target_file: "pic.png".into(),
                    offset: None,
                    limit: None,
                    byte_offset: None,
                    byte_limit: None,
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
                    target_file: "big.txt".into(),
                    offset: Some(-1),
                    limit: None,
                    byte_offset: None,
                    byte_limit: None,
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
                    target_file: "real/pic.png".into(),
                    offset: None,
                    limit: None,
                    byte_offset: None,
                    byte_limit: None,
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
                    target_file: real.join("pic.png").to_string_lossy().into_owned(),
                    offset: None,
                    limit: None,
                    byte_offset: None,
                    byte_limit: None,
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
                    target_file: "a.txt".into(),
                    offset: Some(i64::MIN),
                    limit: None,
                    byte_offset: None,
                    byte_limit: None,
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
}
