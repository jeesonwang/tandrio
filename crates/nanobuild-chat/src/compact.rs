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

pub const CONTINUATION_PREFIX: &str =
    "This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation.\n\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactAssembleError {
    MissingSystem,
}

pub fn last_user_index(items: &[ConversationItem]) -> Option<usize> {
    items
        .iter()
        .rposition(|item| matches!(item, ConversationItem::User(_)))
}

pub fn is_compactable(items: &[ConversationItem]) -> bool {
    let last_user = last_user_index(items);
    items.iter().enumerate().any(|(i, item)| match item {
        ConversationItem::User(_) => last_user != Some(i),
        ConversationItem::Assistant(_)
        | ConversationItem::ToolResult(_)
        | ConversationItem::Reasoning(_)
        | ConversationItem::BackendToolCall(_) => true,
        ConversationItem::System(_) | ConversationItem::SystemReminder(_) => false,
    })
}

pub fn assemble_compacted_history(
    items: &[ConversationItem],
    summary_text: &str,
) -> Result<Vec<ConversationItem>, CompactAssembleError> {
    match items.first() {
        Some(ConversationItem::System(_)) => {}
        _ => return Err(CompactAssembleError::MissingSystem),
    }
    let mut out = Vec::with_capacity(3);
    out.push(items[0].clone());
    if let Some(index) = last_user_index(items) {
        out.push(items[index].clone());
    }
    out.push(ConversationItem::system_reminder(format!(
        "{CONTINUATION_PREFIX}{summary_text}"
    )));
    Ok(out)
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

    fn tool_pair(id: &str, out: &str) -> (ConversationItem, ConversationItem) {
        (
            ConversationItem::assistant(
                "",
                vec![ToolCall {
                    id: id.into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result(id, out),
        )
    }

    #[test]
    fn compactable_table() {
        assert!(!is_compactable(&[]));
        assert!(!is_compactable(&[ConversationItem::system("sys")]));
        assert!(!is_compactable(&[
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
        ]));
        let (asst, tool) = tool_pair("c", "out");
        assert!(is_compactable(&[
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            asst.clone(),
            tool.clone(),
        ]));
        assert!(is_compactable(&[
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::assistant("a1", vec![]),
            ConversationItem::indexed_user("u2", 2),
            asst,
            tool,
        ]));
        assert!(!is_compactable(&[
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u2", 2),
            ConversationItem::system_reminder("old summary"),
        ]));
        assert!(is_compactable(&[
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u2", 2),
            ConversationItem::system_reminder("old summary"),
            ConversationItem::indexed_user("u3", 3),
            ConversationItem::assistant("a3", vec![]),
        ]));
    }

    #[test]
    fn assemble_keeps_last_user_and_drops_tools() {
        let (a1, t1) = tool_pair("1", "out1");
        let (a2, t2) = tool_pair("2", "out2");
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            a1,
            t1,
            ConversationItem::indexed_user("u2", 2),
            a2,
            t2,
        ];
        let out = assemble_compacted_history(&items, "did work").unwrap();
        assert_eq!(out.len(), 3);
        assert!(matches!(&out[0], ConversationItem::System(s) if s.content == "sys"));
        assert!(matches!(
            &out[1],
            ConversationItem::User(u) if u.content == "u2" && u.prompt_index == Some(2)
        ));
        assert!(matches!(
            &out[2],
            ConversationItem::SystemReminder(r)
                if r.content.starts_with(CONTINUATION_PREFIX) && r.content.ends_with("did work")
        ));
        assert!(!out.iter().any(|i| matches!(i, ConversationItem::ToolResult(_))));
        assert!(!out.iter().any(|i| matches!(i, ConversationItem::Assistant(_))));
        assert!(!out
            .iter()
            .any(|i| matches!(i, ConversationItem::User(u) if u.content == "u1")));
    }

    #[test]
    fn assemble_without_user_is_system_plus_reminder() {
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::assistant("orphan", vec![]),
        ];
        let out = assemble_compacted_history(&items, "sum").unwrap();
        assert_eq!(out.len(), 2);
        assert!(matches!(&out[0], ConversationItem::System(_)));
        assert!(matches!(&out[1], ConversationItem::SystemReminder(_)));
    }

    #[test]
    fn assemble_rejects_missing_system() {
        let items = vec![
            ConversationItem::user("u"),
            ConversationItem::assistant("a", vec![]),
        ];
        assert_eq!(
            assemble_compacted_history(&items, "sum"),
            Err(CompactAssembleError::MissingSystem)
        );
    }

    #[test]
    fn reasoning_is_droppable_and_does_not_enter_skeleton() {
        let reasoning = ConversationItem::Reasoning(nanobuild_types::ReasoningItem {
            scope: nanobuild_types::ProviderScope::new(
                nanobuild_types::ApiBackend::Messages,
                "anthropic",
                "claude-test",
            ),
            text: Some("think".into()),
            encrypted: Some("secret-enc".into()),
            id: None,
            raw: None,
        });
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            reasoning,
            ConversationItem::assistant("a1", vec![]),
        ];
        assert!(is_compactable(&items));
        let out = assemble_compacted_history(&items, "sum").unwrap();
        assert!(!out
            .iter()
            .any(|i| matches!(i, ConversationItem::Reasoning(_))));
        assert!(matches!(&out[1], ConversationItem::User(u) if u.content == "u1"));
    }
}
