use protocol::{ImageRef, InvocationOutcome};
use rmcp::model::{CallToolResult, ContentBlock, ImageContent, ResourceContents};
use tools::ToolRunResult;

use crate::{MAX_PROMPT_TEXT_BYTES, MAX_SUMMARY_BYTES};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreparedImageBlock {
    Stored {
        index: usize,
        image: ImageRef,
        mime: &'static str,
    },
    Omitted {
        index: usize,
        declared_mime: String,
    },
}

const TRUNCATION_NOTICE: &str = "\n[truncated]";

pub fn render_result(result: CallToolResult) -> ToolRunResult {
    render_result_with_images(result, Vec::new())
}

pub fn render_result_with_images(
    result: CallToolResult,
    blocks: Vec<PreparedImageBlock>,
) -> ToolRunResult {
    let is_error = result.is_error.unwrap_or(false);
    let mut parts = Vec::new();
    let mut images = Vec::new();
    for (index, block) in result.content.iter().enumerate() {
        if let Some(part) = render_block(block, index, &blocks, &mut images) {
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
    let run = if is_error {
        ToolRunResult::from_outcome(InvocationOutcome::Failed, prompt_text, summary)
    } else {
        ToolRunResult::from_outcome(InvocationOutcome::Succeeded, prompt_text, summary)
    };
    run.with_images(images)
}

fn render_block(
    block: &ContentBlock,
    index: usize,
    prepared: &[PreparedImageBlock],
    images: &mut Vec<ImageRef>,
) -> Option<String> {
    match block {
        ContentBlock::Text(text) => Some(text.text.clone()),
        ContentBlock::Image(image) => Some(render_image(image, index, prepared, images)),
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

fn render_image(
    image: &ImageContent,
    index: usize,
    prepared: &[PreparedImageBlock],
    images: &mut Vec<ImageRef>,
) -> String {
    match find_prepared(prepared, index) {
        Some(PreparedImageBlock::Stored {
            image: stored,
            mime,
            ..
        }) => {
            images.push(stored.clone());
            format!("[image {mime}]")
        }
        Some(PreparedImageBlock::Omitted { declared_mime, .. }) => {
            format!("[omitted image {declared_mime}]")
        }
        None => format!("[omitted image {}]", image.mime_type),
    }
}

fn find_prepared(prepared: &[PreparedImageBlock], index: usize) -> Option<&PreparedImageBlock> {
    prepared.iter().find(|block| prepared_index(block) == index)
}

fn prepared_index(block: &PreparedImageBlock) -> usize {
    match block {
        PreparedImageBlock::Stored { index, .. } => *index,
        PreparedImageBlock::Omitted { index, .. } => *index,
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
