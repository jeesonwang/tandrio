use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::mpsc;

pub(crate) const COPY_TIMEOUT: Duration = Duration::from_secs(1);

/// Image paste budget. Text copy stays at [`COPY_TIMEOUT`].
///
/// Allow up to 10s for a pasteboard probe before timing out.
pub(crate) const IMAGE_PASTE_TIMEOUT: Duration = Duration::from_secs(10);

fn image_read_timeout() -> Duration {
    #[cfg(test)]
    {
        Duration::from_millis(250)
    }
    #[cfg(not(test))]
    {
        IMAGE_PASTE_TIMEOUT
    }
}

#[derive(Debug, thiserror::Error, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClipboardError {
    #[error("clipboard unavailable. Check clipboard access in your terminal.")]
    Unavailable,
    #[error("clipboard timeout. Copy the content again and retry.")]
    Timeout,
    #[error("clipboard has no image. Copy an image before pasting.")]
    NoImage,
    #[error("clipboard image paste is unsupported. Provide the image file path instead.")]
    #[cfg_attr(any(target_os = "macos", target_os = "linux"), allow(dead_code))]
    Unsupported,
    #[error("image is too large")]
    TooLarge,
}

const MAX_CLIPBOARD_BITMAP_PIXELS: u64 = 48 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClipboardImage {
    File(std::path::PathBuf),
    /// PNG, JPEG, GIF, or WebP bytes already on the clipboard, or a PNG we encoded from a bitmap.
    Encoded(Vec<u8>),
}

#[async_trait::async_trait]
pub(crate) trait Clipboard: Send + Sync {
    async fn set_text(&self, text: String) -> Result<(), ClipboardError>;

