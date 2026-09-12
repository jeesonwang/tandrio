use std::io::{BufRead, Read};
use std::path::Path;

use protocol::{ConversationItem, SessionMetaItem, UserItem};

const SESSION_PREVIEW_MAX_LINE_BYTES: usize = 64 * 1024;
const SESSION_PREVIEW_MAX_LINES: usize = 64;
pub const SESSION_PREVIEW_TITLE_CHARS: usize = 120;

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

    use protocol::{ConversationItem, SessionMetaItem, UserItem};

    use super::{
        conversation_has_user_turn, conversation_is_unused, first_user_preview,
        session_picker_title,
    };

    fn image_user() -> ConversationItem {
        ConversationItem::User(UserItem {
            content: "  \n".into(),
            images: vec!["img".into()],
            prompt_index: None,
            skill_invocation: None,
            created_at: None,
        })
    }

    #[test]
    fn system_only_is_not_a_user_turn() {
        assert!(!conversation_has_user_turn(&[ConversationItem::system(
            "sys"
        )]));
    }

    #[test]
    fn whitespace_user_is_not_a_user_turn() {
        assert!(!conversation_has_user_turn(&[
            ConversationItem::system("sys"),
            ConversationItem::user("   \n\t  "),
        ]));
    }

    #[test]
    fn text_user_counts() {
        assert!(conversation_has_user_turn(&[ConversationItem::user(
            "  investigate   picker\nlayout  "
        )]));
    }

    #[test]
    fn image_only_user_counts() {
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
    fn environment_context_user_is_not_a_real_user_turn() {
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
}
