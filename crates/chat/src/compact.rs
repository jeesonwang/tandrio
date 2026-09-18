use protocol::ConversationItem;

use crate::usage::estimate_items_tokens;

pub const CONTINUATION_PREFIX: &str =
    "This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation.\n\n";

/// Local token estimate (bytes/4) kept after the last real user turn.
pub const WORKING_TAIL_TOKEN_BUDGET: u64 = 16_000;

#[derive(Debug, Clone)]
pub struct CompactAssembleOptions {
    pub tail_token_budget: u64,
    pub extra_reminders: Vec<String>,
}

impl Default for CompactAssembleOptions {
    fn default() -> Self {
        Self {
            tail_token_budget: WORKING_TAIL_TOKEN_BUDGET,
            extra_reminders: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactAssembleError {
    MissingSystem,
}

pub fn last_user_index(items: &[ConversationItem]) -> Option<usize> {
    items.iter().rposition(|item| {
        matches!(item, ConversationItem::User(_)) && !item.is_environment_context()
    })
}

pub fn is_compactable(items: &[ConversationItem]) -> bool {
    let last_user = last_user_index(items);
    items.iter().enumerate().any(|(i, item)| match item {
        ConversationItem::User(_) if item.is_environment_context() => false,
        ConversationItem::User(_) => last_user != Some(i),
        ConversationItem::Assistant(_)
        | ConversationItem::ToolResult(_)
        | ConversationItem::Reasoning(_)
        | ConversationItem::BackendToolCall(_) => true,
        ConversationItem::System(_)
        | ConversationItem::SystemReminder(_)
        | ConversationItem::SessionMeta(_) => false,
    })
}

pub fn assemble_compacted_history(
    items: &[ConversationItem],
    summary_text: &str,
) -> Result<Vec<ConversationItem>, CompactAssembleError> {
    assemble_compacted_history_with(items, summary_text, CompactAssembleOptions::default())
}

pub fn assemble_compacted_history_with(
    items: &[ConversationItem],
    summary_text: &str,
    options: CompactAssembleOptions,
) -> Result<Vec<ConversationItem>, CompactAssembleError> {
    match items.first() {
        Some(ConversationItem::System(_)) => {}
        _ => return Err(CompactAssembleError::MissingSystem),
    }
    let mut out = Vec::with_capacity(4);
    out.push(items[0].clone());
    if let Some(index) = last_user_index(items) {
        out.push(items[index].clone());
        out.extend(select_working_tail(
            &items[index + 1..],
            options.tail_token_budget,
        ));
    }
    out.push(ConversationItem::system_reminder(format!(
        "{CONTINUATION_PREFIX}{summary_text}"
    )));
    for reminder in options.extra_reminders {
        if !reminder.is_empty() {
            out.push(ConversationItem::system_reminder(reminder));
        }
    }
    Ok(out)
}

fn is_keepable_tail_item(item: &ConversationItem) -> bool {
    matches!(
        item,
        ConversationItem::Assistant(_)
            | ConversationItem::ToolResult(_)
            | ConversationItem::Reasoning(_)
            | ConversationItem::BackendToolCall(_)
    )
}

pub fn select_working_tail(tail: &[ConversationItem], max_tokens: u64) -> Vec<ConversationItem> {
    let keepable: Vec<ConversationItem> = tail
        .iter()
        .filter(|item| is_keepable_tail_item(item))
        .cloned()
        .collect();
    if keepable.is_empty() || max_tokens == 0 {
        return Vec::new();
    }
    if estimate_items_tokens(&keepable) <= max_tokens {
        return keepable;
    }

    let mut start = keepable.len();
    for index in (0..keepable.len()).rev() {
        if estimate_items_tokens(&keepable[index..]) <= max_tokens {
            start = index;
        } else {
            break;
        }
    }
    while start < keepable.len() && matches!(keepable[start], ConversationItem::ToolResult(_)) {
        start += 1;
    }
    if start >= keepable.len() {
        return Vec::new();
    }
    keepable[start..].to_vec()
}

/// Drop Assistant/Tool/Reasoning/BackendToolCall between the last real User and
/// the continuation reminder. Other item types in that span are kept.
pub fn drop_working_tail(items: Vec<ConversationItem>) -> Vec<ConversationItem> {
    let Some(user_idx) = last_user_index(&items) else {
        return items;
    };
    let Some(cont_idx) = items.iter().position(|item| {
        matches!(
            item,
            ConversationItem::SystemReminder(r) if r.content.starts_with(CONTINUATION_PREFIX)
        )
    }) else {
        return items;
    };
    items
        .into_iter()
        .enumerate()
        .filter(|(i, item)| {
            if *i <= user_idx || *i >= cont_idx {
                return true;
            }
            !is_keepable_tail_item(item)
        })
        .map(|(_, item)| item)
        .collect()
}

/// Remove compaction extra reminders whose content starts with any of `prefixes`.
/// Continuation reminders are always kept.
pub fn drop_extra_compaction_reminders(
    items: Vec<ConversationItem>,
    prefixes: &[&str],
) -> Vec<ConversationItem> {
    items
        .into_iter()
        .filter(|item| match item {
            ConversationItem::SystemReminder(r) => {
                if r.content.starts_with(CONTINUATION_PREFIX) {
                    return true;
                }
                !prefixes.iter().any(|prefix| r.content.starts_with(prefix))
            }
            _ => true,
        })
        .collect()
}

fn rewind_user_index(item: &ConversationItem) -> Option<u64> {
    match item {
        ConversationItem::User(user) if !item.is_environment_context() => user.prompt_index,
        _ => None,
    }
}

fn skip_rewind_history_item(item: &ConversationItem) -> bool {
    item.is_environment_context()
        || matches!(
            item,
            ConversationItem::System(_)
                | ConversationItem::SessionMeta(_)
                | ConversationItem::SystemReminder(_)
        )
}

/// Merge a compact-era live snapshot into the rewind archive.
///
/// First compact (empty archive) stores `live` verbatim. Later snapshots keep
/// the prefix through the last archived user, then merge that user's later
/// assistant/tool tail (same-prompt second compact) and any newer users.
/// System / env / session-meta / compaction reminders from live are skipped
/// so the assembled skeleton is not duplicated.
pub fn merge_rewind_history(
    archive: &[ConversationItem],
    live: &[ConversationItem],
) -> Vec<ConversationItem> {
    if archive.is_empty() {
        return live.to_vec();
    }
    let Some(last) = archive.iter().rev().find_map(rewind_user_index) else {
        return live.to_vec();
    };
    let Some(archive_user_pos) = archive
        .iter()
        .rposition(|item| rewind_user_index(item) == Some(last))
    else {
        return live.to_vec();
    };
    let archive_tail = filtered_rewind_tail(&archive[archive_user_pos + 1..]);
    let Some(live_user_pos) = live
        .iter()
        .rposition(|item| rewind_user_index(item) == Some(last))
    else {
        let Some(start) = live
            .iter()
            .position(|item| rewind_user_index(item).is_some_and(|index| index > last))
        else {
            return archive.to_vec();
        };
        let mut out = archive[..=archive_user_pos].to_vec();
        out.extend(archive_tail);
        out.extend(filtered_rewind_tail(&live[start..]));
        return out;
    };
    let live_tail = filtered_rewind_tail(&live[live_user_pos + 1..]);
    let mut out = archive[..=archive_user_pos].to_vec();
    out.extend(merge_rewind_tails(&archive_tail, &live_tail));
    out
}

fn filtered_rewind_tail(items: &[ConversationItem]) -> Vec<ConversationItem> {
    items
        .iter()
        .filter(|item| !skip_rewind_history_item(item))
        .cloned()
        .collect()
}

fn merge_rewind_tails(
    archive_tail: &[ConversationItem],
    live_tail: &[ConversationItem],
) -> Vec<ConversationItem> {
    if live_tail.is_empty() {
        return archive_tail.to_vec();
    }
    if archive_tail.is_empty() || live_tail.starts_with(archive_tail) {
        return live_tail.to_vec();
    }
    // Working tail is a budgeted suffix, so live may overlap the archive tail
    // rather than extend it as a prefix.
    if archive_tail.starts_with(live_tail) || archive_tail.ends_with(live_tail) {
        return archive_tail.to_vec();
    }
    let max = archive_tail.len().min(live_tail.len());
    for overlap in (1..=max).rev() {
        if archive_tail[archive_tail.len() - overlap..] == live_tail[..overlap] {
            let mut out = archive_tail.to_vec();
            out.extend(live_tail[overlap..].iter().cloned());
            return out;
        }
    }
    let mut out = archive_tail.to_vec();
    out.extend(live_tail.iter().cloned());
    out
}

/// Replace archive System / environment context / SessionMeta with live's
/// current envelope so `/rewind` does not restore a stale prompt, cwd, or title.
pub fn overlay_live_envelope(
    mut history: Vec<ConversationItem>,
    live: &[ConversationItem],
) -> Vec<ConversationItem> {
    if let Some(system) = live
        .iter()
        .find(|item| matches!(item, ConversationItem::System(_)))
    {
        match history.first_mut() {
            Some(ConversationItem::System(_)) => history[0] = system.clone(),
            _ => history.insert(0, system.clone()),
        }
    }
    history.retain(|item| {
        !item.is_environment_context() && !matches!(item, ConversationItem::SessionMeta(_))
    });
    if let Some(ConversationItem::User(env)) =
        live.iter().find(|item| item.is_environment_context())
    {
        protocol::apply_environment_context(&mut history, env.content.clone());
    }
    let metas: Vec<ConversationItem> = live
        .iter()
        .filter(|item| matches!(item, ConversationItem::SessionMeta(_)))
        .cloned()
        .collect();
    if !metas.is_empty() {
        let insert_at = history
            .iter()
            .position(ConversationItem::is_environment_context)
            .map(|idx| idx + 1)
            .unwrap_or_else(|| match history.first() {
                Some(ConversationItem::System(_)) => 1,
                _ => 0,
            });
        history.splice(insert_at..insert_at, metas);
    }
    history
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::ToolCall;

    fn tool_pair(id: &str, out: impl AsRef<str>) -> (ConversationItem, ConversationItem) {
        (
            ConversationItem::assistant(
                "",
                vec![ToolCall {
                    id: id.into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result(id, out.as_ref()),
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
    fn assemble_keeps_last_user_and_budgeted_working_tail() {
        let (a1, t1) = tool_pair("1", "out1");
        let (a2, t2) = tool_pair("2", "out2");
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            a1,
            t1,
            ConversationItem::indexed_user("u2", 2),
            a2.clone(),
            t2.clone(),
        ];
        let out = assemble_compacted_history(&items, "did work").unwrap();
        assert!(matches!(&out[0], ConversationItem::System(s) if s.content == "sys"));
        assert!(matches!(
            &out[1],
            ConversationItem::User(u) if u.content == "u2" && u.prompt_index == Some(2)
        ));
        assert_eq!(out[2], a2);
        assert_eq!(out[3], t2);
        assert!(matches!(
            &out[4],
            ConversationItem::SystemReminder(r)
                if r.content.starts_with(CONTINUATION_PREFIX) && r.content.ends_with("did work")
        ));
        assert!(!out
            .iter()
            .any(|i| matches!(i, ConversationItem::User(u) if u.content == "u1")));
        assert!(!out.iter().any(|i| matches!(
            i,
            ConversationItem::ToolResult(t) if t.tool_call_id == "1"
        )));
    }

    #[test]
    fn assemble_drops_working_tail_over_token_budget() {
        let (asst, tool) = tool_pair("big", "x".repeat(70_000));
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            asst,
            tool,
        ];
        let out = assemble_compacted_history_with(
            &items,
            "sum",
            CompactAssembleOptions {
                tail_token_budget: 16_000,
                extra_reminders: Vec::new(),
            },
        )
        .unwrap();
        assert!(matches!(&out[0], ConversationItem::System(_)));
        assert!(matches!(&out[1], ConversationItem::User(_)));
        assert!(matches!(&out[2], ConversationItem::SystemReminder(_)));
        assert!(!out
            .iter()
            .any(|i| matches!(i, ConversationItem::ToolResult(_))));
        assert!(!out
            .iter()
            .any(|i| matches!(i, ConversationItem::Assistant(_))));
    }

    #[test]
    fn assemble_does_not_start_working_tail_on_orphaned_tool_result() {
        let asst = ConversationItem::assistant(
            "",
            vec![ToolCall {
                id: "call".into(),
                name: "bash".into(),
                arguments: "{}".into(),
            }],
        );
        let huge = ConversationItem::tool_result("call", "y".repeat(70_000));
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            asst,
            huge,
        ];
        let out = assemble_compacted_history_with(
            &items,
            "sum",
            CompactAssembleOptions {
                tail_token_budget: 100,
                extra_reminders: Vec::new(),
            },
        )
        .unwrap();
        assert!(!out
            .iter()
            .any(|i| matches!(i, ConversationItem::ToolResult(_))));
        assert!(!out
            .iter()
            .any(|i| matches!(i, ConversationItem::Assistant(_))));
    }

    #[test]
    fn assemble_skips_old_reminders_in_working_tail() {
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::system_reminder("old discovery"),
            ConversationItem::assistant("a1", vec![]),
        ];
        let out = assemble_compacted_history(&items, "sum").unwrap();
        assert!(matches!(&out[1], ConversationItem::User(_)));
        assert!(matches!(&out[2], ConversationItem::Assistant(a) if a.content == "a1"));
        assert!(matches!(
            &out[3],
            ConversationItem::SystemReminder(r) if r.content.starts_with(CONTINUATION_PREFIX)
        ));
        assert!(!out.iter().any(|i| matches!(
            i,
            ConversationItem::SystemReminder(r) if r.content == "old discovery"
        )));
    }

    #[test]
    fn assemble_appends_extra_reminders_after_summary() {
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::assistant("a1", vec![]),
        ];
        let out = assemble_compacted_history_with(
            &items,
            "sum",
            CompactAssembleOptions {
                tail_token_budget: 16_000,
                extra_reminders: vec!["AGENTS.md body".into(), "task b-1 running".into()],
            },
        )
        .unwrap();
        let reminders: Vec<&str> = out
            .iter()
            .filter_map(|i| match i {
                ConversationItem::SystemReminder(r) => Some(r.content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(reminders.len(), 3);
        assert!(reminders[0].starts_with(CONTINUATION_PREFIX));
        assert_eq!(reminders[1], "AGENTS.md body");
        assert_eq!(reminders[2], "task b-1 running");
    }

    #[test]
    fn environment_prefix_is_not_a_real_user_turn() {
        let env = ConversationItem::user(format!(
            "{}<cwd>/repo</cwd>{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
        ));
        assert!(!is_compactable(&[
            ConversationItem::system("sys"),
            env.clone(),
        ]));
        assert!(!is_compactable(&[
            ConversationItem::system("sys"),
            env.clone(),
            ConversationItem::indexed_user("u1", 1),
        ]));
        assert_eq!(
            last_user_index(&[
                ConversationItem::system("sys"),
                env,
                ConversationItem::indexed_user("u1", 1),
            ]),
            Some(2)
        );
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
    fn earlier_reasoning_is_dropped_and_last_turn_reasoning_stays_in_tail() {
        let earlier = ConversationItem::Reasoning(protocol::ReasoningItem {
            scope: protocol::ProviderScope::new(
                protocol::ApiBackend::Messages,
                "anthropic",
                "claude-test",
            ),
            text: Some("old think".into()),
            encrypted: Some("secret-enc".into()),
            id: None,
            raw: None,
        });
        let latest = ConversationItem::Reasoning(protocol::ReasoningItem {
            scope: protocol::ProviderScope::new(
                protocol::ApiBackend::Messages,
                "anthropic",
                "claude-test",
            ),
            text: Some("latest think".into()),
            encrypted: None,
            id: None,
            raw: None,
        });
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            earlier,
            ConversationItem::assistant("a1", vec![]),
            ConversationItem::indexed_user("u2", 2),
            latest,
            ConversationItem::assistant("a2", vec![]),
        ];
        assert!(is_compactable(&items));
        let out = assemble_compacted_history(&items, "sum").unwrap();
        assert!(!out.iter().any(|i| matches!(
            i,
            ConversationItem::Reasoning(r) if r.text.as_deref() == Some("old think")
        )));
        assert!(out.iter().any(|i| matches!(
            i,
            ConversationItem::Reasoning(r) if r.text.as_deref() == Some("latest think")
        )));
        assert!(matches!(&out[1], ConversationItem::User(u) if u.content == "u2"));
        assert!(!out.iter().any(|i| matches!(
            i,
            ConversationItem::Assistant(a) if a.content == "a1"
        )));
    }

    #[test]
    fn merge_rewind_history_first_compact_keeps_live() {
        let live = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::assistant("a1", vec![]),
            ConversationItem::indexed_user("u2", 2),
            ConversationItem::assistant("a2", vec![]),
        ];
        assert_eq!(merge_rewind_history(&[], &live), live);
    }

    #[test]
    fn merge_rewind_history_appends_users_after_compact_skeleton() {
        let archive = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::assistant("a1", vec![]),
            ConversationItem::indexed_user("u2", 2),
            ConversationItem::assistant("a2", vec![]),
            ConversationItem::indexed_user("u3", 3),
            ConversationItem::assistant("a3", vec![]),
        ];
        let live = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u3", 3),
            ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}sum")),
            ConversationItem::indexed_user("u4", 4),
            ConversationItem::assistant("a4", vec![]),
        ];
        let merged = merge_rewind_history(&archive, &live);
        let users: Vec<_> = merged
            .iter()
            .filter_map(|item| match item {
                ConversationItem::User(user) if !item.is_environment_context() => {
                    Some(user.content.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(users, ["u1", "u2", "u3", "u4"]);
        assert!(merged
            .iter()
            .any(|item| matches!(item, ConversationItem::Assistant(a) if a.content == "a1")));
        assert!(merged
            .iter()
            .any(|item| matches!(item, ConversationItem::Assistant(a) if a.content == "a4")));
        assert!(!merged.iter().any(|item| matches!(
            item,
            ConversationItem::SystemReminder(r) if r.content.starts_with(CONTINUATION_PREFIX)
        )));
    }

    #[test]
    fn merge_rewind_history_without_new_users_keeps_archive() {
        let archive = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::indexed_user("u2", 2),
        ];
        let live = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u2", 2),
            ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}sum")),
        ];
        let merged = merge_rewind_history(&archive, &live);
        let users: Vec<_> = merged.iter().filter_map(rewind_user_index).collect();
        assert_eq!(users, [1, 2]);
    }

    #[test]
    fn merge_rewind_history_appends_same_prompt_tool_tail() {
        let (old_asst, old_tool) = tool_pair("old", "first compact");
        let (new_asst, new_tool) = tool_pair("new", "second compact");
        let archive = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::assistant("a1", vec![]),
            ConversationItem::indexed_user("u2", 2),
            old_asst.clone(),
            old_tool.clone(),
        ];
        let live = vec![
            ConversationItem::system("sys-new"),
            ConversationItem::indexed_user("u2", 2),
            ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}sum")),
            new_asst.clone(),
            new_tool.clone(),
        ];
        let merged = merge_rewind_history(&archive, &live);
        assert!(merged
            .iter()
            .any(|item| matches!(item, ConversationItem::Assistant(a) if a.content == "a1")));
        assert_eq!(
            merged
                .iter()
                .filter(|item| matches!(item, ConversationItem::ToolResult(_)))
                .count(),
            2
        );
        assert!(merged.iter().any(|item| item == &old_tool));
        assert!(merged.iter().any(|item| item == &new_tool));
        assert!(!merged.iter().any(|item| matches!(
            item,
            ConversationItem::SystemReminder(r) if r.content.starts_with(CONTINUATION_PREFIX)
        )));
    }

    #[test]
    fn merge_rewind_history_overlaps_working_tail_suffix_without_duplicates() {
        let (old_asst, old_tool) = tool_pair("old", "dropped prefix");
        let (kept_asst, kept_tool) = tool_pair("kept", "working suffix");
        let (new_asst, new_tool) = tool_pair("new", "after compact");
        let archive = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::assistant("a1", vec![]),
            ConversationItem::indexed_user("u2", 2),
            old_asst.clone(),
            old_tool.clone(),
            kept_asst.clone(),
            kept_tool.clone(),
        ];
        let live = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u2", 2),
            ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}sum")),
            kept_asst.clone(),
            kept_tool.clone(),
            new_asst.clone(),
            new_tool.clone(),
            ConversationItem::indexed_user("u3", 3),
            ConversationItem::assistant("a3", vec![]),
        ];
        let merged = merge_rewind_history(&archive, &live);
        assert_eq!(
            tool_result_ids(&merged),
            ["old", "kept", "new"],
            "working-tail suffix must not duplicate kept tool results"
        );
        let cut = merged
            .iter()
            .position(|item| rewind_user_index(item) == Some(3))
            .unwrap();
        assert_eq!(tool_result_ids(&merged[..cut]), ["old", "kept", "new"]);
        assert!(merged.iter().any(|item| item == &old_tool));
        assert!(merged.iter().any(|item| item == &kept_tool));
        assert!(merged.iter().any(|item| item == &new_tool));

        let suffix_only = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u2", 2),
            kept_asst,
            kept_tool.clone(),
        ];
        let kept_archive = merge_rewind_history(&archive, &suffix_only);
        assert_eq!(tool_result_ids(&kept_archive), ["old", "kept"]);
    }

    fn tool_result_ids(items: &[ConversationItem]) -> Vec<&str> {
        items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::ToolResult(result) => Some(result.tool_call_id.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn overlay_live_envelope_replaces_system_env_and_session_meta() {
        let env_old = ConversationItem::user(format!(
            "{}<cwd>/old</cwd>{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
        ));
        let env_new = ConversationItem::user(format!(
            "{}<cwd>/new</cwd>{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
        ));
        let archive = vec![
            ConversationItem::system("sys-old"),
            env_old,
            ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: Some("old title".into()),
                manual: true,
            }),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::indexed_user("u2", 2),
        ];
        let live = vec![
            ConversationItem::system("sys-new"),
            env_new.clone(),
            ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: Some("renamed".into()),
                manual: true,
            }),
            ConversationItem::indexed_user("u2", 2),
            ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}sum")),
        ];
        let out = overlay_live_envelope(merge_rewind_history(&archive, &live), &live);
        assert!(matches!(&out[0], ConversationItem::System(s) if s.content == "sys-new"));
        assert!(out[1].is_environment_context());
        assert!(matches!(
            &out[1],
            ConversationItem::User(u) if u.content.contains("/new")
        ));
        assert!(matches!(
            &out[2],
            ConversationItem::SessionMeta(m) if m.title.as_deref() == Some("renamed")
        ));
        assert!(!out.iter().any(|item| matches!(
            item,
            ConversationItem::System(s) if s.content == "sys-old"
        )));
        assert!(!out.iter().any(|item| matches!(
            item,
            ConversationItem::SessionMeta(m) if m.title.as_deref() == Some("old title")
        )));
        let users: Vec<_> = out.iter().filter_map(rewind_user_index).collect();
        assert_eq!(users, [1, 2]);
    }

    #[test]
    fn drop_working_tail_keeps_continuation_and_user() {
        let (asst, tool) = tool_pair("t1", "out");
        let env = ConversationItem::user(format!(
            "{}<cwd>/repo</cwd>{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
        ));
        let items = vec![
            ConversationItem::system("sys"),
            env.clone(),
            ConversationItem::indexed_user("u2", 2),
            asst,
            tool,
            ConversationItem::system_reminder("old discovery"),
            ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}did work")),
            ConversationItem::system_reminder("AGENTS.md body"),
        ];
        let out = drop_working_tail(items);
        assert!(matches!(&out[0], ConversationItem::System(s) if s.content == "sys"));
        assert_eq!(out[1], env);
        assert!(matches!(
            &out[2],
            ConversationItem::User(u) if u.content == "u2" && u.prompt_index == Some(2)
        ));
        assert!(matches!(
            &out[3],
            ConversationItem::SystemReminder(r) if r.content == "old discovery"
        ));
        assert!(matches!(
            &out[4],
            ConversationItem::SystemReminder(r)
                if r.content.starts_with(CONTINUATION_PREFIX) && r.content.ends_with("did work")
        ));
        assert!(matches!(
            &out[5],
            ConversationItem::SystemReminder(r) if r.content == "AGENTS.md body"
        ));
        assert_eq!(out.len(), 6);
        assert!(!out
            .iter()
            .any(|i| matches!(i, ConversationItem::Assistant(_))));
        assert!(!out
            .iter()
            .any(|i| matches!(i, ConversationItem::ToolResult(_))));
    }

    #[test]
    fn drop_working_tail_without_continuation_is_unchanged() {
        let (asst, tool) = tool_pair("t1", "out");
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            asst.clone(),
            tool.clone(),
            ConversationItem::system_reminder("not a continuation"),
        ];
        assert_eq!(drop_working_tail(items.clone()), items);
    }

    #[test]
    fn drop_extra_compaction_reminders_keeps_continuation() {
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}sum")),
            ConversationItem::system_reminder("AGENTS_PREFIX: body"),
            ConversationItem::system_reminder("RUNTIME_PREFIX: tasks"),
            ConversationItem::system_reminder("keep me"),
        ];
        let out = drop_extra_compaction_reminders(items, &["AGENTS_PREFIX:", "RUNTIME_PREFIX:"]);
        let reminders: Vec<&str> = out
            .iter()
            .filter_map(|i| match i {
                ConversationItem::SystemReminder(r) => Some(r.content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(reminders.len(), 2);
        assert!(reminders[0].starts_with(CONTINUATION_PREFIX));
        assert_eq!(reminders[1], "keep me");
        assert!(matches!(&out[0], ConversationItem::System(_)));
        assert!(matches!(&out[1], ConversationItem::User(_)));
    }
}
