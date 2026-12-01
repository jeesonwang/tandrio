use chat::AttachedFileRead;
use serde::Deserialize;
use std::path::{Component, Path};

use tools::{
    resolve_path, workspace_display_path, FileReadEvidence, FileReadKey, FileReadState,
    ReadGuardPhase, ReadPathGuard, SessionPolicy,
};

use super::events::{SessionEvent, SessionEventSender};

const MAX_ATTACH_BYTES: usize = 256 * 1024;
const NUL_SCAN_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMention {
    pub path: String,
    pub start: Option<u32>,
    pub end: Option<u32>,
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

pub fn parse_file_mentions(text: &str) -> Vec<FileMention> {
    text.split_whitespace().filter_map(parse_token).collect()
}

fn parse_token(token: &str) -> Option<FileMention> {
    let rest = token.strip_prefix('@')?;
    if rest.is_empty() {
        return None;
    }
    Some(parse_path_and_range(rest))
}

fn parse_path_and_range(rest: &str) -> FileMention {
    let Some((path, suffix)) = rest.rsplit_once(':') else {
        return FileMention {
            path: rest.to_string(),
            start: None,
            end: None,
        };
    };
    if path.is_empty() {
        return FileMention {
            path: rest.to_string(),
            start: None,
            end: None,
        };
    }
    match parse_range_suffix(suffix) {
        Some((start, end)) => FileMention {
            path: path.to_string(),
            start: Some(start),
            end,
        },
        None => FileMention {
            path: rest.to_string(),
            start: None,
            end: None,
        },
    }
}

fn parse_range_suffix(suffix: &str) -> Option<(u32, Option<u32>)> {
    if let Some((start, end)) = suffix.split_once('-') {
        let start = parse_line_number(start)?;
        let end = parse_line_number(end)?;
        if start < 1 || end < start {
            return None;
        }
        Some((start, Some(end)))
    } else {
        let start = parse_line_number(suffix)?;
        if start < 1 {
            return None;
        }
        Some((start, None))
    }
}

fn parse_line_number(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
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
    cancel: &tokio_util::sync::CancellationToken,
    text: &str,
) -> AttachResult {
    if !text.split_whitespace().any(|token| token.starts_with('@'))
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
        return attach_native(&ctx.cwd, &policy, text, &tool_ctx);
    }
    let mut result = AttachResult::default();
    for mention in parse_file_mentions(text) {
        let path = resolve_path(&ctx.cwd, &mention.path);
        if has_parent_segment(&mention.path) || !path.starts_with(&ctx.cwd) {
            continue;
        }
        let display = workspace_display_path(&ctx.cwd, &mention.path);
        match tool_ctx.read_text_snapshot(&path).await {
            Ok(tools::TextSnapshot::Present { text, .. }) => {
                result.push(&display, &mention, &text, &tool_ctx, &path)
            }
            Err(error) if error.kind() == tools::BackendErrorKind::Denied => {
                result.skips.push((display, AttachSkip::Denied))
            }
            _ => {}
        }
    }
    result
}

#[cfg(test)]
fn attach_mentions(cwd: &Path, policy: &SessionPolicy, text: &str) -> AttachResult {
    let ctx = tools::ToolContext::new(cwd.to_owned(), tokio_util::sync::CancellationToken::new())
        .with_file_reads(tools::FileReadPathMode::Native, FileReadState::default());
    attach_native(cwd, policy, text, &ctx)
}

