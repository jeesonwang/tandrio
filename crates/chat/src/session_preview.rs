use std::io::{BufRead, Read, Seek, SeekFrom};
use std::ops::ControlFlow;
use std::path::Path;
use std::time::SystemTime;

use protocol::{ConversationItem, SessionMetaItem, UserItem};

use crate::identity_batch::IdentityItemProjection;
use crate::persist::{
    visit_history_records, DecodedHistoryRecord, HistoryRecordSink, JSONL_SCHEMA_VERSION,
};
use crate::ChatError;

const SESSION_PREVIEW_MAX_LINE_BYTES: usize = 64 * 1024;
const SESSION_PREVIEW_MAX_LINES: usize = 64;
pub const SESSION_PREVIEW_TITLE_CHARS: usize = 120;
pub const TRANSCRIPT_PREVIEW_MAX_LINES: usize = 6;
pub const TRANSCRIPT_PREVIEW_SCAN_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranscriptSpeaker {
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptPreviewLine {
    pub speaker: TranscriptSpeaker,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPickerMeta {
    pub title: String,
    pub created_at: Option<SystemTime>,
    pub git_branch: Option<String>,
    pub creation_source: Option<protocol::SessionCreationSource>,
}

/// Strict resume eligibility derived from the formal transcript reader and V4 validator.
#[derive(Debug)]
pub enum ResumeEligibility {
    Resumable(SessionPickerMeta),
    NoValidUserTurn,
    Unreadable(ChatError),
}

/// Inspects a session JSONL log using the shared bounded reader and V4 identity validation.
pub fn inspect_resume_log(path: &Path) -> ResumeEligibility {
    let mut sink = ResumeInspectSink::default();
    match visit_history_records(path, JSONL_SCHEMA_VERSION, &mut sink) {
        Ok(()) => sink.into_eligibility(path),
        Err(error) => ResumeEligibility::Unreadable(error),
    }
}

/// Inspects a session log as a CLI or UI resume candidate.
///
/// Returns `None` when `exclude_headless` is `true` and a valid preceding
/// `headless` creation source record is encountered before any unreadable data.
pub fn inspect_resume_candidate(path: &Path, exclude_headless: bool) -> Option<ResumeEligibility> {
    if !exclude_headless {
        return Some(inspect_resume_log(path));
    }
    let mut sink = ResumeInspectSink {
        exclude_headless: true,
        ..ResumeInspectSink::default()
    };
    match visit_history_records(path, JSONL_SCHEMA_VERSION, &mut sink) {
        Ok(()) => {
            if sink.excluded_headless {
                None
            } else {
                Some(sink.into_eligibility(path))
            }
        }
        Err(error) => Some(ResumeEligibility::Unreadable(error)),
    }
}

struct ResumeInspectSink {
    version: u32,
    has_watermark: bool,
    saw_env: bool,
    git_branch: Option<String>,
    created_at_raw: Option<Option<String>>,
    has_valid_user_turn: bool,
    first_user_summary: Option<String>,
    last_meta_title: Option<Option<String>>,
    creation_source: Option<protocol::SessionCreationSource>,
    exclude_headless: bool,
    excluded_headless: bool,
    identity_items: Vec<IdentityItemProjection>,
    tool_batches: Vec<Option<crate::ToolBatchRecord>>,
    tool_result_bindings: Vec<Option<crate::ToolResultBinding>>,
}

impl Default for ResumeInspectSink {
    fn default() -> Self {
        Self {
            version: 1,
            has_watermark: false,
            saw_env: false,
            git_branch: None,
            created_at_raw: None,
            has_valid_user_turn: false,
            first_user_summary: None,
            last_meta_title: None,
            creation_source: None,
            exclude_headless: false,
            excluded_headless: false,
            identity_items: Vec::new(),
            tool_batches: Vec::new(),
            tool_result_bindings: Vec::new(),
        }
    }
}

impl ResumeInspectSink {
    fn observe_item(&mut self, item: &ConversationItem) {
        if item.is_environment_context() {
            if !self.saw_env {
                self.saw_env = true;
                if let ConversationItem::User(user) = item {
                    self.git_branch = git_branch_from_env(&user.content);
                }
            }
            return;
        }
        match item {
            ConversationItem::User(user) => {
                let summary = summarize_user_text(&user.content);
                let is_valid_turn = summary.is_some() || !user.images.is_empty();
                if is_valid_turn && !self.has_valid_user_turn {
                    self.has_valid_user_turn = true;
                    self.first_user_summary = summary;
                    self.created_at_raw = Some(user.created_at.clone());
                }
            }
            ConversationItem::SessionMeta(meta) => {
                if let Some(source) = meta.creation_source {
                    self.creation_source = Some(source);
                    if self.exclude_headless && source == protocol::SessionCreationSource::Headless
                    {
                        self.excluded_headless = true;
                    }
                }
                if !meta.is_creation_source_only() {
                    self.last_meta_title = Some(title_from_session_meta(meta));
                }
            }
            _ => {}
        }
    }

    fn into_eligibility(self, path: &Path) -> ResumeEligibility {
        if !self.has_valid_user_turn {
            return ResumeEligibility::NoValidUserTurn;
        }
        let title = match self.last_meta_title {
            Some(Some(title)) => title,
            _ => self
                .first_user_summary
                .unwrap_or_else(|| "Untitled session".to_string()),
        };
        let created_at = self
            .created_at_raw
            .flatten()
            .as_deref()
            .and_then(parse_rfc3339)
            .or_else(|| std::fs::metadata(path).and_then(|m| m.created()).ok());
        ResumeEligibility::Resumable(SessionPickerMeta {
            title,
            created_at,
            git_branch: self.git_branch,
            creation_source: self.creation_source,
        })
    }
}

impl HistoryRecordSink for ResumeInspectSink {
    fn record(&mut self, record: DecodedHistoryRecord) -> crate::ChatResult<ControlFlow<()>> {
        match record {
            DecodedHistoryRecord::Blank { .. } | DecodedHistoryRecord::MalformedLine { .. } => {}
            DecodedHistoryRecord::SchemaHeader { version, .. } => {
                self.version = version;
            }
            DecodedHistoryRecord::Watermark { .. } => {
                self.has_watermark = true;
            }
            DecodedHistoryRecord::ToolBatch { record, .. } => {
                if self.version == JSONL_SCHEMA_VERSION {
                    let slot = self.tool_batches.last_mut().ok_or_else(|| {
                        ChatError::PersistenceFailed("orphaned tool_batch_identity".into())
                    })?;
                    *slot = Some(record);
                }
            }
            DecodedHistoryRecord::Item {
                item,
                tool_result_binding,
                ..
            } => {
                if self.version == JSONL_SCHEMA_VERSION {
                    self.identity_items
                        .push(IdentityItemProjection::from_item(&item));
                    self.tool_batches.push(None);
                    self.tool_result_bindings.push(tool_result_binding);
                }
                self.observe_item(&item);
                if self.excluded_headless {
                    return Ok(ControlFlow::Break(()));
                }
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    fn finish(&mut self) -> crate::ChatResult<()> {
        if self.version == JSONL_SCHEMA_VERSION
            && (self.has_watermark
                || self.tool_batches.iter().any(Option::is_some)
                || self.tool_result_bindings.iter().any(Option::is_some))
        {
            crate::identity_batch::validate_history_identities_with(
                &self.identity_items,
                &self.tool_batches,
                &self.tool_result_bindings,
            )?;
        }
        Ok(())
    }
}

/// True when the conversation contains a User turn with non-whitespace text or images.
pub fn conversation_has_user_turn(items: &[ConversationItem]) -> bool {
    items.iter().any(|item| user_turn_title(item).is_some())
}

/// Spawned session that never received a user turn (schema + System only).
///
/// An empty item list is not unused: test fakes and failed loads must not be
/// discarded as abandoned bootstraps.
pub fn conversation_is_unused(items: &[ConversationItem]) -> bool {
    !conversation_has_user_turn(items)
        && items
            .iter()
            .any(|item| matches!(item, ConversationItem::System(_)))
}

/// First User preview used as a session title, if any.
pub fn first_user_preview(path: &Path) -> Option<String> {
    let mut found = None;
    scan_conversation_items(path, Some(SESSION_PREVIEW_MAX_LINES), |item| {
        if let Some(title) = user_turn_title(&item) {
            found = Some(title);
            return false;
        }
        true
    })?;
    found
}

/// Resume-picker title: last `session_meta.title` if trim-nonempty (120 chars), else first user.
///
/// Files with no user turn stay hidden even if they contain `session_meta`.
pub fn session_picker_title(path: &Path) -> Option<String> {
    let mut first_user = None;
    let mut last_meta_title: Option<Option<String>> = None;
    scan_conversation_items(path, None, |item| {
        if first_user.is_none() {
            first_user = user_turn_title(&item);
        }
        if let ConversationItem::SessionMeta(meta) = item {
            if !meta.is_creation_source_only() {
                last_meta_title = Some(title_from_session_meta(&meta));
            }
        }
        true
    })?;
    let first_user = first_user?;
    match last_meta_title {
        Some(Some(title)) => Some(title),
        _ => Some(first_user),
    }
}

/// jsonl file stem, used as the resume-picker session id.
pub fn session_file_id(path: &Path) -> Option<String> {
    path.file_stem()?.to_str().map(str::to_string)
}

/// Resume-picker metadata in one scan: title, first non-env User `created_at`, first env git branch.
pub fn session_picker_meta(path: &Path) -> Option<SessionPickerMeta> {
    let mut first_user = None;
    let mut last_meta_title: Option<Option<String>> = None;
    let mut created_at_raw: Option<Option<String>> = None;
    let mut git_branch: Option<String> = None;
    let mut creation_source: Option<protocol::SessionCreationSource> = None;
    let mut saw_env = false;
    scan_conversation_items(path, None, |item| {
        if item.is_environment_context() {
            if !saw_env {
                saw_env = true;
                if let ConversationItem::User(user) = &item {
                    git_branch = git_branch_from_env(&user.content);
                }
            }
            return true;
        }
        if created_at_raw.is_none() {
            if let ConversationItem::User(user) = &item {
                created_at_raw = Some(user.created_at.clone());
            }
        }
        if first_user.is_none() {
            first_user = user_turn_title(&item);
        }
        if let ConversationItem::SessionMeta(meta) = item {
            if let Some(source) = meta.creation_source {
                creation_source = Some(source);
            }
            if !meta.is_creation_source_only() {
                last_meta_title = Some(title_from_session_meta(&meta));
            }
        }
        true
    })?;
    let first_user = first_user?;
    let title = match last_meta_title {
        Some(Some(title)) => title,
        _ => first_user,
    };
    let created_at = created_at_raw
        .flatten()
        .as_deref()
        .and_then(parse_rfc3339)
        .or_else(|| std::fs::metadata(path).and_then(|m| m.created()).ok());
    Some(SessionPickerMeta {
        title,
        created_at,
        git_branch,
        creation_source,
    })
}

fn append_transcript_preview_text(
    lines: &mut Vec<TranscriptPreviewLine>,
    speaker: TranscriptSpeaker,
    text: &str,
) {
    let remaining = TRANSCRIPT_PREVIEW_MAX_LINES.saturating_sub(lines.len());
    if remaining == 0 {
        return;
    }
    lines.extend(
        text.lines()
            .rev()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .take(remaining)
            .map(|line| TranscriptPreviewLine {
                speaker,
                text: line.to_string(),
            }),
    );
}

pub fn transcript_preview_from_tail(path: &Path) -> std::io::Result<Vec<TranscriptPreviewLine>> {
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(TRANSCRIPT_PREVIEW_SCAN_BYTES as u64);
    file.seek(SeekFrom::Start(start))?;
    let mut reader = std::io::BufReader::new(file);
    if start > 0 {
        let mut skip = Vec::new();
        reader.read_until(b'\n', &mut skip)?;
    }
    let mut items = Vec::new();
    loop {
        let mut bytes = Vec::new();
        let n = Read::by_ref(&mut reader).read_until(b'\n', &mut bytes)?;
        if n == 0 {
            break;
        }
        while matches!(bytes.last(), Some(b'\n' | b'\r')) {
            bytes.pop();
        }
        let Ok(line) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let Ok(item) = serde_json::from_str::<ConversationItem>(line.trim()) else {
            continue;
        };
        items.push(item);
    }
    let mut preview = Vec::new();
    for item in items.iter().rev() {
        match item {
            ConversationItem::User(user) if !item.is_environment_context() => {
                append_transcript_preview_text(
                    &mut preview,
                    TranscriptSpeaker::User,
                    &user.content,
                );
            }
            ConversationItem::Assistant(assistant) => {
                append_transcript_preview_text(
                    &mut preview,
                    TranscriptSpeaker::Assistant,
                    &assistant.content,
                );
            }
            _ => continue,
        }
        if preview.len() == TRANSCRIPT_PREVIEW_MAX_LINES {
            break;
        }
    }
    preview.reverse();
    Ok(preview)
}

fn git_branch_from_env(content: &str) -> Option<String> {
    const OPEN: &str = "<git_branch>";
    const CLOSE: &str = "</git_branch>";
    let start = content.find(OPEN)? + OPEN.len();
    let end = content[start..].find(CLOSE)? + start;
    let branch = content[start..end].trim();
    if branch.is_empty() {
        None
    } else {
        Some(branch.to_string())
    }
}

fn parse_rfc3339(value: &str) -> Option<SystemTime> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|dt| SystemTime::from(dt.with_timezone(&chrono::Utc)))
}

fn scan_conversation_items(
    path: &Path,
    max_lines: Option<usize>,
    mut on_item: impl FnMut(ConversationItem) -> bool,
) -> Option<()> {
    let file = std::fs::File::open(path).ok()?;
    let mut reader = std::io::BufReader::new(file);
    let mut seen = 0usize;
    loop {
        if max_lines.is_some_and(|max| seen >= max) {
            break;
        }
        seen += 1;
        let mut bytes = Vec::new();
        let n = Read::by_ref(&mut reader)
            .take((SESSION_PREVIEW_MAX_LINE_BYTES + 1) as u64)
            .read_until(b'\n', &mut bytes)
            .ok()?;
        if n == 0 {
            break;
        }
        if bytes.len() > SESSION_PREVIEW_MAX_LINE_BYTES {
            if !bytes.ends_with(b"\n") {
                skip_rest_of_line(&mut reader).ok()?;
            }
            continue;
        }
        while matches!(bytes.last(), Some(b'\n' | b'\r')) {
            bytes.pop();
        }
        let Ok(line) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let Ok(item) = serde_json::from_str::<ConversationItem>(line.trim()) else {
            continue;
        };
        if !on_item(item) {
            break;
        }
    }
    Some(())
}

fn skip_rest_of_line(reader: &mut impl BufRead) -> std::io::Result<()> {
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok(());
        }
        if let Some(i) = buf.iter().position(|&b| b == b'\n') {
            reader.consume(i + 1);
            return Ok(());
        }
        let n = buf.len();
        reader.consume(n);
    }
}

fn user_turn_title(item: &ConversationItem) -> Option<String> {
    if item.is_environment_context() {
        return None;
    }
    let ConversationItem::User(user) = item else {
        return None;
    };
    title_from_user(user)
}

fn title_from_session_meta(meta: &SessionMetaItem) -> Option<String> {
    let trimmed = meta.title.as_deref()?.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.chars().take(SESSION_PREVIEW_TITLE_CHARS).collect())
    }
}

