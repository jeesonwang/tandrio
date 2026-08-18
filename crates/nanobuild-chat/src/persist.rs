use std::io::BufRead;
use std::path::Path;

use nanobuild_types::ConversationItem;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::ChatResult;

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
                    tracing::warn!(%err, line = trimmed, "skipping malformed JSONL line");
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

pub(crate) fn fill_missing_tool_results(
    items: &mut Vec<ConversationItem>,
) -> Vec<ConversationItem> {
    let mut pending = Vec::new();
    for item in items.iter() {
        match item {
            ConversationItem::Assistant(assistant) => {
                for call in &assistant.tool_calls {
                    pending.push(call.id.clone());
                }
            }
            ConversationItem::ToolResult(result) => {
                if let Some(idx) = pending.iter().position(|id| id == &result.tool_call_id) {
                    pending.remove(idx);
                }
            }
            _ => {}
        }
    }
    let synthesized: Vec<ConversationItem> = pending
        .into_iter()
        .map(|id| ConversationItem::tool_result(id, "interrupted"))
        .collect();
    items.extend(synthesized.iter().cloned());
    synthesized
}

pub(crate) async fn write_item<W: AsyncWrite + Unpin>(
    writer: &mut W,
    item: &ConversationItem,
) -> ChatResult<()> {
    let mut line = serde_json::to_vec(item)?;
    line.push(b'\n');
    writer.write_all(&line).await?;
    writer.flush().await?;
    Ok(())
}
