use chat::AttachedFileRead;
use protocol::file_mention::{parse_line_suffix, scan_mentions, FileMention, MentionLines};
use protocol::ImageSpan;
use serde::Deserialize;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use tokio_util::sync::CancellationToken;

use tools::{
    read_mention_text, read_native_mention, resolve_path, workspace_display_path, FileReadEvidence,
    FileReadKey, FileReadState, MentionRead, MentionReadError, ReadGuardPhase, ReadPathGuard,
    SessionPolicy,
};

use super::events::{SessionEvent, SessionEventSender};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MentionInput {
    pub(crate) text: String,
    pub(crate) spans: Vec<Range<usize>>,
}

impl MentionInput {
    pub(super) fn from_fragment(text: &str, offset: usize, images: &[ImageSpan]) -> Self {
        let spans = images
            .iter()
            .filter(|image| image.end >= offset)
            .map(|image| image.start.saturating_sub(offset)..image.end - offset)
            .collect();
        Self {
            text: text.to_owned(),
            spans,
        }
    }

    fn segments(&self) -> impl Iterator<Item = &str> {
        std::iter::once(0)
            .chain(self.spans.iter().map(|span| span.end))
            .zip(
                self.spans
                    .iter()
                    .map(|span| span.start)
                    .chain(std::iter::once(self.text.len())),
            )
            .map(|(start, end)| &self.text[start..end])
    }
}