fn summarize_user_text(content: &str) -> Option<String> {
    let mut out = String::new();
    let mut char_count = 0usize;
    for word in content.split_whitespace() {
        if char_count >= SESSION_PREVIEW_TITLE_CHARS {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
            char_count += 1;
            if char_count >= SESSION_PREVIEW_TITLE_CHARS {
                break;
            }
        }
        for ch in word.chars() {
            if char_count >= SESSION_PREVIEW_TITLE_CHARS {
                break;
            }
            out.push(ch);
            char_count += 1;
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn title_from_user(user: &UserItem) -> Option<String> {
    if let Some(summary) = summarize_user_text(&user.content) {
        return Some(summary);
    }
    if !user.images.is_empty() {
        return Some("Untitled session".into());
    }
    None
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    #[test]
    fn creation_source_only_meta_does_not_overwrite_manual_title() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source_after_title.jsonl");
        let lines = [
            serde_json::to_string(&ConversationItem::system("sys")).unwrap(),
            serde_json::to_string(&ConversationItem::user("first user turn")).unwrap(),
            serde_json::to_string(&ConversationItem::SessionMeta(SessionMetaItem {
                title: Some("Kept manual title".into()),
                manual: true,
                creation_source: None,
            }))
            .unwrap(),
            serde_json::to_string(&ConversationItem::SessionMeta(SessionMetaItem {
                title: None,
                manual: false,
                creation_source: Some(protocol::SessionCreationSource::Interactive),
            }))
            .unwrap(),
        ];
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();

        match super::inspect_resume_log(&path) {
            super::ResumeEligibility::Resumable(meta) => {
                assert_eq!(meta.title, "Kept manual title");
                assert_eq!(
                    meta.creation_source,
                    Some(protocol::SessionCreationSource::Interactive)
                );
            }
            other => panic!("expected Resumable, got {other:?}"),
        }
    }

    use protocol::{ConversationItem, ImageRef, SessionMetaItem, UserItem};

    use super::{
        conversation_has_user_turn, conversation_is_unused, first_user_preview, session_file_id,
        session_picker_meta, session_picker_title, transcript_preview_from_tail, TranscriptSpeaker,
    };

    fn image_user() -> ConversationItem {
        ConversationItem::User(UserItem {
            client_message: None,
            content: "  \n".into(),
            images: vec![ImageRef::path("img")],
            prompt_index: None,
            skill_invocation: None,
            created_at: None,
            interjection: false,
            user_authored_text: None,
        })
    }

    #[test]
    fn conversation_has_user_turn_false_for_system_only() {
        assert!(!conversation_has_user_turn(&[ConversationItem::system(
            "sys"
        )]));
    }

    #[test]
    fn conversation_has_user_turn_is_false_for_route_only() {
        assert!(!conversation_has_user_turn(&[ConversationItem::Route(
            protocol::RouteItem {
                provider: "openai".into(),
                model: "gpt-5".into(),
                thinking: None,
            },
        )]));
    }

    #[test]
    fn conversation_has_user_turn_false_for_system_plus_route() {
        let items = [
            ConversationItem::system("sys"),
            ConversationItem::Route(protocol::RouteItem {
                provider: "openai".into(),
                model: "gpt-5".into(),
                thinking: None,
            }),
        ];
        assert!(!conversation_has_user_turn(&items));
        assert!(conversation_is_unused(&items));
    }

    #[test]
    fn conversation_has_user_turn_false_for_whitespace() {
        assert!(!conversation_has_user_turn(&[
            ConversationItem::system("sys"),
            ConversationItem::user("   \n\t  "),
        ]));
    }

    #[test]
    fn conversation_has_user_turn_true_for_text() {
        assert!(conversation_has_user_turn(&[ConversationItem::user(
            "  investigate   picker\nlayout  "
        )]));
    }

    #[test]
    fn conversation_has_user_turn_true_for_image_only() {
        assert!(conversation_has_user_turn(&[image_user()]));
        assert!(!conversation_is_unused(&[
            ConversationItem::system("sys"),
            image_user(),
        ]));
    }

    #[test]
    fn empty_item_list_is_not_an_unused_session() {
        assert!(!conversation_is_unused(&[]));
    }

    #[test]
    fn system_only_is_unused() {
        assert!(conversation_is_unused(&[ConversationItem::system("sys")]));
    }

    #[test]
    fn conversation_has_user_turn_false_for_environment_context() {
        let env = ConversationItem::user(format!(
            "{}<cwd>/repo</cwd>{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
        ));
        assert!(!conversation_has_user_turn(&[
            ConversationItem::system("sys"),
            env.clone(),
        ]));
        assert!(conversation_is_unused(&[
            ConversationItem::system("sys"),
            env,
        ]));
    }

    #[tokio::test]
    async fn spawned_session_without_user_has_no_preview() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = crate::handle::ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        drop(chat);
        assert_eq!(first_user_preview(&path), None);
        let items = crate::persist::read_jsonl(&path).unwrap().1;
        assert!(!conversation_has_user_turn(&items));
        assert!(conversation_is_unused(&items));
    }

    #[tokio::test]
    async fn first_user_preview_uses_normalized_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = crate::handle::ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_user_message("  investigate   picker\nlayout  ".into())
            .await
            .unwrap();
        drop(chat);
        assert_eq!(
            first_user_preview(&path).as_deref(),
            Some("investigate picker layout")
        );
    }

    fn write_preview_jsonl(path: &std::path::Path, lines: impl IntoIterator<Item = Vec<u8>>) {
        let mut out = Vec::new();
        for mut line in lines {
            if !line.ends_with(b"\n") {
                line.push(b'\n');
            }
            out.extend_from_slice(&line);
        }
        std::fs::write(path, out).unwrap();
    }

    fn item_line(item: ConversationItem) -> Vec<u8> {
        serde_json::to_vec(&item).unwrap()
    }

    #[test]
    fn first_user_preview_skips_oversize_non_user_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let huge = "x".repeat(super::SESSION_PREVIEW_MAX_LINE_BYTES);
        write_preview_jsonl(
            &path,
            [
                br#"{"schema_version":2}"#.to_vec(),
                item_line(ConversationItem::system(huge)),
                item_line(ConversationItem::user("after huge system")),
            ],
        );
        assert_eq!(
            first_user_preview(&path).as_deref(),
            Some("after huge system")
        );
    }

    #[test]
    fn first_user_preview_skips_invalid_utf8_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        write_preview_jsonl(
            &path,
            [
                br#"{"schema_version":2}"#.to_vec(),
                item_line(ConversationItem::system("sys")),
                vec![0xff, 0xfe, 0x00],
                item_line(ConversationItem::user("still listed")),
            ],
        );
        assert_eq!(first_user_preview(&path).as_deref(), Some("still listed"));
    }

    fn session_meta(title: Option<&str>, manual: bool) -> ConversationItem {
        ConversationItem::SessionMeta(SessionMetaItem {
            title: title.map(str::to_string),
            manual,
            creation_source: None,
        })
    }

    #[test]
    fn session_picker_title_prefers_last_session_meta() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut lines = vec![
            br#"{"schema_version":2}"#.to_vec(),
            item_line(ConversationItem::system("sys")),
            item_line(ConversationItem::user("hello")),
        ];
        for i in 0..80 {
            if i % 2 == 0 {
                lines.push(item_line(ConversationItem::assistant(
                    format!("dummy-{i}"),
                    Vec::new(),
                )));
            } else {
                lines.push(item_line(ConversationItem::tool_result(
                    format!("call-{i}"),
                    "ok",
                )));
            }
        }
        lines.push(item_line(session_meta(Some("Renamed"), true)));
        write_preview_jsonl(&path, lines);
        assert_eq!(session_picker_title(&path).as_deref(), Some("Renamed"));
        assert_eq!(first_user_preview(&path).as_deref(), Some("hello"));

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(&item_line(session_meta(None, false)))
            .unwrap();
        file.write_all(b"\n").unwrap();
        drop(file);
        assert_eq!(session_picker_title(&path).as_deref(), Some("hello"));

        let meta_only = dir.path().join("meta-only.jsonl");
        write_preview_jsonl(
            &meta_only,
            [
                br#"{"schema_version":2}"#.to_vec(),
                item_line(ConversationItem::system("sys")),
                item_line(session_meta(Some("Orphan"), true)),
            ],
        );
        assert_eq!(session_picker_title(&meta_only), None);
    }

    #[test]
    fn session_picker_title_blank_last_meta_falls_back_to_first_user() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        write_preview_jsonl(
            &path,
            [
                br#"{"schema_version":2}"#.to_vec(),
                item_line(ConversationItem::system("sys")),
                item_line(ConversationItem::user("hello")),
                item_line(session_meta(Some("Renamed"), true)),
                item_line(session_meta(Some("   \t  "), true)),
            ],
        );
        assert_eq!(session_picker_title(&path).as_deref(), Some("hello"));
    }

    #[test]
    fn session_picker_title_truncates_meta_to_title_chars() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let title = "R".repeat(super::SESSION_PREVIEW_TITLE_CHARS + 8);
        write_preview_jsonl(
            &path,
            [
                br#"{"schema_version":2}"#.to_vec(),
                item_line(ConversationItem::system("sys")),
                item_line(ConversationItem::user("hello")),
                item_line(session_meta(Some(&title), true)),
            ],
        );
        assert_eq!(
            session_picker_title(&path),
            Some("R".repeat(super::SESSION_PREVIEW_TITLE_CHARS))
        );
    }

    #[test]
    fn session_picker_title_skips_oversize_and_malformed_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let huge = "x".repeat(super::SESSION_PREVIEW_MAX_LINE_BYTES);
        write_preview_jsonl(
            &path,
            [
                br#"{"schema_version":2}"#.to_vec(),
                item_line(ConversationItem::system("sys")),
                item_line(ConversationItem::user("hello")),
                item_line(ConversationItem::assistant(huge, Vec::new())),
                vec![0xff, 0xfe, 0x00],
                b"{not json}".to_vec(),
                item_line(session_meta(Some("Renamed"), true)),
            ],
        );
        assert_eq!(session_picker_title(&path).as_deref(), Some("Renamed"));
    }

    fn env_user(branch: &str) -> ConversationItem {
        ConversationItem::user(format!(
            "{}\n<cwd>/repo</cwd>\n<git_branch>{branch}</git_branch>\n{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
        ))
    }

    fn user_with_created(content: &str, created_at: &str) -> ConversationItem {
        ConversationItem::User(protocol::UserItem {
            client_message: None,
            content: content.into(),
            images: Vec::new(),
            prompt_index: Some(1),
            skill_invocation: None,
            created_at: Some(created_at.into()),
            interjection: false,
            user_authored_text: None,
        })
    }

    #[test]
    fn session_picker_meta_reads_branch_and_created_at() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join("01a03252-4641-7d62-bcf4-efa2700ba4b3.jsonl");
        write_preview_jsonl(
            &path,
            [
                br#"{"schema_version":2}"#.to_vec(),
                item_line(ConversationItem::system("sys")),
                item_line(env_user("main")),
                item_line(user_with_created("first prompt", "2026-05-02T14:31:08Z")),
                item_line(ConversationItem::assistant("ack", Vec::new())),
            ],
        );
        let meta = session_picker_meta(&path).expect("meta");
        assert_eq!(meta.title, "first prompt");
        assert_eq!(meta.git_branch.as_deref(), Some("main"));
        let created = meta.created_at.expect("created_at");
        let stamp = chrono::DateTime::<chrono::Utc>::from(created)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        assert_eq!(stamp, "2026-05-02 14:31:08");
        assert_eq!(
            session_file_id(&path).as_deref(),
            Some("01a03252-4641-7d62-bcf4-efa2700ba4b3")
        );
    }

    #[test]
    fn transcript_preview_from_tail_returns_last_six_source_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut lines = vec![
            br#"{"schema_version":2}"#.to_vec(),
            item_line(ConversationItem::system("sys")),
            item_line(env_user("main")),
            item_line(user_with_created("first prompt", "2026-05-02T14:31:08Z")),
        ];
        for i in 0..8 {
            if i % 2 == 0 {
                lines.push(item_line(ConversationItem::assistant(
                    format!("assistant-{i}"),
                    Vec::new(),
                )));
            } else {
                lines.push(item_line(ConversationItem::user(format!("user-{i}"))));
            }
        }
        write_preview_jsonl(&path, lines);
        let preview = transcript_preview_from_tail(&path).expect("preview");
        assert_eq!(preview.len(), 6, "{preview:?}");
        assert!(
            preview
                .iter()
                .all(|line| !line.text.contains("environment_context")
                    && line.text != "first prompt"),
            "{preview:?}"
        );
        assert_eq!(preview[5].text, "user-7");
        assert_eq!(preview[5].speaker, TranscriptSpeaker::User);
        assert_eq!(preview[0].text, "assistant-2");
        assert_eq!(preview[0].speaker, TranscriptSpeaker::Assistant);
    }

    #[test]
    fn transcript_preview_from_tail_keeps_last_six_source_lines_of_one_message() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut body = String::new();
        for i in 1..=20 {
            if i == 10 {
                body.push('\n');
            }
            body.push_str(&format!("line-{i:02}\n"));
        }
        write_preview_jsonl(
            &path,
            [
                br#"{"schema_version":2}"#.to_vec(),
                item_line(ConversationItem::system("sys")),
                item_line(ConversationItem::assistant(body, Vec::new())),
            ],
        );
        let preview = transcript_preview_from_tail(&path).expect("preview");
        let texts: Vec<&str> = preview.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["line-15", "line-16", "line-17", "line-18", "line-19", "line-20"],
            "{preview:?}"
        );
        assert!(
            preview
                .iter()
                .all(|line| line.speaker == TranscriptSpeaker::Assistant
                    && !line.text.contains('\n')),
            "{preview:?}"
        );
    }

    #[test]
    fn transcript_preview_from_tail_fills_line_budget_across_two_messages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let older = (1..=10)
            .map(|i| format!("old-{i:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        write_preview_jsonl(
            &path,
            [
                br#"{"schema_version":2}"#.to_vec(),
                item_line(ConversationItem::system("sys")),
                item_line(ConversationItem::assistant(older, Vec::new())),
                item_line(ConversationItem::user("new-a\n\nnew-b")),
            ],
        );
        let preview = transcript_preview_from_tail(&path).expect("preview");
        let texts: Vec<&str> = preview.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["old-07", "old-08", "old-09", "old-10", "new-a", "new-b"],
            "{preview:?}"
        );
        assert_eq!(preview[4].speaker, TranscriptSpeaker::User);
        assert_eq!(preview[5].speaker, TranscriptSpeaker::User);
        assert!(
            preview[..4]
                .iter()
                .all(|line| line.speaker == TranscriptSpeaker::Assistant),
            "{preview:?}"
        );
    }

    #[test]
    fn transcript_preview_from_tail_blank_user_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.jsonl");
        write_preview_jsonl(
            &path,
            [
                br#"{"schema_version":2}"#.to_vec(),
                item_line(ConversationItem::system("sys")),
                item_line(ConversationItem::user("   ")),
            ],
        );
        assert_eq!(transcript_preview_from_tail(&path).unwrap(), Vec::new());
    }

    fn exact_padded_user_line(content: &str, target_bytes: usize) -> Vec<u8> {
        let base = serde_json::to_vec(&serde_json::json!({
            "type": "user",
            "content": content,
            "padding": "",
        }))
        .unwrap();
        let pad_len = target_bytes
            .checked_sub(base.len())
            .expect("target_bytes smaller than base JSON");
        let padded = serde_json::to_vec(&serde_json::json!({
            "type": "user",
            "content": content,
            "padding": "p".repeat(pad_len),
        }))
        .unwrap();
        assert_eq!(padded.len(), target_bytes);
        padded
    }

    #[test]
    fn inspect_resume_log_handles_long_late_and_line_limit_sessions() {
        let dir = tempfile::tempdir().unwrap();

        let path_70k = dir.path().join("70k.jsonl");
        write_preview_jsonl(
            &path_70k,
            [
                br#"{"schema_version":2}"#.to_vec(),
                item_line(ConversationItem::system("sys")),
                item_line(ConversationItem::user("a".repeat(70 * 1024))),
            ],
        );
        let scan_70k = super::inspect_resume_log(&path_70k);
        assert!(matches!(scan_70k, super::ResumeEligibility::Resumable(_)));

        let path_66 = dir.path().join("line66.jsonl");
        let mut lines_66 = vec![
            br#"{"schema_version":2}"#.to_vec(),
            item_line(ConversationItem::system("sys")),
        ];
        for i in 0..63 {
            lines_66.push(item_line(ConversationItem::assistant(
                format!("m-{i}"),
                Vec::new(),
            )));
        }
        lines_66.push(item_line(ConversationItem::user("on line 66")));
        assert_eq!(lines_66.len(), 66);
        write_preview_jsonl(&path_66, lines_66);
        let scan_66 = super::inspect_resume_log(&path_66);
        match scan_66 {
            super::ResumeEligibility::Resumable(meta) => assert_eq!(meta.title, "on line 66"),
            other => panic!("expected Resumable, got {other:?}"),
        }

        let limit = crate::persist::MAX_JSONL_LINE_BYTES;
        let padded = exact_padded_user_line("after first", limit);

        let path_lf = dir.path().join("exact_lf.jsonl");
        let mut lf_bytes = Vec::new();
        lf_bytes.extend_from_slice(b"{\"schema_version\":2}\n");
        lf_bytes.extend_from_slice(&item_line(ConversationItem::system("sys")));
        lf_bytes.push(b'\n');
        lf_bytes.extend_from_slice(&item_line(ConversationItem::user("first")));
        lf_bytes.push(b'\n');
        lf_bytes.extend_from_slice(&padded);
        lf_bytes.push(b'\n');
        std::fs::write(&path_lf, lf_bytes).unwrap();
        assert!(matches!(
            super::inspect_resume_log(&path_lf),
            super::ResumeEligibility::Resumable(_)
        ));

        let path_crlf = dir.path().join("exact_crlf.jsonl");
        let mut crlf_bytes = Vec::new();
        crlf_bytes.extend_from_slice(b"{\"schema_version\":2}\r\n");
        crlf_bytes.extend_from_slice(&item_line(ConversationItem::system("sys")));
        crlf_bytes.extend_from_slice(b"\r\n");
        crlf_bytes.extend_from_slice(&item_line(ConversationItem::user("first")));
        crlf_bytes.extend_from_slice(b"\r\n");
        crlf_bytes.extend_from_slice(&padded);
        crlf_bytes.extend_from_slice(b"\r\n");
        std::fs::write(&path_crlf, crlf_bytes).unwrap();
        assert!(matches!(
            super::inspect_resume_log(&path_crlf),
            super::ResumeEligibility::Resumable(_)
        ));

        let path_over = dir.path().join("over_limit.jsonl");
        let over_padded = exact_padded_user_line("after first", limit + 1);
        let mut over_bytes = Vec::new();
        over_bytes.extend_from_slice(b"{\"schema_version\":2}\n");
        over_bytes.extend_from_slice(&item_line(ConversationItem::system("sys")));
        over_bytes.push(b'\n');
        over_bytes.extend_from_slice(&item_line(ConversationItem::user("first")));
        over_bytes.push(b'\n');
        over_bytes.extend_from_slice(&over_padded);
        over_bytes.push(b'\n');
        std::fs::write(&path_over, over_bytes).unwrap();
        assert!(matches!(
            super::inspect_resume_log(&path_over),
            super::ResumeEligibility::Unreadable(crate::ChatError::OversizedJsonlLine { .. })
        ));
    }

    #[test]
    fn inspect_resume_log_distinguishes_image_only_whitespace_and_metadata() {
        let dir = tempfile::tempdir().unwrap();

        let sys_only = dir.path().join("sys_only.jsonl");
        write_preview_jsonl(
            &sys_only,
            [
                br#"{"schema_version":2}"#.to_vec(),
                item_line(ConversationItem::system("sys")),
                item_line(env_user("main")),
            ],
        );
        assert!(matches!(
            super::inspect_resume_log(&sys_only),
            super::ResumeEligibility::NoValidUserTurn
        ));

        let whitespace_only = dir.path().join("whitespace_only.jsonl");
        write_preview_jsonl(
            &whitespace_only,
            [
                br#"{"schema_version":2}"#.to_vec(),
                item_line(ConversationItem::system("sys")),
                item_line(ConversationItem::user("  \n\t  ")),
            ],
        );
        assert!(matches!(
            super::inspect_resume_log(&whitespace_only),
            super::ResumeEligibility::NoValidUserTurn
        ));

        let img_only = dir.path().join("image_only.jsonl");
        write_preview_jsonl(
            &img_only,
            [
                br#"{"schema_version":2}"#.to_vec(),
                item_line(ConversationItem::system("sys")),
                item_line(env_user("feature")),
                item_line(image_user()),
            ],
        );
        match super::inspect_resume_log(&img_only) {
            super::ResumeEligibility::Resumable(meta) => {
                assert_eq!(meta.title, "Untitled session");
                assert_eq!(meta.git_branch.as_deref(), Some("feature"));
            }
            other => panic!("expected Resumable, got {other:?}"),
        }

        let blank_meta = dir.path().join("blank_meta.jsonl");
        write_preview_jsonl(
            &blank_meta,
            [
                br#"{"schema_version":2}"#.to_vec(),
                item_line(ConversationItem::system("sys")),
                item_line(ConversationItem::user("  hello   world \n")),
                item_line(session_meta(Some("Explicit"), true)),
                item_line(session_meta(Some("   "), true)),
            ],
        );
        match super::inspect_resume_log(&blank_meta) {
            super::ResumeEligibility::Resumable(meta) => {
                assert_eq!(meta.title, "hello world");
            }
            other => panic!("expected Resumable, got {other:?}"),
        }
    }

    #[test]
    fn legacy_title_and_first_user_preview_keep_display_semantics() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v4_post_user_corrupt.jsonl");
        let wm = br#"{"type":"identity_watermark","version":1,"namespace":"0123456789abcdef0123456789abcdef","history_epoch":0,"next_sequence":1}"#.to_vec();
        write_preview_jsonl(
            &path,
            [
                br#"{"schema_version":4}"#.to_vec(),
                wm,
                item_line(ConversationItem::system("sys")),
                item_line(ConversationItem::user("short prompt")),
                item_line(session_meta(Some("Explicit title"), true)),
                br#"{"type":"tool_result","tool_call_id":"c1","content":"ok","acp_identity":123}"#
                    .to_vec(),
            ],
        );
        assert!(matches!(
            super::inspect_resume_log(&path),
            super::ResumeEligibility::Unreadable(_)
        ));
        assert_eq!(
            session_picker_title(&path).as_deref(),
            Some("Explicit title")
        );
        assert_eq!(first_user_preview(&path).as_deref(), Some("short prompt"));
    }
}
