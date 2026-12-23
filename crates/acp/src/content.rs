//! Ordered, capability-checked ACP content. Metadata is retained, never promoted.
use crate::{AcpResult, ProtocolError, ServerLimits};
use agent_client_protocol::schema::{v1, v2};
use base64::Engine as _;
use chat::{ClientContentStore, SessionImageStore, StagedImages};
use protocol::{ClientMessageMeta, ContentBudget, ContentReservation, ImageRef, ImageSpan};
use serde_json::Value;
use shell::ClientSubmission;
use std::io::{self, Write};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub enum WireContent {
    V1(v1::ContentBlock),
    V2(v2::ContentBlock),
    Unknown(Value),
}
#[derive(Clone, Copy, Debug, Default)]
pub struct InputCapabilities {
    pub images: bool,
    pub embedded_text: bool,
    pub embedded_images: bool,
    pub audio: bool,
}
impl InputCapabilities {
    pub fn for_route(route: Option<&shell::RouteSnapshot>) -> Self {
        // All three existing encoders accept text and image parts; none accepts audio.
        let images = route.is_some_and(|route| route.endpoint.accepts_images);
        Self {
            images,
            embedded_text: true,
            embedded_images: images,
            audio: false,
        }
    }
}
pub struct PreparedPrompt {
    pub text: String,
    pub images: Vec<ImageSpan>,
    pub user_authored_text: Option<String>,
    pub client_submission: ClientSubmission,
}
struct ImageInput<'a> {
    mime: &'a str,
    data: &'a str,
}

pub struct ContentNormalizer {
    limits: ServerLimits,
    budget: Arc<ContentBudget>,
    image_store: Option<Arc<SessionImageStore>>,
    message_id: String,
}
impl ContentNormalizer {
    pub fn new(
        limits: ServerLimits,
        budget: Arc<ContentBudget>,
        image_store: Option<Arc<SessionImageStore>>,
        message_id: String,
    ) -> Self {
        Self {
            limits,
            budget,
            image_store,
            message_id,
        }
    }
    fn checked_blocks(
        &self,
        blocks: Vec<WireContent>,
        cancel: &CancellationToken,
    ) -> AcpResult<(Vec<Value>, ContentReservation)> {
        if blocks.is_empty() || blocks.len() > self.limits.max_blocks {
            return Err(invalid("prompt block count is invalid"));
        }
        check_cancel(cancel)?;
        // Count serialization without allocating, then reserve the Value, encoded sidecar,
        // hash verification copy and text buffers before materializing them.
        let mut size = Counter(0);
        for block in &blocks {
            match block {
                WireContent::V1(block) => serde_json::to_writer(&mut size, block),
                WireContent::V2(block) => serde_json::to_writer(&mut size, block),
                WireContent::Unknown(block) => serde_json::to_writer(&mut size, block),
            }
            .map_err(|_| invalid("invalid content"))?;
        }
        if size.0 > self.limits.frame_bytes {
            return Err(invalid("content exceeds frame budget"));
        }
        let guard = self.reserve(size.0.saturating_mul(2).saturating_add(4096))?;
        let raw: Vec<Value> = blocks
            .into_iter()
            .map(|block| match block {
                WireContent::V1(block) => serde_json::to_value(block),
                WireContent::V2(block) => serde_json::to_value(block),
                WireContent::Unknown(block) => Ok(block),
            })
            .collect::<Result<_, _>>()
            .map_err(|_| invalid("invalid content"))?;
        Ok((raw, guard))
    }

    /// A pure text query needs the usual input checks but no published sidecar.
    pub(crate) fn transient_text(
        &self,
        blocks: Vec<Value>,
        cancel: &CancellationToken,
    ) -> AcpResult<(String, ContentReservation)> {
        let (raw, guard) = self.checked_blocks(
            blocks.into_iter().map(WireContent::Unknown).collect(),
            cancel,
        )?;
        let text = crate::commands::pure_text(&raw).ok_or_else(|| invalid("expected text"))?;
        if metadata_bytes(&raw[0])? > self.limits.metadata_bytes {
            return Err(invalid("content metadata is too large"));
        }
        if text.len() > self.limits.text_bytes {
            return Err(invalid("prompt text is too large"));
        }
        Ok((text, guard))
    }