fn attach_native(
    cwd: &Path,
    policy: &SessionPolicy,
    text: &str,
    ctx: &tools::ToolContext,
) -> AttachResult {
    let mut result = AttachResult::default();
    let Ok(cwd_canon) = cwd.canonicalize() else {
        return result;
    };
    let guard = ReadPathGuard::from_policy(policy, cwd.to_path_buf());
    for mention in parse_file_mentions(text) {
        if mention.path.is_empty() || has_parent_segment(&mention.path) {
            continue;
        }
        let resolved = resolve_path(cwd, &mention.path);
        let Ok(canon) = resolved.canonicalize() else {
            continue;
        };
        if !canon.starts_with(&cwd_canon) || !canon.is_file() {
            continue;
        }
        let display = workspace_display_path(cwd, &mention.path);
        if guard.blocks_read(&resolved, &ReadGuardPhase::Preview) {
            result.skips.push((display, AttachSkip::Denied));
            continue;
        }
        let Ok(bytes) = std::fs::read(canon) else {
            continue;
        };
        match std::str::from_utf8(&bytes) {
            Ok(text) => result.push(&display, &mention, text, ctx, &resolved),
            Err(_) => result.skips.push((display, AttachSkip::Binary)),
        }
    }
    result
}

impl AttachResult {
    fn push(
        &mut self,
        display: &str,
        mention: &FileMention,
        text: &str,
        ctx: &tools::ToolContext,
        path: &Path,
    ) {
        if text.as_bytes()[..text.len().min(NUL_SCAN_BYTES)].contains(&0) {
            self.skips.push((display.to_owned(), AttachSkip::Binary));
            return;
        }
        let body = match mention.start {
            Some(start) => {
                std::borrow::Cow::Owned(slice_lines(text, start, mention.end.unwrap_or(start)))
            }
            None => std::borrow::Cow::Borrowed(text),
        };
        if body.len() > MAX_ATTACH_BYTES {
            self.skips.push((display.to_owned(), AttachSkip::TooLarge));
            return;
        }
        self.blocks
            .push(format_block(display, mention.start, mention.end, &body));
        let total_lines = text.lines().count();
        let start = mention.start.unwrap_or(1) as usize;
        let end = mention
            .start
            .map_or(total_lines, |start| mention.end.unwrap_or(start) as usize)
            .min(total_lines);
        if start > end && (total_lines != 0 || mention.start.is_some()) {
            return;
        }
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
                    digest: tools::file_read_digest(text),
                    total_lines,
                    covered_range: (start <= end).then_some(start..=end),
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

fn slice_lines(text: &str, start: u32, end: u32) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let start_idx = (start as usize).saturating_sub(1).min(total);
    let end_idx = (end as usize).min(total);
    if start_idx >= end_idx {
        String::new()
    } else {
        lines[start_idx..end_idx].join("\n")
    }
}

fn format_block(path: &str, start: Option<u32>, end: Option<u32>, body: &str) -> String {
    let lines_attr = match start {
        Some(start) => {
            let end = end.unwrap_or(start);
            format!(" lines=\"{start}-{end}\"")
        }
        None => String::new(),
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
    fn parse_file_mentions_extracts_line_range() {
        let got = parse_file_mentions("look at @src/a.rs:2-3 and @lib.rs:10 please");
        assert_eq!(
            got,
            vec![
                FileMention {
                    path: "src/a.rs".into(),
                    start: Some(2),
                    end: Some(3),
                },
                FileMention {
                    path: "lib.rs".into(),
                    start: Some(10),
                    end: None,
                },
            ]
        );
    }

    #[test]
    fn invalid_range_is_treated_as_path() {
        let got = parse_file_mentions("@src/a.rs:0-1 @src/a.rs:3-1 @src/a.rs:foo");
        assert_eq!(
            got,
            vec![
                FileMention {
                    path: "src/a.rs:0-1".into(),
                    start: None,
                    end: None,
                },
                FileMention {
                    path: "src/a.rs:3-1".into(),
                    start: None,
                    end: None,
                },
                FileMention {
                    path: "src/a.rs:foo".into(),
                    start: None,
                    end: None,
                },
            ]
        );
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
        assert_eq!(
            parse_file_mentions("contact user@example.com please"),
            vec![]
        );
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
        std::fs::write(dir.path().join("big"), vec![b'q'; MAX_ATTACH_BYTES + 1]).unwrap();
        let attached = attach_mentions(
            dir.path(),
            &deny_env_policy(),
            "@data:2-7 @empty @data:4 @empty:2 @.env @bin @big @missing",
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
            Some(1),
            Some(2),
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
