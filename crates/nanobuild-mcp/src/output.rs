use nanobuild_tools::ToolRunResult;
use nanobuild_types::InvocationOutcome;
use rmcp::model::{CallToolResult, ContentBlock, ResourceContents};

use crate::{MAX_PROMPT_TEXT_BYTES, MAX_SUMMARY_BYTES};

const TRUNCATION_NOTICE: &str = "\n[truncated]";

pub fn render_result(result: CallToolResult) -> ToolRunResult {
    let is_error = result.is_error.unwrap_or(false);
    let mut parts = Vec::new();
    for block in &result.content {
        if let Some(part) = render_block(block) {
            parts.push(part);
        }
    }
    let mut prompt = parts.concat();
    if let Some(structured) = &result.structured_content {
        if let Ok(compact) = serde_json::to_string(structured) {
            let duplicate = prompt == compact || parts.iter().any(|part| part == &compact);
            if !duplicate {
                if prompt.is_empty() {
                    prompt = compact;
                } else {
                    prompt.push('\n');
                    prompt.push_str(&compact);
                }
            }
        }
    }

    let prompt_text = truncate_prompt(&prompt);
    let summary = if is_error {
        truncate_utf8("mcp tool error", MAX_SUMMARY_BYTES)
    } else if prompt_text.is_empty() {
        "mcp tool result".to_string()
    } else {
        truncate_utf8(&prompt_text, MAX_SUMMARY_BYTES)
    };
    if is_error {
        ToolRunResult::from_outcome(InvocationOutcome::Failed, prompt_text, summary)
    } else {
        ToolRunResult::from_outcome(InvocationOutcome::Succeeded, prompt_text, summary)
    }
}

fn render_block(block: &ContentBlock) -> Option<String> {
    match block {
        ContentBlock::Text(text) => Some(text.text.clone()),
        ContentBlock::Image(image) => Some(format!("[omitted image {}]", image.mime_type)),
        ContentBlock::Audio(audio) => Some(format!("[omitted audio {}]", audio.mime_type)),
        ContentBlock::ResourceLink(link) => Some(format!("[resource_link {}]", link.uri)),
        ContentBlock::Resource(resource) => match &resource.resource {
            ResourceContents::TextResourceContents { text, .. } => Some(text.clone()),
            ResourceContents::BlobResourceContents { mime_type, .. } => {
                let mime = mime_type.as_deref().unwrap_or("application/octet-stream");
                Some(format!("[omitted blob {mime}]"))
            }
            _ => None,
        },
        _ => None,
    }
}

fn truncate_prompt(text: &str) -> String {
    if text.len() <= MAX_PROMPT_TEXT_BYTES {
        return text.to_string();
    }
    let notice_len = TRUNCATION_NOTICE.len();
    let budget = MAX_PROMPT_TEXT_BYTES.saturating_sub(notice_len);
    let mut truncated = truncate_utf8(text, budget);
    truncated.push_str(TRUNCATION_NOTICE);
    truncated
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}