    pub async fn prepare(
        &self,
        blocks: Vec<WireContent>,
        route: &InputCapabilities,
        store: &ClientContentStore,
        cancel: CancellationToken,
    ) -> AcpResult<PreparedPrompt> {
        let (raw, guard) = self.checked_blocks(blocks, &cancel)?;
        // Reject content that no current encoder can handle before an earlier
        // image is persisted. Image cleanup can itself fail, so known-invalid
        // input should not create an avoidable cleanup obligation.
        reject_unsupported_content(&raw, route, &cancel)?;
        reject_excess_images(&raw, route, self.limits.max_images, &cancel)?;
        let mut staged_images = self
            .image_store
            .clone()
            .map(|store| StagedImages::new(store).with_cleanup_budget(Arc::clone(&self.budget)));
        let prepared = self
            .prepare_staged(raw, route, store, &cancel, &mut staged_images)
            .await;
        let (prepared, text, user_authored_text, images) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                if let Some(staged) = staged_images {
                    staged.reclaim().map_err(ProtocolError::internal)?;
                }
                return Err(error);
            }
        };
        let prepared = prepared.with_images(staged_images);
        if let Err(error) = check_cancel(&cancel) {
            prepared
                .reclaim()
                .map_err(|_| ProtocolError::internal("prompt artifact cleanup unconfirmed"))?;
            return Err(error);
        }
        let meta = ClientMessageMeta {
            message_id: self.message_id.clone(),
            content_ref: prepared.content_ref().clone(),
            history_epoch: 0,
        };
        let client_submission = ClientSubmission::new(prepared, meta)
            .with_content_reservation(guard)
            .with_legacy_file_mentions()
            .with_user_authored_text(user_authored_text.clone());
        Ok(PreparedPrompt {
            text,
            images,
            user_authored_text: Some(user_authored_text),
            client_submission,
        })
    }

    async fn prepare_staged(
        &self,
        raw: Vec<Value>,
        route: &InputCapabilities,
        store: &ClientContentStore,
        cancel: &CancellationToken,
        staged_images: &mut Option<StagedImages>,
    ) -> AcpResult<(chat::PreparedContent, String, String, Vec<ImageSpan>)> {
        let mut text = String::new();
        let mut user_authored_text = String::new();
        let mut images = Vec::new();
        let mut metadata = 0usize;
        let mut attachment_bytes = 0usize;
        for block in &raw {
            check_cancel(cancel)?;
            metadata = metadata.saturating_add(metadata_bytes(block)?);
            if metadata > self.limits.metadata_bytes {
                return Err(invalid("content metadata is too large"));
            }
            match field(block, "type")? {
                "text" => {
                    let chunk = field(block, "text")?;
                    append_text(&mut text, chunk, self.limits.text_bytes)?;
                    append_text(&mut user_authored_text, chunk, self.limits.text_bytes)?;
                }
                "resource_link" => {
                    append_text(&mut text, field(block, "name")?, self.limits.text_bytes)?;
                    append_text(&mut text, field(block, "uri")?, self.limits.text_bytes)?;
                }
                "image" => {
                    if !route.images {
                        return Err(invalid("images are not supported by this model"));
                    }
                    self.image(
                        block,
                        &mut text,
                        &mut images,
                        &mut attachment_bytes,
                        staged_images,
                        cancel,
                    )
                    .await?;
                }
                "resource" => {
                    let resource = block
                        .get("resource")
                        .ok_or_else(|| invalid("missing embedded resource"))?;
                    let uri = field(resource, "uri")?;
                    if resource.get("text").is_some() {
                        if !route.embedded_text {
                            return Err(invalid("embedded text is not supported by this model"));
                        }
                        append_text(&mut text, uri, self.limits.text_bytes)?;
                        append_text(&mut text, field(resource, "text")?, self.limits.text_bytes)?;
                    } else if let Some(blob) = resource.get("blob").and_then(Value::as_str) {
                        let mime = field(resource, "mimeType")?;
                        if !route.embedded_images || !mime.starts_with("image/") {
                            return Err(invalid(
                                "embedded binary content is not supported by this model",
                            ));
                        }
                        append_text(&mut text, uri, self.limits.text_bytes)?;
                        self.image_parts(
                            ImageInput { mime, data: blob },
                            &mut text,
                            &mut images,
                            &mut attachment_bytes,
                            staged_images,
                            cancel,
                        )
                        .await?;
                    } else {
                        return Err(invalid("embedded resource has no content"));
                    }
                }
                "audio" => {
                    // No current API encoder supports audio. Do not persist or sample it,
                    // even when an untrusted capability or metadata marker requests it.
                    return Err(invalid(
                        "audio is not supported by the selected API encoder",
                    ));
                }
                _ => { /* Keep future content in the sidecar, without interpreting it. */ }
            }
        }
        if text.ends_with('\n') {
            text.pop();
        }
        if user_authored_text.ends_with('\n') {
            user_authored_text.pop();
        }
        if text.trim().is_empty() && images.is_empty() {
            return Err(invalid("prompt text is empty"));
        }
        check_cancel(cancel)?;
        let staged = store
            .stage(raw)
            .await
            .map_err(|_| ProtocolError::internal("client content could not be staged"))?;
        let prepared = store
            .publish_ready(staged)
            .await
            .map_err(|_| ProtocolError::internal("client content could not be published"))?;
        Ok((prepared, text, user_authored_text, images))
    }
    fn reserve(&self, bytes: usize) -> AcpResult<ContentReservation> {
        self.budget
            .try_reserve(1, bytes)
            .map_err(|_| ProtocolError::internal("content budget exceeded"))
    }
    async fn image(
        &self,
        block: &Value,
        text: &mut String,
        images: &mut Vec<ImageSpan>,
        total: &mut usize,
        staged_images: &mut Option<StagedImages>,
        cancel: &CancellationToken,
    ) -> AcpResult<()> {
        self.image_parts(
            ImageInput {
                mime: field(block, "mimeType")?,
                data: field(block, "data")?,
            },
            text,
            images,
            total,
            staged_images,
            cancel,
        )
        .await
    }
    async fn image_parts(
        &self,
        input: ImageInput<'_>,
        text: &mut String,
        images: &mut Vec<ImageSpan>,
        total: &mut usize,
        staged_images: &mut Option<StagedImages>,
        cancel: &CancellationToken,
    ) -> AcpResult<()> {
        let ImageInput { mime, data } = input;
        if images.len() >= self.limits.max_images {
            return Err(invalid("too many images"));
        }
        if !matches!(
            mime,
            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
        ) {
            return Err(invalid("unsupported image MIME type"));
        }
        let upper = data.len().saturating_add(3) / 4 * 3;
        if upper > self.limits.image_raw_bytes.saturating_add(2) {
            return Err(invalid("image is too large"));
        }
        let raw_guard = self.reserve(upper.saturating_mul(2))?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|_| invalid("invalid image base64"))?;
        *total = total.saturating_add(bytes.len());
        if bytes.len() > self.limits.image_raw_bytes || *total > self.limits.attachment_raw_bytes {
            return Err(invalid("image attachments are too large"));
        }
        let accepted = protocol::accept_encoded_image(&bytes).map_err(invalid)?;
        if accepted.mime != mime {
            return Err(invalid("image MIME does not match its bytes"));
        }
        let pixels = u64::from(accepted.width).saturating_mul(u64::from(accepted.height));
        // Same upper allocation limit as protocol's decoder. Reservation moves into
        // the blocking worker: dropping the async caller cannot refund a live decode.
        let mut decode_guard = self.reserve(
            usize::try_from(pixels.saturating_mul(8).saturating_add(48 * 1024 * 1024))
                .unwrap_or(usize::MAX),
        )?;
        let worker = tokio::task::spawn_blocking(move || {
            let _raw_guard = raw_guard;
            let fitted = protocol::fit_image(&bytes)?;
            let retained = decode_guard
                .split(1, fitted.bytes.len())
                .map_err(|_| "content budget exceeded")?;
            Ok::<_, &'static str>((fitted, retained))
        });
        let (fitted, _fitted_guard) = tokio::select! {
            _ = cancel.cancelled() => return Err(ProtocolError::new(ProtocolError::REQUEST_CANCELLED, "image preparation cancelled")),
            result = worker => result.map_err(|_| ProtocolError::internal("image decode failed"))?.map_err(invalid)?,
        };
        check_cancel(cancel)?;
        let image_store = staged_images
            .as_mut()
            .ok_or_else(|| ProtocolError::internal("image storage unavailable"))?;
        let path = image_store
            .store(&fitted)
            .map_err(ProtocolError::internal)?;
        let placeholder = protocol::attached_image_label(images.len() + 1);
        let start = text.len();
        append_text(text, &placeholder, self.limits.text_bytes)?;
        images.push(ImageSpan {
            id: format!("{}-image-{}", self.message_id, images.len() + 1),
            start,
            end: start + placeholder.len(),
            placeholder,
            image: ImageRef::path(path.to_string_lossy().into_owned()),
        });
        Ok(())
    }
}

