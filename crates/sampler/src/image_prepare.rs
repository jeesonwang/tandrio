use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use protocol::{
    ConversationItem, ConversationRequest, FittedImage, ImageRef, RequestPayload,
    MAX_RAW_IMAGE_BYTES,
};

const MAX_IMAGE_PARTS: usize = 20;
const MAX_FITTED_REQUEST_BYTES: usize = 16 * 1024 * 1024;
const MAX_IMAGE_REQUEST_JSON_BYTES: usize = 24 * 1024 * 1024;
const IMAGE_REQUEST_TOO_LARGE: &str = "image request is too large";

fn images(item: &ConversationItem) -> &[ImageRef] {
    match item {
        ConversationItem::User(user) => &user.images,
        ConversationItem::ToolResult(tool) => &tool.images,
        _ => &[],
    }
}

fn remote(image: &ImageRef) -> bool {
    matches!(image, ImageRef::Url {url} if url.starts_with("https:") || url.starts_with("http:"))
}

/// Fitted byte costs for the bounded suffix. Reuse these for all candidate
/// histories, including the synchronous recheck under the chat actor's lock.
#[derive(Default)]
pub struct ImageBudget {
    sizes: std::collections::HashMap<[u8; 32], usize>,
}

fn image_key(image: &ImageRef) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    match image {
        ImageRef::Path { path } => {
            hash.update([0]);
            hash.update(path.as_bytes());
        }
        ImageRef::Url { url } => {
            hash.update([1]);
            hash.update(url.as_bytes());
        }
    }
    hash.finalize().into()
}

impl ImageBudget {
    /// Three fitted images (each at most 5 MiB) always fit.
    pub fn needs_measurement(items: &[ConversationItem]) -> bool {
        items
            .iter()
            .flat_map(images)
            .rev()
            .take(MAX_IMAGE_PARTS)
            .filter(|image| !remote(image))
            .nth(MAX_FITTED_REQUEST_BYTES / protocol::MAX_FITTED_IMAGE_BYTES)
            .is_some()
    }

    /// Run on a blocking worker. Session snapshots already contain fitted
    /// bytes. Arbitrary files and legacy data URLs need the encoder's fitter.
    pub fn measure(items: &[ConversationItem], root: Option<&Path>) -> Self {
        let mut result = Self::default();
        let mut left = MAX_FITTED_REQUEST_BYTES;
        for image in items.iter().flat_map(images).rev().take(MAX_IMAGE_PARTS) {
            if remote(image) {
                continue;
            }
            let size = *result.sizes.entry(image_key(image)).or_insert_with(|| {
                if let (Some(root), ImageRef::Path { path }) = (root, image) {
                    if let Some(leaf) = snapshot_leaf(root, Path::new(path)) {
                        if let Ok(meta) = open_snapshot(root, leaf).and_then(|f| f.metadata()) {
                            if meta.len() <= protocol::MAX_FITTED_IMAGE_BYTES as u64 {
                                return meta.len() as usize;
                            }
                        }
                    }
                }
                // Leave unreadable inputs for the encoder's normal image error.
                load_image(image, root).map_or(0, |fitted| fitted.bytes.len())
            });
            let Some(next) = left.checked_sub(size) else {
                break;
            };
            left = next;
        }
        result
    }

    pub(crate) fn omitted(&self, items: &[ConversationItem]) -> usize {
        let total: usize = items.iter().map(|item| images(item).len()).sum();
        if self.sizes.is_empty() {
            return total.saturating_sub(MAX_IMAGE_PARTS);
        }
        let mut left = MAX_FITTED_REQUEST_BYTES;
        let kept = items
            .iter()
            .flat_map(images)
            .rev()
            .take(MAX_IMAGE_PARTS)
            .take_while(|image| {
                if remote(image) {
                    return true;
                }
                let size = self.sizes.get(&image_key(image)).copied().unwrap_or(0);
                if let Some(next) = left.checked_sub(size) {
                    left = next;
                    true
                } else {
                    false
                }
            })
            .count();
        total - kept
    }

    /// Clip a temporary summarizer projection before its stage budgets are applied.
    pub fn trim_history(&self, items: &mut [ConversationItem]) -> bool {
        let mut left = self.omitted(items);
        if left == 0 {
            return false;
        }
        for item in items {
            let (content, images) = match item {
                ConversationItem::User(u) => (&mut u.content, &mut u.images),
                ConversationItem::ToolResult(t) => (&mut t.content, &mut t.images),
                _ => continue,
            };
            let count = left.min(images.len());
            if count == 0 {
                continue;
            }
            images.drain(..count);
            if !content.is_empty() {
                content.push('\n');
            }
            content.push_str(protocol::RequestBuilder::IMAGE_OMISSION);
            left -= count;
            if left == 0 {
                break;
            }
        }
        true
    }