    fn read_image(&self) -> Result<ClipboardImage, ClipboardError> {
        let _ = self;
        Err(ClipboardError::NoImage)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyKind {
    Selection,
    AssistantReply,
}

pub(crate) fn spawn_best_effort_copy(text: String) {
    tokio::spawn(async move {
        let clipboard = SystemClipboard::new();
        let _ = tokio::time::timeout(COPY_TIMEOUT, clipboard.set_text(text)).await;
    });
}

#[derive(Debug)]
pub(crate) struct CopyResult {
    pub kind: CopyKind,
    pub result: Result<(), ClipboardError>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClipboardCommand {
    pub program: String,
    pub args: Vec<String>,
}

impl ClipboardCommand {
    pub(crate) fn new(program: impl Into<String>, args: &[&str]) -> Self {
        Self {
            program: program.into(),
            args: args.iter().map(|arg| (*arg).to_string()).collect(),
        }
    }
}

pub(crate) fn platform_commands() -> Vec<ClipboardCommand> {
    #[cfg(target_os = "macos")]
    {
        vec![ClipboardCommand::new("pbcopy", &[])]
    }
    #[cfg(target_os = "linux")]
    {
        vec![
            ClipboardCommand::new("wl-copy", &[]),
            ClipboardCommand::new("xclip", &["-selection", "clipboard"]),
            ClipboardCommand::new("xsel", &["--clipboard", "--input"]),
        ]
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Vec::new()
    }
}

pub(crate) struct SystemClipboard {
    commands: Vec<ClipboardCommand>,
}

impl SystemClipboard {
    pub(crate) fn new() -> Self {
        Self {
            commands: platform_commands(),
        }
    }

    #[cfg(test)]
    pub(crate) fn from_commands(commands: Vec<ClipboardCommand>) -> Self {
        Self { commands }
    }
}

#[async_trait::async_trait]
impl Clipboard for SystemClipboard {
    async fn set_text(&self, text: String) -> Result<(), ClipboardError> {
        let mut last = ClipboardError::Unavailable;
        for command in &self.commands {
            match copy_with_command(command, &text).await {
                Ok(()) => return Ok(()),
                Err(err) => last = err,
            }
        }
        Err(last)
    }

    fn read_image(&self) -> Result<ClipboardImage, ClipboardError> {
        let _ = self;
        platform_clipboard_image()
    }
}

pub(crate) struct ImagePasteResult {
    pub session_id: String,
    pub generation: u64,
    pub outcome: Result<PathBuf, String>,
}

pub(crate) fn spawn_image_paste(
    clipboard: Arc<dyn Clipboard>,
    store: Arc<chat::SessionImageStore>,
    session_id: String,
    generation: u64,
    tx: mpsc::UnboundedSender<ImagePasteResult>,
) {
    tokio::spawn(async move {
        let outcome = paste_image_outcome(clipboard, store).await;
        let _ = tx.send(ImagePasteResult {
            session_id,
            generation,
            outcome,
        });
    });
}

async fn paste_image_outcome(
    clipboard: Arc<dyn Clipboard>,
    store: Arc<chat::SessionImageStore>,
) -> Result<PathBuf, String> {
    let read = tokio::time::timeout(
        image_read_timeout(),
        tokio::task::spawn_blocking(move || read_clipboard_bytes(clipboard.as_ref())),
    )
    .await;
    let bytes = match read {
        Err(_) => return Err(ClipboardError::Timeout.to_string()),
        Ok(Err(_)) => return Err(ClipboardError::Unavailable.to_string()),
        Ok(Ok(result)) => match result {
            Ok(bytes) => bytes,
            Err(message) => return Err(message),
        },
    };
    let stored =
        tokio::task::spawn_blocking(move || store_fitted_bytes(bytes, store.as_ref())).await;
    match stored {
        Ok(result) => result,
        Err(_) => Err(ClipboardError::Unavailable.to_string()),
    }
}

fn read_clipboard_bytes(clipboard: &dyn Clipboard) -> Result<Vec<u8>, String> {
    let image = clipboard.read_image().map_err(|err| err.to_string())?;
    bytes_from_clipboard_image(image)
}

fn store_fitted_bytes(bytes: Vec<u8>, store: &chat::SessionImageStore) -> Result<PathBuf, String> {
    // Header check only for encodings the session directory can keep. Decoding and
    // scaling a screenshot here takes seconds and is what made Ctrl+V lag.
    // The sampler fits the stored bytes on send.
    // GIF has no session extension. `fit_image` keeps the first frame as PNG.
    let image = protocol::accept_encoded_image(&bytes).map_err(str::to_string)?;
    let image = if protocol::extension_for_mime(image.mime).is_none() {
        protocol::fit_image(&bytes).map_err(str::to_string)?
    } else {
        image
    };
    store.store(&image).map_err(str::to_string)
}

pub(crate) fn bitmap_pixels_allowed(width: u32, height: u32) -> bool {
    match u64::from(width).checked_mul(u64::from(height)) {
        Some(pixels) => pixels <= MAX_CLIPBOARD_BITMAP_PIXELS,
        None => false,
    }
}

pub(crate) fn bytes_from_clipboard_image(image: ClipboardImage) -> Result<Vec<u8>, String> {
    match image {
        ClipboardImage::Encoded(bytes) => {
            if bytes.len() > protocol::MAX_RAW_IMAGE_BYTES {
                return Err("image is too large".to_string());
            }
            Ok(bytes)
        }
        ClipboardImage::File(path) => read_capped_image_file(&path),
    }
}

pub(crate) fn preferred_image_file(paths: &[PathBuf]) -> Option<PathBuf> {
    for path in paths {
        if file_sniffs_as_image(path) {
            return Some(path.clone());
        }
    }
    None
}

fn file_sniffs_as_image(path: &Path) -> bool {
    let mut file = match open_leaf_nofollow(path) {
        Ok(file) => file,
        Err(_) => return false,
    };
    let mut magic = [0u8; 12];
    let read = match read_prefix(&mut file, &mut magic) {
        Ok(count) => count,
        Err(_) => return false,
    };
    image_magic(&magic[..read])
}

fn read_capped_image_file(path: &Path) -> Result<Vec<u8>, String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(_) => return Err(image_file_unavailable(path)),
    };
    if !meta.file_type().is_file() {
        return Err(image_file_unavailable(path));
    }
    let mut file = match open_leaf_nofollow(path) {
        Ok(file) => file,
        Err(_) => return Err(image_file_unavailable(path)),
    };
    if meta.len() > protocol::MAX_RAW_IMAGE_BYTES as u64 {
        let mut magic = [0u8; 12];
        let read = match read_prefix(&mut file, &mut magic) {
            Ok(count) => count,
            Err(_) => return Err(image_file_unavailable(path)),
        };
        if !image_magic(&magic[..read]) {
            return Err("unsupported image format".to_string());
        }
        return Err("image is too large".to_string());
    }
    let mut limited = file.take((protocol::MAX_RAW_IMAGE_BYTES as u64).saturating_add(1));
    let mut bytes = Vec::new();
    if limited.read_to_end(&mut bytes).is_err() {
        return Err(image_file_unavailable(path));
    }
    if bytes.len() > protocol::MAX_RAW_IMAGE_BYTES {
        return Err("image is too large".to_string());
    }
    if !image_magic(&bytes) {
        return Err("unsupported image format".to_string());
    }
    Ok(bytes)
}

fn image_file_unavailable(path: &Path) -> String {
    format!("image file unavailable: {}", path.display())
}

fn image_magic(input: &[u8]) -> bool {
    if input.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return true;
    }
    if input.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return true;
    }
    if input.starts_with(b"GIF87a") || input.starts_with(b"GIF89a") {
        return true;
    }
    input.len() >= 12 && input.starts_with(b"RIFF") && &input[8..12] == b"WEBP"
}

