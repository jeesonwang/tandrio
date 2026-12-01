use std::io::{BufRead, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::SystemTime;

use protocol::{ConversationItem, SessionMetaItem, UserItem};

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

pub struct SessionPickerMeta {
    pub title: String,
    pub created_at: Option<SystemTime>,
    pub git_branch: Option<String>,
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
            last_meta_title = Some(title_from_session_meta(&meta));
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
            last_meta_title = Some(title_from_session_meta(&meta));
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

fn title_from_user(user: &UserItem) -> Option<String> {
    let normalized = user
        .content
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if !normalized.is_empty() {
        return Some(
            normalized
                .chars()
                .take(SESSION_PREVIEW_TITLE_CHARS)
                .collect(),
        );
    }
    if !user.images.is_empty() {
        return Some("Untitled session".into());
    }
    None
}

#[cfg(test)]
mod tests {
    use std::io::Write;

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
}