pub(super) fn skill_arguments<'a>(name: &str, original: &'a str) -> &'a str {
    let trimmed = original.trim_start();
    let Some(without_slash) = trimmed.strip_prefix('/') else {
        return original;
    };
    let (command, rest) = without_slash
        .split_once(char::is_whitespace)
        .unwrap_or((without_slash, ""));
    let (invoked_name, args) = if command == "skills" {
        let rest = rest.trim_start();
        rest.split_once(char::is_whitespace).unwrap_or((rest, ""))
    } else {
        (command, rest)
    };
    if skills::normalize_skill_name(invoked_name) == skills::normalize_skill_name(name) {
        args.trim_start()
    } else {
        original
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachSkip {
    Binary,
    TooLarge,
    Denied,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AttachResult {
    pub blocks: Vec<String>,
    pub reads: Vec<AttachedFileRead>,
    pub skips: Vec<(String, AttachSkip)>,
}

pub fn emit_attach_skip_notices(events: &SessionEventSender, skips: &[(String, AttachSkip)]) {
    for (path, skip) in skips {
        let text = match skip {
            AttachSkip::Binary => format!("skipped binary: {path}"),
            AttachSkip::TooLarge => format!("skipped (too large): {path}"),
            AttachSkip::Denied => format!("skipped (denied): {path}"),
        };
        let _ = events.send(SessionEvent::Notice { text });
    }
}

pub(crate) async fn attach_for_turn(
    ctx: &super::TurnCtx,
    cancel: &CancellationToken,
    input: &MentionInput,
) -> AttachResult {
    if cancel.is_cancelled()
        || !input
            .segments()
            .any(|segment| scan_mentions(segment).next().is_some())
        || ctx
            .workspace
            .as_ref()
            .is_some_and(|ws| !matches!(ws.namespace(), "native" | "local"))
    {
        return AttachResult::default();
    }
    let policy = super::tool_calls::operation_policy(ctx, true);
    let reads = super::tool_calls::BatchFileReads::new(ctx, ctx.bridge.file_reads().clone());
    let tool_ctx = super::tool_calls::guarded_context(
        ctx,
        &policy,
        cancel,
        None,
        ReadGuardPhase::Preview,
        true,
        &reads,
    );
    if !super::tool_calls::logical_operation(ctx, true) {
        let input = input.clone();
        return tokio::task::spawn_blocking(move || {
            attach_native(&tool_ctx.cwd, &policy, &input, &tool_ctx)
        })
        .await
        .unwrap_or_default();
    }
    let mut result = AttachResult::default();
    for segment in input.segments() {
        for mention in scan_mentions(segment) {
            if cancel.is_cancelled() {
                return result;
            }
            let Some(path) = mention_path(&ctx.cwd, &ctx.cwd, &mention) else {
                continue;
            };
            let display = workspace_display_path(&ctx.cwd, &mention.path);
            match tool_ctx.read_text_snapshot(&path).await {
                Ok(tools::TextSnapshot::Present { text, .. }) => {
                    if ambiguous_logical(segment, &mention, &tool_ctx).await {
                        continue;
                    }
                    let read = read_mention_text(
                        text.as_bytes(),
                        text.len() as u64,
                        mention.lines,
                        cancel,
                    );
                    result.push(display, mention.lines, read, &tool_ctx, &path);
                }
                Err(error) if error.kind() == tools::BackendErrorKind::Denied => {
                    result.skips.push((display, AttachSkip::Denied));
                }
                _ => {}
            }
        }
    }
    result
}

#[cfg(test)]
fn attach_mentions(cwd: &Path, policy: &SessionPolicy, text: &str) -> AttachResult {
    let ctx = tools::ToolContext::new(cwd.to_owned(), CancellationToken::new())
        .with_file_reads(tools::FileReadPathMode::Native, FileReadState::default());
    attach_native(
        cwd,
        policy,
        &MentionInput::from_fragment(text, 0, &[]),
        &ctx,
    )
}

fn attach_native(
    cwd: &Path,
    policy: &SessionPolicy,
    input: &MentionInput,
    ctx: &tools::ToolContext,
) -> AttachResult {
    let mut result = AttachResult::default();
    let Ok(cwd_canon) = cwd.canonicalize() else {
        return result;
    };
    let guard = ReadPathGuard::from_policy(policy, cwd.to_path_buf());
    for segment in input.segments() {
        for mention in scan_mentions(segment) {
            if ctx.cancel.is_cancelled() {
                return result;
            }
            let Some(resolved) = mention_path(cwd, &cwd_canon, &mention) else {
                continue;
            };
            let display = workspace_display_path(cwd, &mention.path);
            let canon = match guarded_native_path(&resolved, &cwd_canon, &guard) {
                Ok(Some(canon)) => canon,
                Ok(None) => continue,
                Err(skip) => {
                    result.skips.push((display, skip));
                    continue;
                }
            };
            let ambiguous = bare_extensions(segment, &mention).any(|candidate| {
                ctx.cancel.is_cancelled()
                    || workspace_path(cwd, &cwd_canon, candidate).is_some_and(|path| {
                        matches!(guarded_native_path(&path, &cwd_canon, &guard), Ok(Some(_)))
                    })
            });
            if !ambiguous {
                let read = read_native_mention(&cwd_canon, &canon, mention.lines, &ctx.cancel);
                result.push(display, mention.lines, read, ctx, &resolved);
            }
        }
    }
    result
}

fn mention_path(cwd: &Path, root: &Path, mention: &FileMention<'_>) -> Option<PathBuf> {
    if mention.lines == MentionLines::Invalid {
        return None;
    }
    workspace_path(cwd, root, &mention.path)
}

fn workspace_path(cwd: &Path, root: &Path, raw: &str) -> Option<PathBuf> {
    if raw.is_empty() || has_parent_segment(raw) || raw.contains('\0') {
        return None;
    }
    let path = resolve_path(cwd, raw);
    (path.starts_with(cwd) || path.starts_with(root)).then_some(path)
}

fn guarded_native_path(
    path: &Path,
    root: &Path,
    guard: &ReadPathGuard,
) -> Result<Option<PathBuf>, AttachSkip> {
    if guard.blocks_read(path, &ReadGuardPhase::Preview) {
        return Err(AttachSkip::Denied);
    }
    let canon = path
        .canonicalize()
        .ok()
        .filter(|path| path.starts_with(root));
    if canon
        .as_ref()
        .is_some_and(|path| guard.blocks_read(path, &ReadGuardPhase::Preview))
    {
        return Err(AttachSkip::Denied);
    }
    Ok(canon.filter(|path| path.is_file()))
}

fn bare_extensions<'a>(
    segment: &'a str,
    mention: &FileMention<'_>,
) -> impl Iterator<Item = &'a str> {
    let start = mention.span.start + 1;
    let line = if mention.quoted {
        ""
    } else {
        segment[start..].split(['\r', '\n']).next().unwrap_or("")
    };
    let word_end = mention.span.end - start;
    line.match_indices(char::is_whitespace)
        .map(|(end, _)| end)
        .chain(std::iter::once(line.len()))
        .filter(move |end| *end > word_end)
        .map(move |end| &line[..end])
        .filter(|candidate| !candidate.ends_with(char::is_whitespace))
        .flat_map(|candidate| {
            let ranged_path = candidate.rsplit_once(':').and_then(|(path, suffix)| {
                matches!(
                    parse_line_suffix(suffix),
                    Some(MentionLines::Inclusive { .. })
                )
                .then_some(path)
            });
            [Some(candidate), ranged_path].into_iter().flatten()
        })
}

