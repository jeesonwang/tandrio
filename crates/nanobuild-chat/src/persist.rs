use std::io::BufRead;
use std::path::Path;

use nanobuild_types::ConversationItem;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::ChatResult;

pub(crate) const SCHEMA_VERSION: u32 = 2;

pub(crate) fn read_jsonl(path: &Path) -> ChatResult<Vec<ConversationItem>> {
    let file = std::fs::File::open(path)?;
    let mut reader = std::io::BufReader::new(file);
    let mut items = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let has_newline = line.ends_with('\n');
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<ConversationItem>(trimmed) {
            Ok(item) => items.push(item),
            Err(err) => {
                if has_newline {
                    tracing::warn!(%err, "skipping malformed JSONL line");
                }
            }
        }
    }
    Ok(items)
}

pub(crate) fn apply_current_system(items: &mut Vec<ConversationItem>, current_system: String) {
    match items
        .iter_mut()
        .find(|item| matches!(item, ConversationItem::System(_)))
    {
        Some(slot) => *slot = ConversationItem::system(current_system),
        None => items.insert(0, ConversationItem::system(current_system)),
    }
}

pub(crate) fn fill_missing_tool_results(items: &mut Vec<ConversationItem>) -> usize {
    let mut repairs = Vec::new();
    let mut index = 0;

    while index < items.len() {
        let ConversationItem::Assistant(assistant) = &items[index] else {
            index += 1;
            continue;
        };
        if assistant.tool_calls.is_empty() {
            index += 1;
            continue;
        }

        let call_ids: Vec<String> = assistant
            .tool_calls
            .iter()
            .map(|call| call.id.clone())
            .collect();
        let mut answered = std::collections::HashSet::new();
        let mut insert_at = index + 1;
        loop {
            match items.get(insert_at) {
                Some(ConversationItem::Reasoning(_) | ConversationItem::BackendToolCall(_)) => {
                    insert_at += 1;
                }
                Some(ConversationItem::ToolResult(result)) => {
                    answered.insert(result.tool_call_id.clone());
                    insert_at += 1;
                }
                _ => break,
            }
        }
        let synthesized: Vec<ConversationItem> = call_ids
            .into_iter()
            .filter(|id| !answered.contains(id))
            .map(|id| ConversationItem::tool_result(id, "interrupted"))
            .collect();
        if !synthesized.is_empty() {
            repairs.push((insert_at, synthesized));
        }
        index = insert_at;
    }

    let repaired = repairs.iter().map(|(_, items)| items.len()).sum();
    for (insert_at, synthesized) in repairs.into_iter().rev() {
        items.splice(insert_at..insert_at, synthesized);
    }
    repaired
}

pub(crate) async fn write_item<W: AsyncWrite + Unpin + ?Sized>(
    writer: &mut W,
    item: &ConversationItem,
) -> ChatResult<()> {
    let mut line = serde_json::to_vec(item)?;
    line.push(b'\n');
    writer.write_all(&line).await?;
    writer.flush().await?;
    Ok(())
}

pub(crate) async fn rewrite_jsonl(
    path: &Path,
    items: &[ConversationItem],
) -> ChatResult<tokio::fs::File> {
    let tmp = path.with_extension("jsonl.tmp");
    {
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)
            .await?;
        for item in items {
            write_item(&mut file, item).await?;
        }
    }
    tokio::fs::rename(&tmp, path).await?;
    Ok(tokio::fs::OpenOptions::new()
        .write(true)
        .append(true)
        .open(path)
        .await?)
}