    /// Price only the attachments the encoder will send.
    pub fn estimate(&self, request: &ConversationRequest) -> crate::RequestTokenEstimate {
        crate::budget::estimate_projected(request, self.omitted(&request.items), |_, _| {})
    }

    pub(crate) async fn for_payload(request: &RequestPayload) -> Self {
        if !Self::needs_measurement(&request.items) {
            return Self::default();
        }
        let request = request.clone();
        tokio::task::spawn_blocking(move || {
            Self::measure(&request.items, request.image_root.as_deref())
        })
        .await
        .unwrap_or_default()
    }
}

/// Apply both limits to the owned model-facing copy before turn preflight.
pub async fn limit_request_images(
    request: protocol::RequestBuilder,
) -> Result<protocol::RequestBuilder, protocol::BudgetExceeded> {
    if !request_has_images(&request) {
        return Ok(request);
    }
    let payload = request.freeze();
    let budget = ImageBudget::for_payload(&payload).await;
    let mut left = budget.omitted(&payload.items);
    let mut request = payload.into_builder()?;
    for row in 0..request.items.len() {
        if left == 0 {
            break;
        }
        let count = left.min(images(&request.items[row]).len());
        if count > 0 {
            request.omit_image_prefix(row, count)?;
            left -= count;
        }
    }
    Ok(request)
}

#[cfg(test)]
fn prepare_images(request: &ConversationRequest) -> Result<RequestPayload, String> {
    prepare_images_owned(&RequestPayload::from(request.clone()))
}

pub(crate) fn prepare_images_owned(request: &RequestPayload) -> Result<RequestPayload, String> {
    let mut prepared = None;
    let mut remaining = MAX_IMAGE_PARTS;
    let mut bytes = MAX_FITTED_REQUEST_BYTES;
    // Keep a contiguous suffix. Once a limit is reached, older files don't
    // need to exist or be decoded. Only one fitted image is live at a time.
    for (row, item) in request.items.iter().enumerate().rev() {
        let images = match item {
            ConversationItem::User(u) => &u.images,
            ConversationItem::ToolResult(t) => &t.images,
            _ => continue,
        };
        for (index, image) in images.iter().enumerate().rev() {
            if remaining > 0 && remote(image) {
                remaining -= 1;
                continue;
            }
            // Prepay the independent DTO before touching local files.
            let builder = match &mut prepared {
                Some(builder) => builder,
                None => prepared.insert(
                    request
                        .try_to_builder()
                        .map_err(|_| "content budget exceeded")?,
                ),
            };
            if remaining > 0 {
                let fitted = load_image(image, request.image_root.as_deref())?;
                if let Some(left) = bytes.checked_sub(fitted.bytes.len()) {
                    builder
                        .set_fitted_image(row, index, &fitted)
                        .map_err(|_| "content budget exceeded")?;
                    bytes = left;
                    remaining -= 1;
                    continue;
                }
            }
            remaining = 0;
            builder
                .omit_image_prefix(row, index + 1)
                .map_err(|_| "content budget exceeded")?;
            break;
        }
    }
    Ok(prepared.map_or_else(|| request.clone(), protocol::RequestBuilder::freeze))
}

pub(crate) fn request_has_images(request: &ConversationRequest) -> bool {
    request.items.iter().any(|item| match item {
        ConversationItem::User(user) => !user.images.is_empty(),
        ConversationItem::ToolResult(tool) => !tool.images.is_empty(),
        _ => false,
    })
}

pub(crate) fn reject_encoded_body(body: &serde_json::Value) -> Result<(), String> {
    let mut counter = JsonByteCount::default();
    serde_json::to_writer(&mut counter, body).map_err(|err| err.to_string())?;
    if counter.bytes > MAX_IMAGE_REQUEST_JSON_BYTES {
        return Err(IMAGE_REQUEST_TOO_LARGE.to_string());
    }
    Ok(())
}

#[derive(Default)]
struct JsonByteCount {
    bytes: usize,
}

