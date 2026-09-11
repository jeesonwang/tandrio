use std::io::{BufRead, Read};
use std::path::Path;

use nanobuild_types::{ConversationItem, UserItem};

const SESSION_PREVIEW_MAX_LINE_BYTES: usize = 64 * 1024;
const SESSION_PREVIEW_MAX_LINES: usize = 64;
const SESSION_PREVIEW_TITLE_CHARS: usize = 120;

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
    let file = std::fs::File::open(path).ok()?;
    let mut reader = std::io::BufReader::new(file);
    for _ in 0..SESSION_PREVIEW_MAX_LINES {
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
        if let Some(title) = user_turn_title(&item) {
            return Some(title);
        }
    }
    None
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
    let ConversationItem::User(user) = item else {
        return None;
    };
    title_from_user(user)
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
    use nanobuild_types::{ConversationItem, UserItem};

    use super::{conversation_has_user_turn, conversation_is_unused, first_user_preview};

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
}