fn metadata_bytes(block: &Value) -> AcpResult<usize> {
    // Fields other than payload text/data are descriptions, annotations and meta.
    let mut count = Counter(0);
    if let Some(object) = block.as_object() {
        for (key, value) in object {
            if key != "text" && key != "data" && key != "resource" {
                serde_json::to_writer(&mut count, &(key, value))
                    .map_err(|_| invalid("invalid metadata"))?;
            }
        }
    }
    if let Some(resource) = block.get("resource").and_then(Value::as_object) {
        for (key, value) in resource {
            if key != "text" && key != "blob" {
                serde_json::to_writer(&mut count, &(key, value))
                    .map_err(|_| invalid("invalid resource metadata"))?;
            }
        }
    }
    Ok(count.0)
}

fn reject_excess_images(
    blocks: &[Value],
    route: &InputCapabilities,
    max_images: usize,
    cancel: &CancellationToken,
) -> AcpResult<()> {
    let mut images = 0usize;
    for block in blocks {
        check_cancel(cancel)?;
        let image = match block.get("type").and_then(Value::as_str) {
            Some("image") if route.images => Some((block.get("mimeType"), block.get("data"))),
            Some("resource") if route.embedded_images => block
                .get("resource")
                .filter(|resource| {
                    resource.get("uri").and_then(Value::as_str).is_some()
                        && resource.get("text").is_none()
                })
                .map(|resource| (resource.get("mimeType"), resource.get("blob"))),
            _ => None,
        };
        if let Some((Some(Value::String(mime)), Some(Value::String(_)))) = image {
            if matches!(
                mime.as_str(),
                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
            ) {
                images = images.saturating_add(1);
                if images > max_images {
                    return Err(invalid("too many images"));
                }
            }
        }
    }
    Ok(())
}