impl Write for JsonByteCount {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.bytes = self
            .bytes
            .checked_add(buf.len())
            .ok_or_else(|| io::Error::other("serialized JSON length exceeds usize"))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn load_image(image: &ImageRef, root: Option<&Path>) -> Result<FittedImage, String> {
    match image {
        ImageRef::Url { url } => load_url(url),
        ImageRef::Path { path } => load_path(root, path),
    }
}

fn load_url(url: &str) -> Result<FittedImage, String> {
    if url.starts_with("data:") {
        let raw = protocol::decode_data_url(url).map_err(str::to_string)?;
        return protocol::fit_image(&raw).map_err(str::to_string);
    }
    Err("unsupported image URL".to_string())
}

fn load_path(root: Option<&Path>, path: &str) -> Result<FittedImage, String> {
    let bytes = read_image_bytes(root, Path::new(path))
        .map_err(|_| format!("image file unavailable: {path}"))?;
    if bytes.len() > MAX_RAW_IMAGE_BYTES {
        return Err("image is too large".to_string());
    }
    protocol::fit_image(&bytes).map_err(str::to_string)
}

fn read_image_bytes(root: Option<&Path>, path: &Path) -> std::io::Result<Vec<u8>> {
    let mut file = open_image(root, path)?;
    let bytes = read_limited(&mut file)?;
    Ok(bytes)
}

fn read_limited(file: &mut File) -> std::io::Result<Vec<u8>> {
    let max = MAX_RAW_IMAGE_BYTES + 1;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    while buf.len() < max {
        let read = match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => count,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        let room = max - buf.len();
        if read > room {
            buf.extend_from_slice(&chunk[..room]);
            break;
        }
        buf.extend_from_slice(&chunk[..read]);
    }
    Ok(buf)
}

fn open_image(root: Option<&Path>, path: &Path) -> std::io::Result<File> {
    if let Some(root) = root {
        if let Some(leaf) = snapshot_leaf(root, path) {
            return open_snapshot(root, leaf);
        }
    }
    open_leaf_nofollow(path)
}

fn snapshot_leaf<'a>(root: &Path, path: &'a Path) -> Option<&'a std::ffi::OsStr> {
    let parent = path.parent()?;
    if parent != root {
        return None;
    }
    let name = path.file_name()?;
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    Some(name)
}

fn require_regular_file(file: &File) -> std::io::Result<()> {
    if file.metadata()?.is_file() {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ))
    }
}

#[cfg(unix)]
fn open_leaf_nofollow(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    reject_unless_regular_file(path)?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    finish_opened_regular(file)
}

