use nanobuild_mcp::render_result;
use nanobuild_types::InvocationOutcome;
use rmcp::model::{
    AudioContent, CallToolResult, ContentBlock, ImageContent, Resource, ResourceContents,
};

const MAX_PROMPT: usize = 256 * 1024;

fn success_text(text: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(text)])
}

#[test]
fn truncates_256_kib_on_utf8_boundary_with_chinese() {
    let mut text = "a".repeat(MAX_PROMPT - 2);
    text.push('中');
    assert!(text.len() > MAX_PROMPT);

    let result = render_result(success_text(text));
    assert!(result.ok);
    assert!(result.prompt_text.len() <= MAX_PROMPT);
    assert!(result
        .prompt_text
        .is_char_boundary(result.prompt_text.len()));
    assert!(result.prompt_text.contains("[truncated]"));
    assert!(!result.prompt_text.contains('中'));
}

#[test]
fn keeps_prompt_at_256_kib_without_truncation_notice() {
    let text = "b".repeat(MAX_PROMPT);
    let result = render_result(success_text(text));
    assert_eq!(result.prompt_text.len(), MAX_PROMPT);
    assert!(!result.prompt_text.contains("[truncated]"));
}

#[test]
fn structured_content_only() {
    let mut call = CallToolResult::success(Vec::new());
    call.structured_content = Some(serde_json::json!({"n": 1}));
    let result = render_result(call);
    assert!(result.ok);
    assert_eq!(result.prompt_text, "{\"n\":1}");
}

#[test]
fn text_and_structured_same_are_not_duplicated() {
    let json = serde_json::json!({"n": 1});
    let compact = serde_json::to_string(&json).unwrap();
    let mut call = CallToolResult::success(vec![ContentBlock::text(compact)]);
    call.structured_content = Some(json);
    let result = render_result(call);
    assert_eq!(result.prompt_text, "{\"n\":1}");
}

#[test]
fn text_and_structured_different_are_appended() {
    let mut call = CallToolResult::success(vec![ContentBlock::text("hello")]);
    call.structured_content = Some(serde_json::json!({"n": 1}));
    let result = render_result(call);
    assert_eq!(result.prompt_text, "hello\n{\"n\":1}");
}

#[test]
fn is_error_sets_failed_outcome() {
    let result = render_result(CallToolResult::error(vec![ContentBlock::text("boom")]));
    assert!(!result.ok);
    assert_eq!(result.outcome, InvocationOutcome::Failed);
    assert_eq!(result.prompt_text, "boom");
    assert_eq!(result.summary, "mcp tool error");
}

#[test]
fn no_text_block_is_empty_success() {
    let result = render_result(CallToolResult::success(Vec::new()));
    assert!(result.ok);
    assert!(result.prompt_text.is_empty());
    assert_eq!(result.outcome, InvocationOutcome::Succeeded);
}

#[test]
fn omits_image_audio_and_blob() {
    let mut call = CallToolResult::success(vec![
        ContentBlock::Image(ImageContent::new("AAAA", "image/png")),
        ContentBlock::Audio(AudioContent::new("BBBB", "audio/wav")),
        ContentBlock::Resource(rmcp::model::EmbeddedResource::new(
            ResourceContents::BlobResourceContents {
                uri: "file:///x.bin".into(),
                mime_type: Some("application/octet-stream".into()),
                blob: "CCCC".into(),
                meta: None,
            },
        )),
        ContentBlock::ResourceLink(Resource::new("https://example.test/doc", "doc")),
        ContentBlock::Resource(rmcp::model::EmbeddedResource::new(ResourceContents::text(
            "embedded",
            "file:///note.txt",
        ))),
    ]);
    call.structured_content = None;
    let result = render_result(call);
    assert!(result.prompt_text.contains("[omitted image image/png]"));
    assert!(result.prompt_text.contains("[omitted audio audio/wav]"));
    assert!(result
        .prompt_text
        .contains("[omitted blob application/octet-stream]"));
    assert!(result
        .prompt_text
        .contains("[resource_link https://example.test/doc]"));
    assert!(result.prompt_text.contains("embedded"));
    assert!(!result.prompt_text.contains("AAAA"));
    assert!(!result.prompt_text.contains("BBBB"));
    assert!(!result.prompt_text.contains("CCCC"));
}