async fn ambiguous_logical(
    segment: &str,
    mention: &FileMention<'_>,
    ctx: &tools::ToolContext,
) -> bool {
    for candidate in bare_extensions(segment, mention) {
        if ctx.cancel.is_cancelled() {
            return true;
        }
        let Some(path) = workspace_path(&ctx.cwd, &ctx.cwd, candidate) else {
            continue;
        };
        if matches!(
            ctx.read_text_snapshot(&path).await,
            Ok(tools::TextSnapshot::Present { .. })
        ) {
            return true;
        }
    }
    false
}

impl AttachResult {
    fn push(
        &mut self,
        display: String,
        lines: MentionLines,
        read: Result<MentionRead, MentionReadError>,
        ctx: &tools::ToolContext,
        path: &Path,
    ) {
        let read = match read {
            Ok(read) if !ctx.cancel.is_cancelled() => read,
            Ok(_) | Err(MentionReadError::Unavailable) => return,
            Err(error) => {
                let skip = if error == MentionReadError::Binary {
                    AttachSkip::Binary
                } else {
                    AttachSkip::TooLarge
                };
                self.skips.push((display, skip));
                return;
            }
        };
        self.blocks.push(format_block(&display, lines, &read.body));
        if let Some(key) = ctx.file_read_key(path) {
            let committed_digest = ctx
                .file_reads
                .as_ref()
                .and_then(|state| state.get(&key))
                .map(|entry| entry.digest);
            self.reads.push(AttachedFileRead {
                committed_digest,
                evidence: FileReadEvidence::Read {
                    key,
                    digest: read.digest,
                    total_lines: read.total_lines,
                    covered_range: read.covered_range,
                    truncated_for_context: false,
                },
            });
        }
    }
}

/// Replay only observed results following a visible attachment for that path.
/// The live row marks originate at successful chat persistence, prior to projection.
pub(crate) fn request_reads(
    committed: &FileReadState,
    items: &[protocol::ConversationItem],
    live_rows: &[(usize, chat::LiveRequestRow)],
    ordinary: Option<(usize, &[AttachedFileRead])>,
) -> FileReadState {
    let reads = FileReadState::default();
    reads.replace(committed.snapshot());
    if ordinary.is_none()
        && !live_rows
            .iter()
            .any(|(_, row)| matches!(row, chat::LiveRequestRow::Steer(_)))
    {
        return reads;
    }
    let mut original = std::collections::HashMap::<FileReadKey, Option<[u8; 32]>>::new();
    let mut live = live_rows.iter().peekable();
    for (index, item) in items.iter().enumerate() {
        let marker = live.next_if(|(row, _)| *row == index).map(|(_, mark)| mark);
        let attachments = ordinary
            .filter(|(row, _)| *row == index)
            .map(|(_, reads)| reads)
            .or_else(|| match marker {
                Some(chat::LiveRequestRow::Steer(reads)) => Some(reads.as_slice()),
                _ => None,
            });
        if let Some(attachments) = attachments {
            for attachment in attachments {
                original.insert(
                    attachment.evidence.key().clone(),
                    attachment.committed_digest,
                );
                reads.apply(&attachment.evidence);
            }
        } else if matches!(marker, Some(chat::LiveRequestRow::ObservedTool)) && !original.is_empty()
        {
            let protocol::ConversationItem::ToolResult(result) = item else {
                continue;
            };
            let Some(metadata) = result
                .display
                .as_ref()
                .and_then(|display| display.get("file_read_evidence"))
            else {
                continue;
            };
            if metadata["version"] != 1 {
                continue;
            }
            if let Ok(proof) = FileReadEvidence::deserialize(metadata) {
                if original.contains_key(proof.key()) {
                    if let FileReadEvidence::Replace {
                        key, before_digest, ..
                    } = &proof
                    {
                        if reads
                            .get(key)
                            .is_none_or(|entry| entry.digest != *before_digest)
                        {
                            reads.remove(key);
                            continue;
                        }
                    }
                    reads.apply(&proof);
                }
            }
        }
    }
    let mut result = reads.snapshot();
    for (key, at_capture) in original {
        if let Some(latest) = committed.get(&key) {
            if let Some(entry) = result
                .get_mut(&key)
                .filter(|entry| entry.digest == latest.digest)
            {
                entry.merge_coverage(&latest);
            } else if Some(latest.digest) != at_capture || !result.contains_key(&key) {
                // A later confirmed version is absent from this projected attachment chain.
                result.insert(key, latest);
            }
        }
    }
    reads.replace(result);
    reads
}