fn reject_unsupported_content(
    blocks: &[Value],
    route: &InputCapabilities,
    cancel: &CancellationToken,
) -> AcpResult<()> {
    for block in blocks {
        check_cancel(cancel)?;
        match block.get("type").and_then(Value::as_str) {
            Some("audio") => {
                return Err(invalid(
                    "audio is not supported by the selected API encoder",
                ));
            }
            Some("resource") => {
                let Some(resource) = block.get("resource") else {
                    continue;
                };
                // The normal validation pass reports malformed resources in
                // their existing order; this pass only rejects known types.
                if resource.get("uri").and_then(Value::as_str).is_none() {
                    continue;
                }
                if resource.get("text").is_some() {
                    if !route.embedded_text {
                        return Err(invalid("embedded text is not supported by this model"));
                    }
                } else if resource.get("blob").and_then(Value::as_str).is_some() {
                    if let Some(mime) = resource.get("mimeType").and_then(Value::as_str) {
                        if !route.embedded_images || !mime.starts_with("image/") {
                            return Err(invalid(
                                "embedded binary content is not supported by this model",
                            ));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}
fn invalid(message: impl Into<String>) -> ProtocolError {
    ProtocolError::invalid_params(message)
}
fn field<'a>(value: &'a Value, key: &str) -> AcpResult<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(format!("missing content {key}")))
}
fn check_cancel(cancel: &CancellationToken) -> AcpResult<()> {
    if cancel.is_cancelled() {
        Err(ProtocolError::new(
            ProtocolError::REQUEST_CANCELLED,
            "content preparation cancelled",
        ))
    } else {
        Ok(())
    }
}
fn append_text(out: &mut String, text: &str, limit: usize) -> AcpResult<()> {
    if out.len().saturating_add(text.len()) > limit {
        return Err(invalid("prompt text is too large"));
    }
    out.push_str(text);
    out.push('\n');
    Ok(())
}
struct Counter(usize);
impl Write for Counter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(
    Debug, Clone, serde::Serialize, serde::Deserialize, agent_client_protocol::JsonRpcRequest,
)]
#[serde(rename_all = "camelCase")]
#[request(method="session/prompt", response=v1::PromptResponse)]
pub(crate) struct RawV1PromptRequest {
    pub session_id: v1::SessionId,
    pub prompt: Vec<Value>,
    #[serde(default, rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}
#[derive(
    Debug, Clone, serde::Serialize, serde::Deserialize, agent_client_protocol::JsonRpcRequest,
)]
#[serde(rename_all = "camelCase")]
#[request(method="session/prompt", response=v2::PromptResponse)]
pub(crate) struct RawV2PromptRequest {
    pub session_id: v2::SessionId,
    pub prompt: Vec<Value>,
    #[serde(default, rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}