#[cfg(unix)]
fn open_snapshot(root: &Path, leaf: &std::ffi::OsStr) -> std::io::Result<File> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};

    reject_unless_real_directory(root)?;
    reject_unless_regular_file(&root.join(leaf))?;

    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(root)?;
    let leaf = std::ffi::CString::new(leaf.as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path component contains NUL",
        )
    })?;
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            leaf.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` is a newly opened descriptor, or the call returned before this point.
    let file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    finish_opened_regular(file)
}

#[cfg(unix)]
fn reject_unless_regular_file(path: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_file() {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ))
    }
}

#[cfg(unix)]
fn reject_unless_real_directory(path: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_dir() {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "image root is not a directory",
        ))
    }
}

#[cfg(unix)]
fn finish_opened_regular(file: File) -> std::io::Result<File> {
    if let Err(err) = require_regular_file(&file) {
        drop(file);
        return Err(err);
    }
    // A FIFO open can block; drop O_NONBLOCK only after fstat says regular.
    clear_nonblock(&file)?;
    Ok(file)
}

#[cfg(unix)]
fn clear_nonblock(file: &File) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let fd = file.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let cleared = flags & !libc::O_NONBLOCK;
    if cleared != flags {
        let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, cleared) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn open_leaf_nofollow(path: &Path) -> std::io::Result<File> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let file = File::open(path)?;
    require_regular_file(&file)?;
    Ok(file)
}

#[cfg(not(unix))]
fn open_snapshot(root: &Path, leaf: &std::ffi::OsStr) -> std::io::Result<File> {
    let meta = std::fs::symlink_metadata(root)?;
    if !meta.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "image root is not a directory",
        ));
    }
    open_leaf_nofollow(&root.join(leaf))
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use std::time::Duration;

    use protocol::{
        ApiBackend, AuthScheme, ConversationItem, ConversationRequest, ImageRef, ProviderScope,
    };
    use tokio::time::timeout;

    use super::prepare_images;
    use crate::config::{
        SamplerConfig, DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT, DEFAULT_CONTEXT_WINDOW,
        DEFAULT_MAX_COMPLETION_TOKENS,
    };
    use crate::events::{SamplingError, SamplingEvent};
    use crate::SamplerHandle;

    const TINY_PNG: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2,
        0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 224, 81, 178, 0, 0,
        0, 164, 0, 103, 152, 208, 224, 152, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];

    /// Each file stays under the 5 MiB fitted-image cap. Four exceed 16 MiB; three do not.
    const PADDED_PNG_LEN: usize = 4_250_000;

    fn tiny_png() -> Vec<u8> {
        TINY_PNG.to_vec()
    }

    fn scope() -> ProviderScope {
        ProviderScope::new(ApiBackend::ChatCompletions, "test", "test-model")
    }

    fn request_with_user_path(path: &str) -> ConversationRequest {
        request_with_user_images(vec![ImageRef::path(path)])
    }

    fn request_with_user_images(images: Vec<ImageRef>) -> ConversationRequest {
        let mut item = ConversationItem::user("look");
        match &mut item {
            ConversationItem::User(user) => user.images = images,
            other => panic!("{other:?}"),
        }
        ConversationRequest::new(scope(), vec![item], vec![])
    }

    fn request_with_n_remote_images(n: usize) -> ConversationRequest {
        let images = (0..n)
            .map(|index| {
                let url = if index == 0 {
                    format!("http://example.com/{index}.png")
                } else {
                    format!("https://example.com/{index}.png")
                };
                ImageRef::remote(url).unwrap()
            })
            .collect();
        request_with_user_images(images)
    }

    fn user_url(request: &ConversationRequest) -> &str {
        match &request.items[0] {
            ConversationItem::User(user) => match &user.images[0] {
                ImageRef::Url { url } => url,
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }

    fn user_image_count(request: &ConversationRequest) -> usize {
        match &request.items[0] {
            ConversationItem::User(user) => user.images.len(),
            other => panic!("{other:?}"),
        }
    }

    fn assert_only_urls(request: &ConversationRequest) {
        for item in &request.items {
            let images = match item {
                ConversationItem::User(user) => &user.images,
                ConversationItem::ToolResult(tool) => &tool.images,
                _ => continue,
            };
            for image in images {
                assert!(matches!(image, ImageRef::Url { .. }), "{image:?}");
            }
        }
    }

    fn png_crc(data: &[u8]) -> u32 {
        let mut table = [0u32; 256];
        for (index, slot) in table.iter_mut().enumerate() {
            let mut crc = index as u32;
            for _ in 0..8 {
                if crc & 1 == 1 {
                    crc = (crc >> 1) ^ 0xEDB8_8320;
                } else {
                    crc >>= 1;
                }
            }
            *slot = crc;
        }
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in data {
            let index = ((crc ^ u32::from(byte)) & 0xFF) as usize;
            crc = table[index] ^ (crc >> 8);
        }
        !crc
    }

    fn padded_png(total_len: usize) -> Vec<u8> {
        assert_eq!(png_crc(b"IEND"), 0xAE42_6082);
        let base = tiny_png();
        let overhead = 12;
        assert!(total_len > base.len() + overhead);
        let payload_len = total_len - base.len() - overhead;
        let mut typed = Vec::with_capacity(4 + payload_len);
        typed.extend_from_slice(b"junk");
        typed.resize(4 + payload_len, 0);
        let crc = png_crc(&typed);
        let mut chunk = Vec::with_capacity(overhead + payload_len);
        chunk.extend_from_slice(&(payload_len as u32).to_be_bytes());
        chunk.extend_from_slice(&typed);
        chunk.extend_from_slice(&crc.to_be_bytes());
        let iend = base
            .windows(4)
            .position(|window| window == b"IEND")
            .unwrap()
            - 4;
        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(&base[..iend]);
        out.extend_from_slice(&chunk);
        out.extend_from_slice(&base[iend..]);
        assert_eq!(out.len(), total_len);
        out
    }

    fn data_url(bytes: &[u8]) -> String {
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        format!("data:image/png;base64,{encoded}")
    }

    fn sampler_config() -> SamplerConfig {
        let model = "test-model";
        let api_backend = ApiBackend::ChatCompletions;
        SamplerConfig {
            base_url: "https://api.example.com/v1".into(),
            api_key: None,
            model: model.into(),
            api_backend,
            auth_scheme: AuthScheme::Bearer,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            context_window: DEFAULT_CONTEXT_WINDOW,
            context_window_overridden: false,
            max_completion_tokens: DEFAULT_MAX_COMPLETION_TOKENS,
            max_completion_tokens_overridden: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            auto_compact_threshold_percent: DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: true,
            accepts_images: true,
            generation: 0,
            provider_scope: ProviderScope::new(api_backend, "test", model),
        }
    }

    #[test]
    fn prepare_reads_a_live_path_and_rejects_a_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.png");
        std::fs::write(&path, tiny_png()).unwrap();
        let request = request_with_user_path(path.to_str().unwrap());
        let prepared = prepare_images(&request).unwrap();
        assert!(user_url(&prepared).starts_with("data:image/png;base64,"));
        assert_only_urls(&prepared);
        assert!(matches!(
            &request.items[0],
            ConversationItem::User(user)
                if matches!(user.images[0], ImageRef::Path { .. })
        ));
        let gone = dir.path().join("gone.png");
        assert_eq!(
            prepare_images(&request_with_user_path(gone.to_str().unwrap())).unwrap_err(),
            format!("image file unavailable: {}", gone.display())
        );
    }

    #[tokio::test]
    async fn responses_sends_twenty_of_twenty_two_images_with_output_room() {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400))
            .expect(1)
            .mount(&server)
            .await;
        let mut config = sampler_config();
        config.base_url = format!("{}/v1", server.uri());
        config.auth_scheme = AuthScheme::None;
        config.context_window = 128_000;
        config.context_window_overridden = true;
        config.api_backend = ApiBackend::Responses;
        config.provider_scope.backend = ApiBackend::Responses;
        let mut request = request_with_n_remote_images(22);
        request.provider_scope = config.provider_scope.clone();
        let handle = SamplerHandle::spawn(config);
        let mut events = handle.subscribe();
        handle.submit("image-budget".into(), request);
        timeout(Duration::from_secs(5), async {
            loop {
                if let SamplingEvent::Error { error, .. } = events.recv().await.unwrap() {
                    assert!(
                        matches!(error, SamplingError::Api { status: 400, .. }),
                        "{error:?}"
                    );
                    break;
                }
            }
        })
        .await
        .unwrap();
        let posts = server.received_requests().await.unwrap();
        let body: serde_json::Value = posts[0].body_json().unwrap();
        assert!(body["max_output_tokens"].as_u64().unwrap() >= 16);
        let parts = body["input"][0]["content"].as_array().unwrap();
        let images: Vec<_> = parts
            .iter()
            .filter(|part| part["type"] == "input_image")
            .collect();
        assert_eq!(images.len(), 20);
        assert_eq!(images[0]["image_url"], "https://example.com/2.png");
        assert_eq!(images[19]["image_url"], "https://example.com/21.png");
    }

    #[tokio::test]
    async fn image_preflight_and_encoder_charge_the_same_retained_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.png");
        std::fs::write(&path, padded_png(PADDED_PNG_LEN)).unwrap();
        let image = ImageRef::path(path.to_str().unwrap());
        for (request, window, expected) in [
            (request_with_n_remote_images(22), 128_000, 20),
            (request_with_user_images(vec![image; 4]), 22_000, 3),
        ] {
            let raw = protocol::RequestPayload::from(request.clone());
            let budget = super::ImageBudget::for_payload(&raw).await;
            let estimate = budget.estimate(&raw);
            assert!(crate::resolve_output_budget(estimate, window, 4096, 16).is_ok());
            let mut summary = request.clone();
            assert!(budget.trim_history(&mut summary.items));
            let clipped = super::limit_request_images(raw.into_builder().unwrap())
                .await
                .unwrap();
            assert_eq!(user_image_count(&clipped), expected);
            assert_eq!(summary.items, clipped.items);
            let wire = prepare_images(&request).unwrap();
            assert_eq!(estimate, crate::estimate_request_token_budget(&wire));
            assert_eq!(estimate, crate::estimate_request_token_budget(&clipped));
            if expected == 20 {
                assert_eq!(estimate, crate::estimate_request_token_budget(&request));
            }
        }
    }

    #[test]
    fn twenty_first_image_evicts_oldest_before_send() {
        let request = request_with_n_remote_images(21);
        let prepared = prepare_images(&request).unwrap();
        assert_eq!(user_image_count(&prepared), 20);
        assert_eq!(user_url(&prepared), "https://example.com/1.png");
        assert!(matches!(
            &prepared.items[0],
            ConversationItem::User(user) if user.content.contains("image omitted")
        ));
        assert_eq!(user_image_count(&request), 21);
    }

    #[test]
    fn evicted_tool_image_is_not_opened_and_history_is_unchanged() {
        let mut request = request_with_n_remote_images(20);
        let mut tool = ConversationItem::tool_result("call", "old");
        if let ConversationItem::ToolResult(t) = &mut tool {
            t.images.push(ImageRef::path("missing.png"));
        }
        request.items.insert(0, tool.clone());
        let prepared = prepare_images(&request).unwrap();
        assert_eq!(request.items[0], tool);
        assert!(matches!(&prepared.items[0], ConversationItem::ToolResult(t)
            if t.images.is_empty() && t.content.starts_with("old") && t.content.contains("image omitted")));
        assert_eq!(prepared.items[1], request.items[1]);
    }

    #[test]
    fn twenty_remote_images_pass_and_do_not_count_toward_fitted_bytes() {
        let request = request_with_n_remote_images(20);
        let prepared = prepare_images(&request).unwrap();
        assert_eq!(user_image_count(&prepared), 20);
        assert_eq!(user_url(&prepared), "http://example.com/0.png");
        assert_only_urls(&prepared);
    }

    #[test]
    fn tool_result_images_share_the_twenty_image_cap() {
        let mut user_images = Vec::new();
        let mut tool_images = Vec::new();
        for index in 0..21 {
            let image = ImageRef::remote(format!("https://example.com/{index}.png")).unwrap();
            if index < 10 {
                user_images.push(image);
            } else {
                tool_images.push(image);
            }
        }
        let mut user = ConversationItem::user("look");
        match &mut user {
            ConversationItem::User(item) => item.images = user_images,
            other => panic!("{other:?}"),
        }
        let mut tool = ConversationItem::tool_result("call", "out");
        match &mut tool {
            ConversationItem::ToolResult(item) => item.images = tool_images,
            other => panic!("{other:?}"),
        }
        let request = ConversationRequest::new(scope(), vec![user, tool], vec![]);
        let prepared = prepare_images(&request).unwrap();
        match &prepared.items[0] {
            ConversationItem::User(item) => {
                assert_eq!(item.images.len(), 9);
                assert!(item.content.contains("image omitted"));
            }
            other => panic!("{other:?}"),
        }
        match &request.items[1] {
            ConversationItem::ToolResult(item) => assert_eq!(item.images.len(), 11),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn prepare_reads_a_tool_result_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool.png");
        std::fs::write(&path, tiny_png()).unwrap();
        let mut tool = ConversationItem::tool_result("call", "out");
        match &mut tool {
            ConversationItem::ToolResult(item) => {
                item.images.push(ImageRef::path(path.to_str().unwrap()))
            }
            other => panic!("{other:?}"),
        }
        let prepared =
            prepare_images(&ConversationRequest::new(scope(), vec![tool], vec![])).unwrap();
        match &prepared.items[0] {
            ConversationItem::ToolResult(item) => match &item.images[0] {
                ImageRef::Url { url } => assert!(url.starts_with("data:image/png;base64,")),
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn fitted_bytes_over_16_mib_omit_oldest_images_to_fit() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = padded_png(PADDED_PNG_LEN);
        let mut images = Vec::new();
        for index in 0..4 {
            let path = dir.path().join(format!("{index}.png"));
            std::fs::write(&path, &bytes).unwrap();
            images.push(ImageRef::path(path.to_str().unwrap()));
        }
        let request = request_with_user_images(images);
        let prepared = prepare_images(&request).unwrap();
        assert_eq!(user_image_count(&prepared), 3);
        assert!(matches!(
            &prepared.items[0],
            ConversationItem::User(user) if user.content.contains("image omitted")
        ));
        assert_eq!(user_image_count(&request), 4);
    }

    #[test]
    fn three_padded_data_urls_stay_under_the_fitted_byte_cap() {
        let bytes = padded_png(PADDED_PNG_LEN);
        let url = data_url(&bytes);
        let images = (0..3).map(|_| ImageRef::Url { url: url.clone() }).collect();
        let prepared = prepare_images(&request_with_user_images(images)).unwrap();
        assert_eq!(user_image_count(&prepared), 3);
        assert!(user_url(&prepared).starts_with("data:image/png;base64,"));
        assert_only_urls(&prepared);
    }

    #[test]
    fn legacy_data_url_is_refitted_before_it_counts_as_bytes() {
        let request = request_with_user_images(vec![ImageRef::Url {
            url: data_url(&tiny_png()),
        }]);
        let prepared = prepare_images(&request).unwrap();
        let url = user_url(&prepared);
        assert!(url.starts_with("data:image/png;base64,"));
        let decoded = protocol::decode_data_url(url).unwrap();
        assert_eq!(decoded, tiny_png());
    }

    #[test]
    fn encoded_json_count_matches_serde_output() {
        let mut nested = serde_json::json!({"leaf": [null, true, -42, 1.5]});
        for _ in 0..64 {
            nested = serde_json::json!([nested]);
        }
        let values = [
            serde_json::json!("plain ASCII"),
            serde_json::json!("中文 🦀 café"),
            serde_json::json!("quote: \" slash: \\ newline:\n tab:\t control:\u{0001}"),
            serde_json::json!({"array": [null, true, false, 123, -5, 2.5], "empty": {}}),
            nested,
        ];
        for value in values {
            let mut counter = super::JsonByteCount::default();
            serde_json::to_writer(&mut counter, &value).unwrap();
            assert_eq!(counter.bytes, serde_json::to_vec(&value).unwrap().len());
            assert_eq!(super::reject_encoded_body(&value), Ok(()));
        }
    }

    #[test]
    fn encoded_json_limit_accepts_exactly_the_limit_and_rejects_one_byte_more() {
        let value = serde_json::Value::String("a".repeat(super::MAX_IMAGE_REQUEST_JSON_BYTES - 2));
        assert_eq!(
            serde_json::to_vec(&value).unwrap().len(),
            super::MAX_IMAGE_REQUEST_JSON_BYTES
        );
        assert_eq!(super::reject_encoded_body(&value), Ok(()));

        let value = serde_json::Value::String("a".repeat(super::MAX_IMAGE_REQUEST_JSON_BYTES - 1));
        assert_eq!(
            serde_json::to_vec(&value).unwrap().len(),
            super::MAX_IMAGE_REQUEST_JSON_BYTES + 1
        );
        assert_eq!(
            super::reject_encoded_body(&value).unwrap_err(),
            super::IMAGE_REQUEST_TOO_LARGE
        );
    }

    #[test]
    fn encoded_json_counter_rejects_usize_overflow() {
        use std::io::Write;

        let mut counter = super::JsonByteCount {
            bytes: usize::MAX - 1,
        };
        assert_eq!(counter.write(b"a").unwrap(), 1);
        assert_eq!(counter.bytes, usize::MAX);
        assert!(counter.write(b"b").is_err());
        assert_eq!(counter.bytes, usize::MAX);
    }

    #[test]
    fn json_body_over_24_mib_is_rejected_without_a_short_list() {
        let huge = format!("https://example.com/{}", "a".repeat(24 * 1024 * 1024 + 1));
        let request = request_with_user_images(vec![
            ImageRef::Url { url: huge },
            ImageRef::remote("https://example.com/small.png").unwrap(),
        ]);
        let prepared = prepare_images(&request).unwrap();
        assert_eq!(user_image_count(&request), 2);
        let error = crate::actor::encode_prepared_body(
            ApiBackend::ChatCompletions,
            &prepared,
            1024,
            true,
            true,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "image request is too large");
    }

    #[test]
    fn final_body_counts_send_options_toward_the_24_mib_cap() {
        let limit = 24 * 1024 * 1024;
        let mut filler = limit;
        let prepared = loop {
            let url = format!("https://example.com/{}", "b".repeat(filler));
            let request = request_with_user_images(vec![ImageRef::Url { url }]);
            let prepared = prepare_images(&request).unwrap();
            let plain =
                protocol::conversation::chat_completions::encode_chat_completions(&prepared)
                    .unwrap();
            let plain_len = serde_json::to_vec(&plain).unwrap().len();
            if plain_len <= limit {
                assert!(
                    limit - plain_len < 64,
                    "plain body should sit just under the cap, gap {}",
                    limit - plain_len
                );
                break prepared;
            }
            let over = plain_len - limit;
            filler = filler.saturating_sub(over + 8);
            assert!(
                filler > 1024,
                "could not place the plain body under the cap"
            );
        };
        let error = crate::actor::encode_prepared_body(
            ApiBackend::ChatCompletions,
            &prepared,
            1024,
            true,
            true,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "image request is too large");
    }

    #[test]
    fn unsupported_image_url_is_rejected() {
        let request = request_with_user_images(vec![ImageRef::Url {
            url: "file:///tmp/a.png".into(),
        }]);
        assert_eq!(
            prepare_images(&request).unwrap_err(),
            "unsupported image URL"
        );
    }

    #[test]
    fn non_image_bytes_keep_the_fit_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, b"not an image").unwrap();
        assert_eq!(
            prepare_images(&request_with_user_path(path.to_str().unwrap())).unwrap_err(),
            "unsupported image format"
        );
    }

    #[test]
    fn symlink_and_directory_are_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.png");
        std::fs::write(&real, tiny_png()).unwrap();
        let link = dir.path().join("link.png");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(
            prepare_images(&request_with_user_path(link.to_str().unwrap())).unwrap_err(),
            format!("image file unavailable: {}", link.display())
        );
        let folder = dir.path().join("dir.png");
        std::fs::create_dir(&folder).unwrap();
        assert_eq!(
            prepare_images(&request_with_user_path(folder.to_str().unwrap())).unwrap_err(),
            format!("image file unavailable: {}", folder.display())
        );
    }

    #[test]
    fn snapshot_open_reads_a_direct_child_and_rejects_a_symlinked_root() {
        let dir = tempfile::tempdir().unwrap();
        let image_root = dir.path().join("s.jsonl.images");
        std::fs::create_dir(&image_root).unwrap();
        let child = image_root.join("a.png");
        std::fs::write(&child, tiny_png()).unwrap();
        let mut request = request_with_user_path(child.to_str().unwrap());
        request.image_root = Some(image_root.clone());
        let prepared = prepare_images(&request).unwrap();
        assert!(user_url(&prepared).starts_with("data:image/png;base64,"));

        let nested = image_root.join("sub");
        std::fs::create_dir(&nested).unwrap();
        let nested_file = nested.join("b.png");
        std::fs::write(&nested_file, tiny_png()).unwrap();
        let mut nested_request = request_with_user_path(nested_file.to_str().unwrap());
        nested_request.image_root = Some(image_root.clone());
        assert!(user_url(&prepare_images(&nested_request).unwrap())
            .starts_with("data:image/png;base64,"));

        let outside = dir.path().join("outside.png");
        std::fs::write(&outside, tiny_png()).unwrap();
        let escaped = image_root.join("..").join("outside.png");
        let mut escaped_request = request_with_user_path(escaped.to_str().unwrap());
        escaped_request.image_root = Some(image_root.clone());
        assert!(user_url(&prepare_images(&escaped_request).unwrap())
            .starts_with("data:image/png;base64,"));

        let linked_root = dir.path().join("linked.jsonl.images");
        std::os::unix::fs::symlink(&image_root, &linked_root).unwrap();
        let through_link = linked_root.join("a.png");
        let mut linked = request_with_user_path(through_link.to_str().unwrap());
        linked.image_root = Some(linked_root);
        assert_eq!(
            prepare_images(&linked).unwrap_err(),
            format!("image file unavailable: {}", through_link.display())
        );
    }

    #[cfg(unix)]
    #[test]
    fn fifo_path_is_unavailable_within_two_seconds() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("img.fifo");
        mkfifo(&fifo);
        let err = prepare_within(&fifo, request_with_user_path(fifo.to_str().unwrap()));
        assert_eq!(err, format!("image file unavailable: {}", fifo.display()));

        let image_root = dir.path().join("s.jsonl.images");
        std::fs::create_dir(&image_root).unwrap();
        let child = image_root.join("child.fifo");
        mkfifo(&child);
        let mut rooted = request_with_user_path(child.to_str().unwrap());
        rooted.image_root = Some(image_root);
        let err = prepare_within(&child, rooted);
        assert_eq!(err, format!("image file unavailable: {}", child.display()));
    }

    #[cfg(unix)]
    fn mkfifo(path: &std::path::Path) {
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let rc = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    }

    #[cfg(unix)]
    fn prepare_within(fifo: &std::path::Path, request: ConversationRequest) -> String {
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(prepare_images(&request));
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(_)) => {
                let _ = handle.join();
                panic!("fifo path must not be prepared");
            }
            Ok(Err(message)) => {
                let _ = handle.join();
                message
            }
            Err(_) => {
                use std::os::unix::fs::OpenOptionsExt;
                let unblock = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(fifo);
                drop(unblock);
                panic!("fifo open blocked for 2 seconds");
            }
        }
    }

    #[test]
    fn image_error_display_is_the_message_without_a_prefix() {
        let error = SamplingError::Image {
            message: "image request is too large".into(),
        };
        assert_eq!(error.to_string(), "image request is too large");
        assert!(!error.to_string().starts_with("sampler config:"));
        assert!(!error.to_string().starts_with("transport:"));
    }

    #[tokio::test]
    async fn actor_emits_image_request_too_large_without_a_prefix() {
        let handle = SamplerHandle::spawn(sampler_config());
        let mut events = handle.subscribe();
        let mut request = request_with_n_remote_images(21);
        request.items.push(ConversationItem::user(
            "x".repeat(super::MAX_IMAGE_REQUEST_JSON_BYTES),
        ));
        handle.submit("img-too-large".into(), request);
        let event = timeout(Duration::from_secs(5), async {
            loop {
                match events.recv().await {
                    Ok(event @ SamplingEvent::Error { .. }) => return event,
                    Ok(_) => {}
                    Err(error) => panic!("{error}"),
                }
            }
        })
        .await
        .expect("image error event");
        match event {
            SamplingEvent::Error { request_id, error } => {
                assert_eq!(request_id, "img-too-large");
                assert_eq!(error.to_string(), "image request is too large");
                assert!(matches!(
                    error,
                    SamplingError::Image { message } if message == "image request is too large"
                ));
            }
            other => panic!("{other:?}"),
        }
    }
}