fn has_parent_segment(path: &str) -> bool {
    Path::new(path)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
}

fn format_block(path: &str, lines: MentionLines, body: &str) -> String {
    let lines_attr = match lines {
        MentionLines::Inclusive { start, end } => format!(" lines=\"{start}-{end}\""),
        _ => String::new(),
    };
    let safe_path = protocol::escape_xml_attr(path);
    let safe_body = protocol::escape_closing_tag(body, "attached_file");
    let mut block = format!("<attached_file path=\"{safe_path}\"{lines_attr}>\n{safe_body}");
    if !safe_body.ends_with('\n') {
        block.push('\n');
    }
    block.push_str("</attached_file>");
    block
}

#[cfg(test)]
mod tests {
    use super::*;
    use tools::{PermissionPolicy, PermissionRule, RuleAction, RuleTool, SessionPolicy};

    fn allow_policy() -> SessionPolicy {
        SessionPolicy::default()
    }

    fn deny_env_policy() -> SessionPolicy {
        SessionPolicy {
            policy: PermissionPolicy::compile(&[PermissionRule {
                action: RuleAction::Deny,
                tool: RuleTool::Read,
                pattern: Some("**/.env".into()),
            }])
            .unwrap(),
            ..SessionPolicy::default()
        }
    }

    #[test]
    fn quoted_mention_attaches_only_the_selected_range() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("docs")).unwrap();
        std::fs::write(dir.path().join("docs/design"), "WRONG_PREFIX_FILE").unwrap();
        let body = (1..=8)
            .map(|line| format!("picked-{line}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(dir.path().join("docs/design notes.md"), body).unwrap();
        for suffix in [":3-8", ":L3-L8", ":3-L8", ":L3-8"] {
            let result = attach_mentions(
                dir.path(),
                &allow_policy(),
                &format!(r#"@"docs/design notes.md"{suffix}"#),
            );
            assert_eq!(result.blocks.len(), 1, "{suffix}");
            let FileReadEvidence::Read { covered_range, .. } = &result.reads[0].evidence else {
                panic!("expected read evidence");
            };
            assert_eq!(covered_range.clone(), Some(3..=8));
            let (_, body) = result.blocks[0].split_once('\n').unwrap();
            let attachment_body = body.strip_suffix("\n</attached_file>").unwrap();
            assert_eq!(
                attachment_body,
                "picked-3\npicked-4\npicked-5\npicked-6\npicked-7\npicked-8"
            );
        }
    }

    #[test]
    fn quoted_numeric_filename_and_legacy_single_line() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes:3"), "numeric filename").unwrap();
        std::fs::write(dir.path().join("notes"), "one\ntwo\nthree").unwrap();
        let result = attach_mentions(dir.path(), &allow_policy(), r#"@"notes:3" @notes:3"#);
        assert_eq!(result.blocks.len(), 2);
        assert!(result.blocks[0].contains("numeric filename"));
        let FileReadEvidence::Read { covered_range, .. } = &result.reads[1].evidence else {
            panic!("expected read evidence");
        };
        let legacy_range = covered_range.clone();
        assert_eq!(legacy_range, Some(3..=3));
    }

    #[test]
    fn zero_width_image_keeps_mention_segments_separate() {
        let text = "@joined.txt @argument.txt";
        let image = ImageSpan {
            id: "inline-image".into(),
            start: 1,
            end: 1,
            placeholder: String::new(),
            image: protocol::ImageRef::path("image.png"),
        };
        protocol::validate_image_spans(text, std::slice::from_ref(&image)).unwrap();
        let input = MentionInput::from_fragment(text, 0, &[image]);
        let paths: Vec<_> = input
            .segments()
            .flat_map(scan_mentions)
            .map(|mention| mention.path)
            .collect();
        assert_eq!(paths, ["argument.txt"]);
    }

    #[test]
    fn ambiguous_bare_mention_is_prose() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("design"), "WRONG_PREFIX_FILE").unwrap();
        std::fs::write(dir.path().join("design notes.md"), "explicit file").unwrap();
        let ambiguous = attach_mentions(dir.path(), &allow_policy(), "see @design notes.md please");
        assert!(ambiguous.blocks.is_empty() && ambiguous.reads.is_empty());
        let explicit = attach_mentions(
            dir.path(),
            &allow_policy(),
            r#"see @"design notes.md" please"#,
        );
        assert_eq!(explicit.blocks.len(), 1);
    }

    #[test]
    fn out_of_bounds_mention_does_not_record_coverage() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes"), "1\n2\n3\n4\n5\n6\n7\n8").unwrap();
        std::fs::write(dir.path().join("empty"), "").unwrap();
        for token in [
            "@notes:0",
            "@notes:9-10",
            "@notes:3-9",
            "@notes:8-3",
            "@notes:4294967296",
            "@empty:1",
        ] {
            let invalid = attach_mentions(dir.path(), &allow_policy(), token);
            assert!(
                invalid.blocks.is_empty() && invalid.reads.is_empty(),
                "{token}"
            );
        }
        let whole_empty = attach_mentions(dir.path(), &allow_policy(), "@empty");
        assert_eq!(whole_empty.blocks.len(), 1);
    }

    #[test]
    fn range_mention_attaches_sliced_lines() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/a.rs"),
            "fn first() {}\nfn second() {}\nfn third() {}\n",
        )
        .unwrap();
        let result = attach_mentions(dir.path(), &allow_policy(), "please see @src/a.rs:2-3");
        assert_eq!(result.skips, vec![]);
        assert_eq!(
            result.blocks,
            vec![concat!(
                "<attached_file path=\"src/a.rs\" lines=\"2-3\">\n",
                "fn second() {}\n",
                "fn third() {}\n",
                "</attached_file>"
            )
            .to_string()]
        );
    }

    #[test]
    fn full_file_block_omits_lines_attribute() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), "hello\n").unwrap();
        let result = attach_mentions(dir.path(), &allow_policy(), "see @note.txt");
        assert_eq!(result.skips, vec![]);
        assert_eq!(
            result.blocks,
            vec!["<attached_file path=\"note.txt\">\nhello\n</attached_file>".to_string()]
        );
    }

    #[test]
    fn parent_dir_escape_is_omitted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "ok\n").unwrap();
        let result = attach_mentions(
            dir.path(),
            &allow_policy(),
            "read @src/../src/a.rs and @../etc/passwd",
        );
        assert_eq!(result.blocks, vec![] as Vec<String>);
        assert_eq!(result.skips, vec![]);
    }

    #[test]
    fn file_over_256kib_is_too_large() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = vec![b'a'; 256 * 1024 + 1];
        std::fs::write(dir.path().join("big.txt"), &bytes).unwrap();
        let result = attach_mentions(dir.path(), &allow_policy(), "@big.txt");
        assert_eq!(result.blocks, vec![] as Vec<String>);
        assert_eq!(result.skips, vec![("big.txt".into(), AttachSkip::TooLarge)]);
    }

    #[test]
    fn nul_in_prefix_is_binary() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bin.dat"), b"hello\0world").unwrap();
        let result = attach_mentions(dir.path(), &allow_policy(), "@bin.dat");
        assert_eq!(result.blocks, vec![] as Vec<String>);
        assert_eq!(result.skips, vec![("bin.dat".into(), AttachSkip::Binary)]);
    }

    #[test]
    fn email_address_is_not_attached() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("user@example.com"), "mail-body\n").unwrap();
        let result = attach_mentions(
            dir.path(),
            &allow_policy(),
            "contact user@example.com please",
        );
        assert!(scan_mentions("contact user@example.com please")
            .next()
            .is_none());
        assert_eq!(result.blocks, vec![] as Vec<String>);
        assert_eq!(result.skips, vec![]);
    }

    #[test]
    fn denied_read_path_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "SECRET=1\n").unwrap();
        let result = attach_mentions(dir.path(), &deny_env_policy(), "see @.env");
        assert_eq!(result.blocks, vec![] as Vec<String>);
        assert_eq!(result.skips, vec![(".env".into(), AttachSkip::Denied)]);
    }

    #[test]
    fn invalid_utf8_is_binary() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bad.txt"), [0xff, 0xfe]).unwrap();
        let result = attach_mentions(dir.path(), &allow_policy(), "@bad.txt");
        assert_eq!(result.blocks, vec![] as Vec<String>);
        assert_eq!(result.skips, vec![("bad.txt".into(), AttachSkip::Binary)]);
    }

    #[test]
    fn attachment_evidence_matches_returned_text() {
        let dir = tempfile::tempdir().unwrap();
        for (path, bytes) in [
            ("data", "a\r\nb\r\nc"),
            ("empty", ""),
            (".env", "secret"),
            ("bin", "a\0"),
        ] {
            std::fs::write(dir.path().join(path), bytes).unwrap();
        }
        std::fs::write(dir.path().join("big"), vec![b'q'; 256 * 1024 + 1]).unwrap();
        let attached = attach_mentions(
            dir.path(),
            &deny_env_policy(),
            "@data:2-3 @empty @data:2-7 @data:4 @empty:2 @.env @bin @big @missing",
        );
        assert_eq!(attached.reads.len(), 2);
        assert!(
            matches!(&attached.reads[0].evidence, FileReadEvidence::Read { total_lines: 3, covered_range: Some(range), digest, .. }
            if range == &(2..=3) && digest == &tools::file_read_digest("a\nb\nc"))
        );
        assert!(matches!(
            attached.reads[1].evidence,
            FileReadEvidence::Read {
                total_lines: 0,
                covered_range: None,
                ..
            }
        ));
        assert_eq!(attached.skips.len(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_mentions_leave_the_neighboring_large_file_range_attached() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("outside.txt");
        std::fs::write(&outside_file, "outside data").unwrap();
        std::os::unix::fs::symlink(&outside_file, dir.path().join("link")).unwrap();
        std::fs::write(dir.path().join(".env"), "denied").unwrap();
        std::fs::write(dir.path().join("bin"), b"binary\0text").unwrap();
        let large = format!("{}\r\nselected", "x".repeat(256 * 1024 + 1));
        std::fs::write(dir.path().join("large"), &large).unwrap();
        let input = format!(
            r#"@"{}" @../outside.txt @link @.env @bin @large @large:1-2 @large:L2"#,
            outside_file.display()
        );
        let attached = attach_mentions(dir.path(), &deny_env_policy(), &input);
        assert_eq!(
            attached.blocks,
            ["<attached_file path=\"large\" lines=\"2-2\">\nselected\n</attached_file>"]
        );
        assert!(
            matches!(attached.reads.as_slice(), [AttachedFileRead { evidence: FileReadEvidence::Read { digest, total_lines: 2, covered_range: Some(range), .. }, .. }]
            if digest == &tools::file_read_digest(&large) && range == &(2..=2))
        );
    }

    #[tokio::test]
    async fn pre_persisted_and_steered_host_skills_attach_full_user_arguments() {
        use crate::{AgentHost, FollowUpRoute, SessionCommand, SessionWiring, TurnOutcome};
        use protocol::{
            ApiBackend, ConversationItem, ConversationResponse, ProviderScope,
            SkillInvocationDisplay,
        };
        use sampler::{scripted_handle, SamplingEvent, ScriptedResponse};
        use std::sync::Arc;
        use std::time::Duration;
        use tokio::sync::{oneshot, Notify};
        use tokio::time::timeout;

        for steer in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("argument.txt"), "ARG_ATTACHMENT").unwrap();
            std::fs::write(dir.path().join("template.txt"), "TEMPLATE_ATTACHMENT").unwrap();
            let chat = chat::ChatStateHandle::spawn(dir.path().join("chat.jsonl"), "sys".into())
                .await
                .unwrap();
            let completed = || SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("done", vec![]),
            };
            let started = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let mut scripts = vec![ScriptedResponse::Events(vec![completed()])];
            if steer {
                scripts.insert(
                    0,
                    ScriptedResponse::Gated {
                        started: started.clone(),
                        release: release.clone(),
                        events: vec![completed()],
                    },
                );
            }
            let (sampler, probe) = scripted_handle(scripts);
            let handle = AgentHost::new_session_with_handles(
                dir.path().to_owned(),
                sampler,
                chat.clone(),
                Arc::new(tools::AtomicPermission::allow_all()),
                SessionWiring::new(ProviderScope::new(
                    ApiBackend::ChatCompletions,
                    "test",
                    "gpt-5",
                )),
            );
            let running = if steer {
                let (respond_to, done) = oneshot::channel();
                handle.send(SessionCommand::Prompt {
                    prompt_id: "running".into(),
                    text: "Start the turn".into(),
                    image_spans: vec![],
                    route: FollowUpRoute::Queue,
                    respond_to,
                    accepted_to: None,
                    client_submission: None,
                });
                timeout(Duration::from_secs(3), started.notified())
                    .await
                    .unwrap();
                Some(done)
            } else {
                None
            };
            let args_preview = "x".repeat(tools::MAX_DISPLAY_BYTES);
            let text = format!("/skills review {args_preview} @argument.txt");
            let expanded =
                format!("Arguments: {args_preview} @argument.txt\n\nTemplate @template.txt");
            let (accept, accepted) = oneshot::channel();
            let (respond_to, done) = oneshot::channel();
            handle.send(SessionCommand::SubmitSubagentUserPrompt {
                prompt_id: "skill".into(),
                text: text.clone(),
                image_spans: vec![],
                skill: Some(super::super::HostSubagentSkillMeta {
                    name: "review".into(),
                    expanded_text: expanded.clone(),
                    display: SkillInvocationDisplay {
                        version: 1,
                        name: "review".into(),
                        source: "workspace".into(),
                        base_directory: dir.path().to_string_lossy().into_owned(),
                        original_input: text,
                        args_preview,
                        body_preview: "Template @template.txt".into(),
                        body_truncated: false,
                    },
                }),
                expected_running_turn_id: steer.then(|| "running".into()),
                steer_only: steer,
                execution_permit: None,
                accept,
                respond_to,
            });
            timeout(Duration::from_secs(3), accepted)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            release.notify_one();
            let outcome = timeout(Duration::from_secs(3), done)
                .await
                .unwrap()
                .unwrap();
            if let Some(running) = running {
                assert!(
                    matches!(outcome, TurnOutcome::Steered { .. }),
                    "{outcome:?}"
                );
                assert!(matches!(
                    timeout(Duration::from_secs(3), running)
                        .await
                        .unwrap()
                        .unwrap(),
                    TurnOutcome::Completed { .. }
                ));
            } else {
                assert!(
                    matches!(outcome, TurnOutcome::Completed { .. }),
                    "{outcome:?}"
                );
            }
            let requests = probe.captured_requests();
            let provider_text = &requests
                .last()
                .unwrap()
                .items
                .iter()
                .find_map(|item| match item {
                    ConversationItem::User(user) if user.skill_invocation.is_some() => {
                        Some(&user.content)
                    }
                    _ => None,
                })
                .unwrap();
            assert!(
                provider_text.contains("ARG_ATTACHMENT")
                    && !provider_text.contains("TEMPLATE_ATTACHMENT")
            );
            let persisted = chat.items().await.unwrap();
            assert!(persisted.iter().any(|item| matches!(item, ConversationItem::User(user)
                if user.skill_invocation.is_some() && user.interjection == steer && user.content.starts_with(&expanded))));
            if !steer {
                assert!(persisted.iter().any(|item| matches!(item, ConversationItem::User(user)
                    if user.skill_invocation.is_some() && user.prompt_index.is_some() && user.content == expanded)));
            }
            handle.send(SessionCommand::Shutdown);
        }
    }

    #[tokio::test]
    async fn compacted_request_keeps_only_verified_attachment_rows() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("data"), "disk").unwrap();
        let attach = attach_mentions(dir.path(), &allow_policy(), "@data");
        let mut user = protocol::ConversationItem::user("steer");
        if let protocol::ConversationItem::User(row) = &mut user {
            row.interjection = true;
            row.created_at = Some("2026-01-01T00:00:00Z".into());
            row.content.push_str(&attach.blocks[0]);
        }
        let key = attach.reads[0].evidence.key();
        let scope =
            protocol::ProviderScope::new(protocol::ApiBackend::ChatCompletions, "test", "model");
        for (duplicate, keep, expected) in [
            (false, true, true),
            (true, true, false),
            (false, false, false),
        ] {
            let path = dir.path().join(format!("chat-{duplicate}-{keep}.jsonl"));
            let chat = chat::ChatStateHandle::spawn(path.clone(), "sys".into())
                .await
                .unwrap();
            chat.push_items_batch_with_steer_reads(vec![user.clone()], attach.reads.clone())
                .await
                .unwrap();
            if duplicate {
                chat.push_item(user.clone()).await.unwrap();
            }
            let snapshot = chat.snapshot_for_compact().await.unwrap();
            let mut candidate = vec![protocol::ConversationItem::system("compacted")];
            if keep {
                candidate.push(user.clone());
            }
            chat.commit_compact(
                snapshot,
                candidate,
                chat::CompactCommitBudget {
                    context_window: 9999,
                    estimate: std::sync::Arc::new(|_| 1),
                },
            )
            .await
            .unwrap();
            let submitted = chat.build_request(vec![], scope.clone()).await.unwrap();
            let mut req = submitted.request.into_builder().unwrap();
            assert!(req
                .append_user_attachments(999, &attach.blocks)
                .unwrap()
                .is_none());
            let reads = request_reads(
                &FileReadState::default(),
                &req.items,
                submitted.live_rows.as_slice(),
                None,
            );
            assert_eq!(reads.get(key).is_some(), expected);
            if expected {
                let fork = chat::ChatStateHandle::spawn_forked(
                    dir.path().join("child.jsonl"),
                    chat.items().await.unwrap().to_vec(),
                )
                .await
                .unwrap();
                chat.shutdown_history().await.unwrap();
                let cold = chat::ChatStateHandle::load(path, "sys".into())
                    .await
                    .unwrap();
                for actor in [fork, cold] {
                    let submitted = actor.build_request(vec![], scope.clone()).await.unwrap();
                    let req = submitted.request.into_builder().unwrap();
                    assert!(req.items.iter().any(|row| row == &user));
                    assert!(submitted.live_rows.as_slice().is_empty());
                }
            }
        }
        let failed = chat::ChatStateHandle::spawn_with_writer(
            dir.path().join("failed"),
            tokio::io::sink(),
            "sys".into(),
        )
        .await
        .unwrap();
        failed.push_item(user.clone()).await.unwrap();
        assert!(failed
            .push_items_batch_with_steer_reads(vec![user], attach.reads)
            .await
            .is_err());
        assert!(failed
            .build_request(vec![], scope)
            .await
            .unwrap()
            .live_rows
            .as_slice()
            .is_empty());
    }

    #[test]
    fn missing_file_is_omitted() {
        let dir = tempfile::tempdir().unwrap();
        let result = attach_mentions(dir.path(), &allow_policy(), "@no-such.rs");
        assert_eq!(result.blocks, vec![] as Vec<String>);
        assert_eq!(result.skips, vec![]);
    }

    #[test]
    fn attached_file_escapes_path_attributes_and_closing_tags() {
        let block = format_block(
            "a\"b&c<d>.rs",
            MentionLines::Inclusive { start: 1, end: 2 },
            "let xs: Vec<i32> = vec![];\n</attached_file>\n</ATTACHED_FILE>",
        );
        assert!(
            block.contains("path=\"a&quot;b&amp;c&lt;d&gt;.rs\""),
            "{block}"
        );
        assert!(block.contains("Vec<i32>"), "{block}");
        assert_eq!(block.matches("</attached_file>").count(), 1, "{block}");
        assert!(!block.contains("</ATTACHED_FILE>"), "{block}");
    }
}
