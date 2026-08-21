use nanobuild_types::ConversationItem;

pub struct CompactSplit {
    pub system: ConversationItem,
    pub prefix: Vec<ConversationItem>,
    pub tail: Vec<ConversationItem>,
}

pub fn split_for_compact(
    items: &[ConversationItem],
    keep_user_turns: usize,
) -> Option<CompactSplit> {
    if items.is_empty() || keep_user_turns == 0 {
        return None;
    }
    let mut remaining = keep_user_turns;
    let mut cut = None;
    for index in (0..items.len()).rev() {
        if let ConversationItem::User(_) = &items[index] {
            remaining -= 1;
            if remaining == 0 {
                cut = Some(index);
                break;
            }
        }
    }
    let cut = match cut {
        Some(cut) if cut >= 1 => cut,
        _ => return None,
    };
    let prefix = items[1..cut].to_vec();
    if prefix.is_empty() {
        return None;
    }
    Some(CompactSplit {
        system: items[0].clone(),
        prefix,
        tail: items[cut..].to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nanobuild_types::ToolCall;

    #[test]
    fn keeps_system_and_last_two_user_turns() {
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("u1"),
            ConversationItem::assistant("a1", vec![]),
            ConversationItem::user("u2"),
            ConversationItem::assistant("a2", vec![]),
            ConversationItem::user("u3"),
            ConversationItem::assistant("a3", vec![]),
            ConversationItem::user("u4"),
            ConversationItem::assistant("a4", vec![]),
            ConversationItem::user("u5"),
            ConversationItem::assistant("a5", vec![]),
        ];
        let split = split_for_compact(&items, 2).unwrap();
        assert!(matches!(split.system, ConversationItem::System(_)));
        assert!(split
            .prefix
            .iter()
            .any(|i| matches!(i, ConversationItem::User(u) if u.content == "u1")));
        assert!(!split
            .tail
            .iter()
            .any(|i| matches!(i, ConversationItem::User(u) if u.content == "u1")));
        let users: Vec<_> = split
            .tail
            .iter()
            .filter_map(|i| match i {
                ConversationItem::User(u) => Some(u.content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(users, ["u4", "u5"]);
    }

    #[test]
    fn does_not_split_tool_pair() {
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("u1"),
            ConversationItem::assistant(
                "",
                vec![ToolCall {
                    id: "c".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("c", "out"),
            ConversationItem::user("u2"),
            ConversationItem::assistant("done", vec![]),
        ];
        let split = split_for_compact(&items, 1).unwrap();
        assert!(matches!(split.tail[0], ConversationItem::User(_)));
        assert!(split
            .prefix
            .iter()
            .any(|i| matches!(i, ConversationItem::ToolResult(_))));
    }

    #[test]
    fn too_short_is_none() {
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("u1"),
            ConversationItem::assistant("a1", vec![]),
        ];
        assert!(split_for_compact(&items, 2).is_none());
    }

    fn reasoning(text: &str, encrypted: &str) -> ConversationItem {
        ConversationItem::Reasoning(nanobuild_types::ReasoningItem {
            scope: nanobuild_types::ProviderScope::new(
                nanobuild_types::ApiBackend::Messages,
                "anthropic",
                "claude-test",
            ),
            text: Some(text.into()),
            encrypted: Some(encrypted.into()),
            id: None,
            raw: None,
        })
    }

    #[test]
    fn compact_cut_starts_tail_at_user_not_orphaned_reasoning() {
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("u1"),
            reasoning("think-u1", "enc-u1"),
            ConversationItem::assistant("a1", vec![]),
            ConversationItem::user("u2"),
            ConversationItem::assistant("a2", vec![]),
        ];
        let split = split_for_compact(&items, 1).unwrap();
        assert!(matches!(split.tail[0], ConversationItem::User(_)));
        assert!(split
            .prefix
            .iter()
            .any(|item| matches!(item, ConversationItem::Reasoning(_))));

        let mut compacted = vec![split.system, ConversationItem::system_reminder("summary")];
        compacted.extend(split.tail);
        assert!(matches!(compacted[0], ConversationItem::System(_)));
        assert!(matches!(compacted[1], ConversationItem::SystemReminder(_)));
        assert!(matches!(compacted[2], ConversationItem::User(_)));
        assert!(!compacted
            .iter()
            .any(|item| matches!(item, ConversationItem::Reasoning(_))));
        assert!(!compacted
            .iter()
            .any(|item| matches!(item, ConversationItem::Assistant(a) if a.content == "summary")));
    }

    #[test]
    fn reasoning_only_completed_turn_stays_after_kept_user() {
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("u1"),
            ConversationItem::assistant("a1", vec![]),
            ConversationItem::user("u2"),
            reasoning("think-u2", "enc-u2"),
        ];
        let split = split_for_compact(&items, 1).unwrap();
        assert!(matches!(split.tail[0], ConversationItem::User(_)));
        assert!(matches!(split.tail[1], ConversationItem::Reasoning(_)));
    }
}
