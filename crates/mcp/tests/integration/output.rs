use std::path::PathBuf;
use std::sync::Mutex;

use mcp::render_result;
use protocol::InvocationOutcome;
use rmcp::model::{
    AudioContent, CallToolResult, ContentBlock, ImageContent, Resource, ResourceContents,
};
use tools::{ImageStore, ToolRunResult};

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

const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xE0, 0x51, 0xB2, 0x00,
    0x00, 0x00, 0xA4, 0x00, 0x67, 0x98, 0xD0, 0xE0, 0x98, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
    0x44, 0xAE, 0x42, 0x60, 0x82,
];

const TINY_PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGPgUbIAAACkAGeY0OCYAAAAAElFTkSuQmCC";

const STORED_PATH: &str = "/tmp/session.jsonl.images/one.png";

struct RecordingStore {
    fitted: Mutex<Vec<Vec<u8>>>,
}

impl RecordingStore {
    fn new() -> Self {
        Self {
            fitted: Mutex::new(Vec::new()),
        }
    }

    fn recorded(&self) -> Vec<Vec<u8>> {
        self.fitted.lock().expect("fitted bytes").clone()
    }
}

impl ImageStore for RecordingStore {
    fn store_fitted(&self, fitted: &protocol::FittedImage) -> Result<PathBuf, String> {
        self.fitted
            .lock()
            .expect("fitted bytes")
            .push(fitted.bytes.clone());
        Ok(PathBuf::from(STORED_PATH))
    }
}

fn render_with_store(result: CallToolResult, store: &RecordingStore) -> ToolRunResult {
    let blocks = mcp::prepare_image_blocks(&result.content, Some(store));
    mcp::render_result_with_images(result, blocks)
}

#[test]
fn image_block_becomes_a_stored_ref() {
    let store = RecordingStore::new();
    let mixed = render_with_store(
        CallToolResult::success(vec![
            ContentBlock::text("hello"),
            ContentBlock::image(TINY_PNG_B64, "image/png"),
            ContentBlock::audio("BBBB", "audio/wav"),
        ]),
        &store,
    );
    assert!(mixed.ok);
    assert_eq!(mixed.outcome, InvocationOutcome::Succeeded);
    assert_eq!(
        mixed.prompt_text,
        "hello[image image/png][omitted audio audio/wav]"
    );
    assert!(!mixed.prompt_text.contains(TINY_PNG_B64));
    assert!(!mixed.prompt_text.contains("BBBB"));
    assert_eq!(mixed.images.len(), 1);
    assert_eq!(mixed.images[0], protocol::ImageRef::path(STORED_PATH));
    assert_eq!(store.recorded(), vec![TINY_PNG.to_vec()]);

    let bad_store = RecordingStore::new();
    let bad = render_with_store(
        CallToolResult::success(vec![ContentBlock::image("@@@@", "image/png")]),
        &bad_store,
    );
    assert!(bad.ok);
    assert_eq!(bad.outcome, InvocationOutcome::Succeeded);
    assert_eq!(bad.prompt_text, "[omitted image image/png]");
    assert!(bad.images.is_empty());
    assert!(bad_store.recorded().is_empty());

    let ordered_store = RecordingStore::new();
    let ordered = render_with_store(
        CallToolResult::success(vec![
            ContentBlock::image("@@@@", "image/png"),
            ContentBlock::text("caption"),
            ContentBlock::image(TINY_PNG_B64, "image/png"),
        ]),
        &ordered_store,
    );
    assert!(ordered.ok);
    assert_eq!(ordered.outcome, InvocationOutcome::Succeeded);
    assert_eq!(
        ordered.prompt_text,
        "[omitted image image/png]caption[image image/png]"
    );
    assert_eq!(ordered.images.len(), 1);
    assert_eq!(ordered.images[0], protocol::ImageRef::path(STORED_PATH));
    assert_eq!(ordered_store.recorded(), vec![TINY_PNG.to_vec()]);
}