fn read_prefix(file: &mut std::fs::File, magic: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0usize;
    while filled < magic.len() {
        match file.read(&mut magic[filled..]) {
            Ok(0) => return Ok(filled),
            Ok(count) => filled += count,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(filled)
}

fn open_leaf_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;
        let meta = std::fs::symlink_metadata(path)?;
        if !meta.file_type().is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nofollow_flags() | nonblock_flag())
            .open(path)?;
        let opened = file.metadata()?;
        if !opened.file_type().is_file() {
            drop(file);
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        // A FIFO open can block; drop O_NONBLOCK only after fstat says regular.
        clear_nonblock(file.as_raw_fd())?;
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "nofollow open is unsupported",
        ))
    }
}

#[cfg(unix)]
fn nofollow_flags() -> i32 {
    #[cfg(target_os = "linux")]
    {
        0x20000 | 0x80000
    }
    #[cfg(not(target_os = "linux"))]
    {
        0x100 | 0x01000000
    }
}

#[cfg(unix)]
fn nonblock_flag() -> i32 {
    #[cfg(target_os = "linux")]
    {
        0x800
    }
    #[cfg(not(target_os = "linux"))]
    {
        0x4
    }
}

#[cfg(unix)]
fn clear_nonblock(fd: i32) -> std::io::Result<()> {
    let flags = unsafe { fcntl(fd, 3, 0) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let cleared = flags & !nonblock_flag();
    if cleared != flags {
        let rc = unsafe { fcntl(fd, 4, cleared) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(unix)]
extern "C" {
    fn fcntl(fd: i32, cmd: i32, arg: i32) -> i32;
}

#[cfg(any(target_os = "macos", test))]
const ENCODED_PASTEBOARD_TYPES: &[&str] = &[
    "public.png",
    "public.jpeg",
    "public.gif",
    "org.webmproject.webp",
    "public.webp",
];

#[cfg(any(target_os = "macos", test))]
enum EncodedPasteboardRead {
    Missing,
    Bytes(Vec<u8>),
    TooLarge,
}

/// Prefer an encoded image the pasteboard already has.
///
/// A matching signature is not enough. The header, byte cap, and pixel cap have
/// to pass, or a broken PNG hides a later JPEG and the TIFF bitmap fallback.
/// `public.tiff` is absent here. Screenshots already advertise `public.png`.
#[cfg(any(target_os = "macos", test))]
fn first_encoded_pasteboard_image(
    mut read: impl FnMut(&str) -> EncodedPasteboardRead,
) -> Result<Option<Vec<u8>>, ClipboardError> {
    let mut saw_too_large = false;
    for uti in ENCODED_PASTEBOARD_TYPES {
        match read(uti) {
            EncodedPasteboardRead::Bytes(bytes) if image_magic(&bytes) => {
                match protocol::accept_encoded_image(&bytes) {
                    Ok(_) => return Ok(Some(bytes)),
                    Err("image is too large") => saw_too_large = true,
                    Err(_) => {}
                }
            }
            EncodedPasteboardRead::TooLarge => saw_too_large = true,
            EncodedPasteboardRead::Bytes(_) | EncodedPasteboardRead::Missing => {}
        }
    }
    if saw_too_large {
        Err(ClipboardError::TooLarge)
    } else {
        Ok(None)
    }
}

#[cfg(target_os = "macos")]
fn macos_encoded_pasteboard_image() -> Result<Option<Vec<u8>>, ClipboardError> {
    objc2::rc::autoreleasepool(|_| {
        use objc2_app_kit::NSPasteboard;
        use objc2_foundation::NSString;

        let pasteboard = NSPasteboard::generalPasteboard();
        let Some(types) = pasteboard.types() else {
            return Ok(None);
        };
        let mut names = Vec::with_capacity(types.count());
        for index in 0..types.count() {
            names.push(types.objectAtIndex(index).to_string());
        }
        first_encoded_pasteboard_image(|uti| {
            if !names.iter().any(|name| name == uti) {
                return EncodedPasteboardRead::Missing;
            }
            let Some(data) = pasteboard.dataForType(&NSString::from_str(uti)) else {
                return EncodedPasteboardRead::Missing;
            };
            if data.len() > protocol::MAX_RAW_IMAGE_BYTES {
                let prefix = nsdata_prefix(&data, 12);
                return if image_magic(&prefix) {
                    EncodedPasteboardRead::TooLarge
                } else {
                    EncodedPasteboardRead::Missing
                };
            }
            EncodedPasteboardRead::Bytes(data.to_vec())
        })
    })
}

#[cfg(target_os = "macos")]
fn nsdata_prefix(data: &objc2_foundation::NSData, max: usize) -> Vec<u8> {
    use std::ptr::NonNull;

    let len = max.min(data.len());
    let mut buf = vec![0u8; len];
    if let Some(ptr) = NonNull::new(buf.as_mut_ptr().cast()) {
        unsafe { data.getBytes_length(ptr, len) };
    }
    buf
}

/// Open arboard once at session start, off the UI thread.
///
/// This does not decode the clipboard and does not share a lock with Ctrl+V.
/// A stuck read must not make the next paste wait out its timeout.
pub(crate) fn prewarm_image_pasteboard() {
    #[cfg(all(any(target_os = "macos", target_os = "linux"), not(test)))]
    {
        tokio::spawn(async {
            let _ = tokio::task::spawn_blocking(|| {
                let _ = arboard::Clipboard::new();
            })
            .await;
        });
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn platform_clipboard_image() -> Result<ClipboardImage, ClipboardError> {
    // Each read opens its own clipboard. Holding a process lock across the
    // system call would keep later pastes queued behind a timed-out read.
    let mut clipboard = match arboard::Clipboard::new() {
        Ok(clipboard) => clipboard,
        Err(_) => return Err(ClipboardError::Unavailable),
    };
    if let Ok(paths) = clipboard.get().file_list() {
        if let Some(path) = preferred_image_file(&paths) {
            return Ok(ClipboardImage::File(path));
        }
    }
    #[cfg(target_os = "macos")]
    match macos_encoded_pasteboard_image() {
        Ok(Some(bytes)) => return Ok(ClipboardImage::Encoded(bytes)),
        Ok(None) => {}
        Err(err) => return Err(err),
    }
    match clipboard.get_image() {
        Ok(image) => bitmap_to_png(image),
        Err(arboard::Error::ContentNotAvailable) => Err(ClipboardError::NoImage),
        Err(_) => Err(ClipboardError::Unavailable),
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn bitmap_to_png(image: arboard::ImageData<'_>) -> Result<ClipboardImage, ClipboardError> {
    let width = match u32::try_from(image.width) {
        Ok(width) => width,
        Err(_) => return Err(ClipboardError::Unavailable),
    };
    let height = match u32::try_from(image.height) {
        Ok(height) => height,
        Err(_) => return Err(ClipboardError::Unavailable),
    };
    if !bitmap_pixels_allowed(width, height) {
        return Err(ClipboardError::TooLarge);
    }
    let pixels = match u64::from(width).checked_mul(u64::from(height)) {
        Some(pixels) => pixels,
        None => return Err(ClipboardError::Unavailable),
    };
    let expected = match pixels.checked_mul(4) {
        Some(expected) => expected,
        None => return Err(ClipboardError::Unavailable),
    };
    if u64::try_from(image.bytes.len()).ok() != Some(expected) {
        return Err(ClipboardError::Unavailable);
    }
    match encode_clipboard_bitmap(width, height, &image.bytes) {
        Ok(png) => Ok(ClipboardImage::Encoded(png)),
        Err(_) => Err(ClipboardError::Unavailable),
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn encode_clipboard_bitmap(
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<Vec<u8>, ClipboardError> {
    let buffer = match image::RgbaImage::from_raw(width, height, rgba.to_vec()) {
        Some(buffer) => buffer,
        None => return Err(ClipboardError::Unavailable),
    };
    let mut png = Vec::new();
    let encoded = image::DynamicImage::ImageRgba8(buffer)
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png);
    if encoded.is_err() {
        return Err(ClipboardError::Unavailable);
    }
    Ok(png)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn platform_clipboard_image() -> Result<ClipboardImage, ClipboardError> {
    Err(ClipboardError::Unsupported)
}

async fn copy_with_command(command: &ClipboardCommand, text: &str) -> Result<(), ClipboardError> {
    let mut child = Command::new(&command.program)
        .args(&command.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| ClipboardError::Unavailable)?;
    let mut stdin = child.stdin.take().ok_or(ClipboardError::Unavailable)?;
    stdin
        .write_all(text.as_bytes())
        .await
        .map_err(|_| ClipboardError::Unavailable)?;
    stdin
        .shutdown()
        .await
        .map_err(|_| ClipboardError::Unavailable)?;
    drop(stdin);
    let status = child
        .wait()
        .await
        .map_err(|_| ClipboardError::Unavailable)?;
    if status.success() {
        Ok(())
    } else {
        Err(ClipboardError::Unavailable)
    }
}

pub(crate) fn spawn_copy(
    clipboard: Arc<dyn Clipboard>,
    kind: CopyKind,
    text: String,
    tx: mpsc::UnboundedSender<CopyResult>,
) {
    tokio::spawn(async move {
        let result = tokio::time::timeout(COPY_TIMEOUT, clipboard.set_text(text)).await;
        let _ = tx.send(CopyResult {
            kind,
            result: match result {
                Ok(inner) => inner,
                Err(_) => Err(ClipboardError::Timeout),
            },
        });
    });
}

#[cfg(test)]
pub(crate) struct MemoryClipboard {
    texts: std::sync::Mutex<Vec<String>>,
}

#[cfg(test)]
impl MemoryClipboard {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            texts: std::sync::Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn texts(&self) -> Vec<String> {
        self.texts.lock().expect("clipboard mutex").clone()
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl Clipboard for MemoryClipboard {
    async fn set_text(&self, text: String) -> Result<(), ClipboardError> {
        self.texts.lock().expect("clipboard mutex").push(text);
        Ok(())
    }
}

#[cfg(test)]
pub(crate) struct FakeImageClipboard {
    result: std::sync::Mutex<Result<ClipboardImage, ClipboardError>>,
}

#[cfg(test)]
impl FakeImageClipboard {
    pub(crate) fn png(bytes: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            result: std::sync::Mutex::new(Ok(ClipboardImage::Encoded(bytes))),
        })
    }

    pub(crate) fn none() -> Arc<Self> {
        Arc::new(Self {
            result: std::sync::Mutex::new(Err(ClipboardError::NoImage)),
        })
    }

    pub(crate) fn file(path: std::path::PathBuf) -> Arc<Self> {
        Arc::new(Self {
            result: std::sync::Mutex::new(Ok(ClipboardImage::File(path))),
        })
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl Clipboard for FakeImageClipboard {
    async fn set_text(&self, _text: String) -> Result<(), ClipboardError> {
        Ok(())
    }

    fn read_image(&self) -> Result<ClipboardImage, ClipboardError> {
        self.result.lock().expect("clipboard image").clone()
    }
}

#[cfg(test)]
pub(crate) struct GatedImageClipboard {
    started: Arc<std::sync::atomic::AtomicBool>,
    release: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    image: ClipboardImage,
}

#[cfg(test)]
impl GatedImageClipboard {
    pub(crate) fn png(bytes: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            release: Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new())),
            image: ClipboardImage::Encoded(bytes),
        })
    }

    pub(crate) fn started(&self) -> bool {
        self.started.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn release(&self) {
        let (lock, condvar) = &*self.release;
        let mut ready = lock.lock().expect("clipboard gate");
        *ready = true;
        condvar.notify_all();
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl Clipboard for GatedImageClipboard {
    async fn set_text(&self, _text: String) -> Result<(), ClipboardError> {
        Ok(())
    }

    fn read_image(&self) -> Result<ClipboardImage, ClipboardError> {
        self.started
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let (lock, condvar) = &*self.release;
        let mut ready = lock.lock().expect("clipboard gate");
        while !*ready {
            ready = condvar.wait(ready).expect("clipboard gate");
        }
        Ok(self.image.clone())
    }
}

#[cfg(test)]
pub(crate) struct FailingClipboard;

#[cfg(test)]
#[async_trait::async_trait]
impl Clipboard for FailingClipboard {
    async fn set_text(&self, _text: String) -> Result<(), ClipboardError> {
        Err(ClipboardError::Unavailable)
    }
}

#[cfg(test)]
pub(crate) struct SlowClipboard {
    delay: Duration,
    dropped: Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(test)]
impl SlowClipboard {
    pub(crate) fn new(delay: Duration) -> (Arc<Self>, Arc<std::sync::atomic::AtomicBool>) {
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        (
            Arc::new(Self {
                delay,
                dropped: Arc::clone(&dropped),
            }),
            dropped,
        )
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl Clipboard for SlowClipboard {
    async fn set_text(&self, _text: String) -> Result<(), ClipboardError> {
        struct Guard(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let _guard = Guard(Arc::clone(&self.dropped));
        tokio::time::sleep(self.delay).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    #[test]
    fn platform_commands_match_host() {
        let commands = platform_commands();
        #[cfg(target_os = "macos")]
        {
            assert_eq!(commands, vec![ClipboardCommand::new("pbcopy", &[])]);
        }
        #[cfg(target_os = "linux")]
        {
            assert_eq!(
                commands,
                vec![
                    ClipboardCommand::new("wl-copy", &[]),
                    ClipboardCommand::new("xclip", &["-selection", "clipboard"]),
                    ClipboardCommand::new("xsel", &["--clipboard", "--input"]),
                ]
            );
        }
    }

    #[tokio::test]
    async fn system_clipboard_falls_back_and_writes_stdin() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("copied.txt");
        let helper = dir.path().join("clip-helper");
        std::fs::write(&helper, format!("#!/bin/sh\ncat > {}\n", out.display()))
            .expect("write helper");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
        let clipboard = SystemClipboard::from_commands(vec![
            ClipboardCommand::new(dir.path().join("missing-bin").to_string_lossy(), &[]),
            ClipboardCommand::new(helper.to_string_lossy(), &[]),
        ]);
        clipboard
            .set_text("hello clipboard".into())
            .await
            .expect("copy");
        assert_eq!(
            std::fs::read_to_string(out).expect("read copy"),
            "hello clipboard"
        );
    }

    #[tokio::test]
    async fn system_clipboard_unavailable_hides_os_error_text() {
        let clipboard = SystemClipboard::from_commands(vec![ClipboardCommand::new(
            "definitely-not-a-clipboard-command",
            &[],
        )]);
        let err = clipboard
            .set_text("secret".into())
            .await
            .expect_err("missing command");
        assert_eq!(err, ClipboardError::Unavailable);
        assert_eq!(
            err.to_string(),
            "clipboard unavailable. Check clipboard access in your terminal."
        );
        assert!(!err.to_string().contains("secret"));
        assert!(!err.to_string().contains("No such file"));
    }

    #[tokio::test]
    async fn copy_worker_memory_clipboard_succeeds() {
        let clipboard = MemoryClipboard::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        spawn_copy(
            Arc::clone(&clipboard) as Arc<dyn Clipboard>,
            CopyKind::Selection,
            "raw reasoning".into(),
            tx,
        );
        let result = rx.recv().await.expect("copy result");
        assert_eq!(result.kind, CopyKind::Selection);
        assert_eq!(result.result, Ok(()));
        assert_eq!(clipboard.texts(), vec!["raw reasoning".to_string()]);
    }

    #[tokio::test]
    async fn copy_worker_immediate_failure() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        spawn_copy(
            Arc::new(FailingClipboard),
            CopyKind::Selection,
            "tool body".into(),
            tx,
        );
        let result = rx.recv().await.expect("copy result");
        assert_eq!(result.kind, CopyKind::Selection);
        assert_eq!(result.result, Err(ClipboardError::Unavailable));
    }

    #[tokio::test]
    async fn copy_worker_timeout_drops_slow_future() {
        let (clipboard, dropped) = SlowClipboard::new(Duration::from_secs(5));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let started = Instant::now();
        spawn_copy(clipboard, CopyKind::Selection, "slow".into(), tx);
        let result = tokio::time::timeout(Duration::from_millis(1500), rx.recv())
            .await
            .expect("worker should finish at the 1s timeout")
            .expect("copy result");
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "timeout must not wait for the 5s clipboard future"
        );
        assert_eq!(result.result, Err(ClipboardError::Timeout));
        assert!(
            dropped.load(Ordering::SeqCst),
            "timed-out set_text future must be dropped"
        );
    }

    fn tiny_png() -> Vec<u8> {
        vec![
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 2, 0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 224, 81,
            178, 0, 0, 0, 164, 0, 103, 152, 208, 224, 152, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96,
            130,
        ]
    }

    #[test]
    fn encoded_pasteboard_image_reads_png_and_stops() {
        let png = tiny_png();
        let mut requested = Vec::new();
        let found = first_encoded_pasteboard_image(|uti| {
            requested.push(uti.to_string());
            if uti == "public.png" {
                EncodedPasteboardRead::Bytes(png.clone())
            } else {
                panic!("png is present; must not read {uti}");
            }
        })
        .expect("png is within the cap");
        assert_eq!(found.as_deref(), Some(png.as_slice()));
        assert_eq!(requested, ["public.png"]);
        assert!(!ENCODED_PASTEBOARD_TYPES.contains(&"public.tiff"));
    }

    #[test]
    fn encoded_pasteboard_image_skips_a_broken_png_and_a_jpeg_magic() {
        let mut broken_png = tiny_png();
        broken_png.truncate(8);
        broken_png.extend_from_slice(b"not-ihdr");
        let jpeg_magic = vec![0xFF, 0xD8, 0xFF, 0xD9];
        let mut requested = Vec::new();
        let found = first_encoded_pasteboard_image(|uti| {
            requested.push(uti.to_string());
            match uti {
                "public.png" => EncodedPasteboardRead::Bytes(broken_png.clone()),
                "public.jpeg" => EncodedPasteboardRead::Bytes(jpeg_magic.clone()),
                _ => EncodedPasteboardRead::Missing,
            }
        })
        .expect("a broken header is not a hard error");
        assert!(found.is_none());
        assert!(requested.iter().any(|uti| uti == "public.gif"));
    }

    #[test]
    fn encoded_pasteboard_image_reports_an_oversize_png_without_reading_tiff() {
        let mut requested = Vec::new();
        let err = first_encoded_pasteboard_image(|uti| {
            requested.push(uti.to_string());
            assert_ne!(uti, "public.tiff");
            if uti == "public.png" {
                EncodedPasteboardRead::TooLarge
            } else {
                EncodedPasteboardRead::Missing
            }
        })
        .expect_err("oversize encoded image");
        assert_eq!(err, ClipboardError::TooLarge);
        assert_eq!(requested[0], "public.png");
    }

    #[test]
    fn encoded_pasteboard_image_is_absent_when_no_encoded_type_matches() {
        let found = first_encoded_pasteboard_image(|_| EncodedPasteboardRead::Missing)
            .expect("missing encoded image is not an error");
        assert!(found.is_none());
    }

    #[test]
    fn clipboard_error_display_is_spec_text() {
        assert_eq!(
            ClipboardError::NoImage.to_string(),
            "clipboard has no image. Copy an image before pasting."
        );
        assert_eq!(
            ClipboardError::Unavailable.to_string(),
            "clipboard unavailable. Check clipboard access in your terminal."
        );
        assert_eq!(
            ClipboardError::Timeout.to_string(),
            "clipboard timeout. Copy the content again and retry."
        );
        assert_eq!(
            ClipboardError::Unsupported.to_string(),
            "clipboard image paste is unsupported. Provide the image file path instead."
        );
    }

    #[test]
    fn preferred_image_file_skips_non_images() {
        let dir = tempfile::tempdir().expect("tempdir");
        let text = dir.path().join("notes.txt");
        let png = dir.path().join("shot.png");
        let later = dir.path().join("later.png");
        std::fs::write(&text, b"hello").expect("text");
        std::fs::write(
            &png,
            [
                137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0,
                1, 8, 2, 0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99,
                224, 81, 178, 0, 0, 0, 164, 0, 103, 152, 208, 224, 152, 0, 0, 0, 0, 73, 69, 78, 68,
                174, 66, 96, 130,
            ],
        )
        .expect("png");
        std::fs::write(&later, b"not-first").expect("later");

        let chosen = preferred_image_file(&[text, png.clone(), later]).expect("first image");
        assert_eq!(chosen, png);
        assert!(preferred_image_file(&[dir.path().join("missing.txt")]).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn clipboard_image_fifo_sniff_returns_within_two_seconds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fifo = dir.path().join("clip.fifo");
        let png = dir.path().join("shot.png");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo");
        assert!(status.success());
        std::fs::write(
            &png,
            [
                137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0,
                1, 8, 2, 0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99,
                224, 81, 178, 0, 0, 0, 164, 0, 103, 152, 208, 224, 152, 0, 0, 0, 0, 73, 69, 78, 68,
                174, 66, 96, 130,
            ],
        )
        .expect("png");
        let paths = vec![fifo.clone(), png.clone()];
        let fifo_unblock = fifo.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let chosen = preferred_image_file(&paths);
            let read = bytes_from_clipboard_image(ClipboardImage::File(fifo));
            let _ = tx.send((chosen, read));
        });
        let (chosen, read) = match rx.recv_timeout(std::time::Duration::from_secs(2)) {
            Ok(result) => {
                let _ = handle.join();
                result
            }
            Err(_) => {
                use std::os::unix::fs::OpenOptionsExt;
                let unblock1 = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&fifo_unblock);
                drop(unblock1);
                let unblock2 = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&fifo_unblock);
                drop(unblock2);
                panic!("clipboard fifo sniff blocked for 2 seconds");
            }
        };
        assert_eq!(chosen, Some(png));
        let err = read.expect_err("fifo is not a clipboard image");
        assert!(
            err.starts_with("image file unavailable:"),
            "fifo read must fail closed: {err}"
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn clipboard_bitmap_encodes_png_within_pixel_cap() {
        let rgba_len = 4096usize.saturating_mul(4096).saturating_mul(4);
        assert!(
            rgba_len > protocol::MAX_RAW_IMAGE_BYTES,
            "this RGBA size is over the raw file cap and must still be encodable"
        );
        assert!(bitmap_pixels_allowed(4096, 4096));
        assert!(!bitmap_pixels_allowed(8192, 8192));

        let png = encode_clipboard_bitmap(1, 1, &[12, 34, 56, 255]).expect("encode bitmap");
        assert!(png.starts_with(&[0x89, b'P', b'N', b'G']));
        let fitted = protocol::fit_image(&png).expect("fit encoded png");
        assert_eq!(fitted.mime, "image/png");
        assert_eq!(fitted.bytes, png);
    }

    #[test]
    fn image_paste_budget_exceeds_copy_timeout() {
        assert_eq!(IMAGE_PASTE_TIMEOUT, Duration::from_secs(10));
        assert!(IMAGE_PASTE_TIMEOUT > COPY_TIMEOUT);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn encoded_pasteboard_image_uses_a_later_valid_jpeg() {
        let jpeg = encode_rgb(1, 1, image::ImageFormat::Jpeg);
        let mut broken_png = tiny_png();
        broken_png.truncate(8);
        broken_png.extend_from_slice(b"not-ihdr");
        let mut requested = Vec::new();
        let found = first_encoded_pasteboard_image(|uti| {
            requested.push(uti.to_string());
            match uti {
                "public.png" => EncodedPasteboardRead::Bytes(broken_png.clone()),
                "public.jpeg" => EncodedPasteboardRead::Bytes(jpeg.clone()),
                _ => panic!("valid jpeg must stop the search, got {uti}"),
            }
        })
        .expect("jpeg header");
        assert_eq!(found.as_deref(), Some(jpeg.as_slice()));
        assert_eq!(requested, ["public.png", "public.jpeg"]);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn clipboard_png_is_stored_unscaled_and_gif_becomes_png() {
        let dir = tempfile::tempdir().expect("tempdir");
        let session = dir.path().join("s.jsonl");
        std::fs::write(&session, b"").expect("session");
        let store = chat::SessionImageStore::open(&session).expect("store");

        let wide = encode_rgb(3000, 10, image::ImageFormat::Png);
        let fitted = protocol::fit_image(&wide).expect("wide png fits");
        assert_ne!(
            fitted.bytes, wide,
            "the fixture must be one that fit would scale"
        );
        let stored_path = store_fitted_bytes(wide.clone(), &store).expect("store png");
        let stored = std::fs::read(&stored_path).expect("read stored png");
        assert_eq!(stored, wide);
        assert_eq!(
            stored_path.extension().and_then(|ext| ext.to_str()),
            Some("png")
        );

        let gif = encode_rgb(1, 1, image::ImageFormat::Gif);
        let gif_path = store_fitted_bytes(gif.clone(), &store).expect("store gif");
        let stored_gif = std::fs::read(&gif_path).expect("read stored gif");
        assert_ne!(stored_gif, gif);
        assert!(stored_gif.starts_with(&[0x89, b'P', b'N', b'G']));
        assert_eq!(
            gif_path.extension().and_then(|ext| ext.to_str()),
            Some("png")
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn encode_rgb(width: u32, height: u32, format: image::ImageFormat) -> Vec<u8> {
        let image = image::RgbImage::from_pixel(width, height, image::Rgb([12, 34, 56]));
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgb8(image)
            .write_to(&mut std::io::Cursor::new(&mut bytes), format)
            .expect("encode test image");
        bytes
    }
}
