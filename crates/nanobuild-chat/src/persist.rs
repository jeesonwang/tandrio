use std::fmt;
use std::io::BufRead;
use std::path::Path;

use nanobuild_types::ConversationItem;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::ChatResult;

pub(crate) const SCHEMA_VERSION: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsonlErrorKind {
    Json,
    Utf8,
}

impl JsonlErrorKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Utf8 => "utf8",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MalformedJsonlSkip {
    line: u64,
    bytes: usize,
    kind: JsonlErrorKind,
}

impl MalformedJsonlSkip {
    fn new(line: u64, bytes: usize, kind: JsonlErrorKind) -> Self {
        Self { line, bytes, kind }
    }

    fn warn(self) {
        tracing::warn!(
            line = self.line,
            bytes = self.bytes,
            kind = self.kind.as_str(),
            "skipping malformed JSONL line"
        );
    }
}

impl fmt::Display for MalformedJsonlSkip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "line={} bytes={} kind={}",
            self.line,
            self.bytes,
            self.kind.as_str()
        )
    }
}

fn parse_jsonl_line(raw: &[u8]) -> Result<Option<ConversationItem>, JsonlErrorKind> {
    let text = std::str::from_utf8(raw).map_err(|_| JsonlErrorKind::Utf8)?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    serde_json::from_str(trimmed)
        .map(Some)
        .map_err(|_| JsonlErrorKind::Json)
}

pub(crate) fn read_jsonl(path: &Path) -> ChatResult<Vec<ConversationItem>> {
    let file = std::fs::File::open(path)?;
    let mut reader = std::io::BufReader::new(file);
    let mut items = Vec::new();
    let mut buf = Vec::new();
    let mut line = 0u64;
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        line += 1;
        let has_newline = buf.ends_with(&[b'\n']);
        match parse_jsonl_line(&buf) {
            Ok(None) => {}
            Ok(Some(item)) => items.push(item),
            Err(kind) => {
                if has_newline {
                    MalformedJsonlSkip::new(line, n, kind).warn();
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

#[cfg(test)]
mod tests {
    use super::*;

    const SENTINEL: &str = "SECRET_PAYLOAD_SHOULD_NOT_APPEAR";

    #[test]
    fn malformed_jsonl_log_fields_omit_payload() {
        let raw = format!(r#"{{"type":"{SENTINEL}"}}"#);
        let serde_err = serde_json::from_str::<ConversationItem>(&raw).unwrap_err();
        assert!(
            serde_err.to_string().contains(SENTINEL),
            "serde_json Display includes the variant; must not log %err"
        );

        let kind = parse_jsonl_line(raw.as_bytes()).unwrap_err();
        assert_eq!(kind, JsonlErrorKind::Json);
        let skip = MalformedJsonlSkip::new(2, raw.len(), kind);
        let rendered = skip.to_string();
        assert_eq!(rendered, format!("line=2 bytes={} kind=json", raw.len()));
        assert!(!rendered.contains(SENTINEL));

        let mut utf8_raw = SENTINEL.as_bytes().to_vec();
        utf8_raw.push(0xff);
        let kind = parse_jsonl_line(&utf8_raw).unwrap_err();
        assert_eq!(kind, JsonlErrorKind::Utf8);
        let skip = MalformedJsonlSkip::new(3, utf8_raw.len(), kind);
        assert_eq!(
            skip.to_string(),
            format!("line=3 bytes={} kind=utf8", utf8_raw.len())
        );
        assert!(!skip.to_string().contains(SENTINEL));
    }

    #[test]
    fn read_jsonl_skips_malformed_line_and_keeps_good_items() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
        let user = serde_json::to_string(&ConversationItem::user("hi")).unwrap();
        std::fs::write(
            &path,
            format!("{system}\n{{\"type\":\"{SENTINEL}\"}}\n{user}\n"),
        )
        .unwrap();

        let items = read_jsonl(&path).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0], ConversationItem::system("sys"));
        assert_eq!(items[1], ConversationItem::user("hi"));
    }
}
