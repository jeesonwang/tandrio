use std::io::Cursor;

use base64::Engine as _;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{
    DynamicImage, ExtendedColorType, GenericImageView, ImageError, ImageFormat, ImageReader, Rgba,
    RgbaImage,
};
use serde::de::Error;
use serde::{Deserialize, Deserializer, Serialize};

use crate::file_mention::scan_mentions;

const IMAGE_ATTACHMENT_INVALID: &str = "image attachment state invalid";
const UNSUPPORTED_IMAGE_URL: &str = "unsupported image URL";
const UNSUPPORTED_IMAGE_FORMAT: &str = "unsupported image format";
const INVALID_IMAGE_DATA: &str = "invalid image data";
const IMAGE_TOO_LARGE: &str = "image is too large";

pub const MAX_RAW_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_IMAGE_EDGE: u32 = 2048;
const MAX_IMAGE_PIXELS: u64 = 48 * 1024 * 1024;
/// Maximum encoded size of one image returned by the fitter.
pub const MAX_FITTED_IMAGE_BYTES: usize = 5 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FittedImage {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
    pub width: u32,
    pub height: u32,
    pub decoded_width: u32,
    pub decoded_height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ImageRef {
    Path { path: String },
    Url { url: String },
}

impl ImageRef {
    pub fn path(path: impl Into<String>) -> Self {
        Self::Path { path: path.into() }
    }

    pub fn remote(url: impl Into<String>) -> Result<Self, &'static str> {
        let url = url.into();
        if url.starts_with("http:") || url.starts_with("https:") {
            Ok(Self::Url { url })
        } else {
            Err(UNSUPPORTED_IMAGE_URL)
        }
    }
}

impl<'de> Deserialize<'de> for ImageRef {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        match ImageRefDe::deserialize(deserializer)? {
            ImageRefDe::Legacy(url) => Ok(Self::Url { url }),
            ImageRefDe::Object(object) => object.into_image_ref().map_err(D::Error::custom),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageSpan {
    pub id: String,
    pub start: usize,
    pub end: usize,
    pub placeholder: String,
    pub image: ImageRef,
}

pub fn validate_image_spans(text: &str, spans: &[ImageSpan]) -> Result<(), &'static str> {
    let mut ordered_starts: Vec<usize> = spans.iter().map(|span| span.start).collect();
    let original_starts = ordered_starts.clone();
    ordered_starts.sort_unstable();
    if ordered_starts != original_starts {
        return Err(IMAGE_ATTACHMENT_INVALID);
    }

    let mut ids: Vec<&str> = spans.iter().map(|span| span.id.as_str()).collect();
    ids.sort_unstable();
    if ids.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(IMAGE_ATTACHMENT_INVALID);
    }

    let mut previous_end: Option<usize> = None;
    for span in spans {
        if span.end < span.start || span.end > text.len() {
            return Err(IMAGE_ATTACHMENT_INVALID);
        }
        if !text.is_char_boundary(span.start) || !text.is_char_boundary(span.end) {
            return Err(IMAGE_ATTACHMENT_INVALID);
        }
        if previous_end.is_some_and(|end| span.start < end) {
            return Err(IMAGE_ATTACHMENT_INVALID);
        }
        if &text[span.start..span.end] != span.placeholder.as_str() {
            return Err(IMAGE_ATTACHMENT_INVALID);
        }
        previous_end = Some(span.end);
    }
    Ok(())
}

/// Extract reusable prompt text, preserving literal image labels and file mention boundaries.
pub fn text_without_image_spans(text: &str, spans: &[ImageSpan]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut start = 0;
    for span in spans {
        let Some(segment) = text.get(start..span.start) else {
            continue;
        };
        if text.get(span.start..span.end) == Some(span.placeholder.as_str()) {
            append_prompt_segment(&mut out, segment);
            start = span.end;
        }
    }
    append_prompt_segment(&mut out, &text[start..]);
    out
}

fn append_prompt_segment(out: &mut String, segment: &str) {
    let boundary = out.len();
    let start = out.rfind(['\r', '\n']).map_or(0, |offset| offset + 1);
    let end = boundary + segment.find(['\r', '\n']).unwrap_or(segment.len());
    out.push_str(segment);

    // Dispatch treats image spans as line boundaries for both mention parsing
    // and the longer-path lookup for bare mentions. Preserve that behavior on recall.
    let line = &out[start..end];
    let offset = boundary - start;
    let (left, right) = line.split_at(offset);
    if left.trim().is_empty() || right.trim().is_empty() {
        return;
    }
    let needs_boundary = scan_mentions(left).any(|mention| !mention.quoted) || {
        let separate_spans = scan_mentions(left).map(|mention| mention.span).chain(
            scan_mentions(right)
                .map(|mention| offset + mention.span.start..offset + mention.span.end),
        );
        !scan_mentions(line)
            .map(|mention| mention.span)
            .eq(separate_spans)
    };
    if needs_boundary {
        out.insert(boundary, '\n');
    }
}

pub fn try_shift_image_spans(
    spans: &mut [ImageSpan],
    added_prefix: usize,
) -> Result<(), &'static str> {
    for span in spans.iter() {
        if span.start.checked_add(added_prefix).is_none()
            || span.end.checked_add(added_prefix).is_none()
        {
            return Err(IMAGE_ATTACHMENT_INVALID);
        }
    }
    for span in spans {
        span.start += added_prefix;
        span.end += added_prefix;
    }
    Ok(())
}

/// Panics if `start` or `end` overflows. Production callers use [`try_shift_image_spans`].
pub fn shift_image_spans(spans: &mut [ImageSpan], added_prefix: usize) {
    try_shift_image_spans(spans, added_prefix).expect(IMAGE_ATTACHMENT_INVALID);
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ImageRefDe {
    Legacy(String),
    Object(ImageRefObject),
}

#[derive(Deserialize)]
struct ImageRefObject {
    kind: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    url: Option<String>,
}

impl ImageRefObject {
    fn into_image_ref(self) -> Result<ImageRef, &'static str> {
        match self.kind.as_str() {
            "path" => non_empty(self.path).map(|path| ImageRef::Path { path }),
            "url" => non_empty(self.url).map(|url| ImageRef::Url { url }),
            _ => Err(IMAGE_ATTACHMENT_INVALID),
        }
    }
}

fn non_empty(value: Option<String>) -> Result<String, &'static str> {
    match value {
        Some(value) if !value.is_empty() => Ok(value),
        _ => Err(IMAGE_ATTACHMENT_INVALID),
    }
}

pub fn fit_image(input: &[u8]) -> Result<FittedImage, &'static str> {
    if input.len() > MAX_RAW_IMAGE_BYTES {
        return Err(IMAGE_TOO_LARGE);
    }
    let mime = sniff_mime(input).ok_or(UNSUPPORTED_IMAGE_FORMAT)?;
    let (width, height) = read_dimensions(input)?;
    // `Limits` has no total-pixel field, and its allocation cap is not strict for every decoder.
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or(IMAGE_TOO_LARGE)?;
    if pixels > MAX_IMAGE_PIXELS {
        return Err(IMAGE_TOO_LARGE);
    }
    let image = decode_within_limits(input, width, height)?;
    let (decoded_width, decoded_height) = image.dimensions();
    if mime != "image/gif"
        && decoded_width <= MAX_IMAGE_EDGE
        && decoded_height <= MAX_IMAGE_EDGE
        && input.len() <= MAX_FITTED_IMAGE_BYTES
    {
        return Ok(FittedImage {
            bytes: input.to_vec(),
            mime,
            width: decoded_width,
            height: decoded_height,
            decoded_width,
            decoded_height,
        });
    }

    let image = scale_long_side(image);
    let (width, height) = image.dimensions();
    let png = encode_png(&image)?;
    if png.len() <= MAX_FITTED_IMAGE_BYTES {
        return Ok(FittedImage {
            bytes: png,
            mime: "image/png",
            width,
            height,
            decoded_width,
            decoded_height,
        });
    }
    let jpeg = encode_jpeg(&image)?;
    if jpeg.len() <= MAX_FITTED_IMAGE_BYTES {
        return Ok(FittedImage {
            bytes: jpeg,
            mime: "image/jpeg",
            width,
            height,
            decoded_width,
            decoded_height,
        });
    }
    Err(IMAGE_TOO_LARGE)
}

/// Check the header and keep the original bytes. Does not decode or scale.
///
/// Clipboard paste stores this result so the chip can appear immediately.
/// A 3024-wide screenshot takes several seconds to decode and scale; Command+V
/// never does that work, and the UI avoids doing it before the image shows.
/// [`fit_image`] still runs when a request is built.
pub fn accept_encoded_image(input: &[u8]) -> Result<FittedImage, &'static str> {
    if input.len() > MAX_RAW_IMAGE_BYTES {
        return Err(IMAGE_TOO_LARGE);
    }
    let mime = sniff_mime(input).ok_or(UNSUPPORTED_IMAGE_FORMAT)?;
    let (width, height) = read_dimensions(input)?;
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or(IMAGE_TOO_LARGE)?;
    if pixels > MAX_IMAGE_PIXELS {
        return Err(IMAGE_TOO_LARGE);
    }
    Ok(FittedImage {
        bytes: input.to_vec(),
        mime,
        width,
        height,
        decoded_width: width,
        decoded_height: height,
    })
}

pub fn extension_for_mime(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some(".png"),
        "image/jpeg" => Some(".jpg"),
        "image/webp" => Some(".webp"),
        _ => None,
    }
}

/// `n` is already 1-based and restarts at 1 for each encoded container.
pub fn attached_image_label(n: usize) -> String {
    format!("[attached image {n}]")
}

/// `n` is already 1-based. Only `call_id` is escaped, so the label stays one line.
pub fn tool_image_label(n: usize, call_id: &str) -> String {
    format!(
        "[tool image {n} from call ID {}]",
        escape_tool_call_id(call_id)
    )
}

fn escape_tool_call_id(call_id: &str) -> String {
    let mut escaped = String::with_capacity(call_id.len());
    for ch in call_id.chars() {
        match ch {
            '\\' => escaped.push_str(r"\\"),
            ']' => escaped.push_str(r"\]"),
            '\r' => escaped.push_str(r"\r"),
            '\n' => escaped.push_str(r"\n"),
            '\t' => escaped.push_str(r"\t"),
            ch if ch.is_ascii_control() => {
                escaped.push_str(&format!("\\u{{{:02X}}}", u32::from(ch)));
            }
            ch => escaped.push(ch),
        }
    }
    escaped
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PreparedImageUrl<'a> {
    Remote(&'a str),
    Data {
        media_type: &'static str,
        data: &'a str,
    },
}

pub(crate) fn prepared_image_url(url: &str) -> Result<PreparedImageUrl<'_>, &'static str> {
    if url.starts_with("https:") || url.starts_with("http:") {
        return Ok(PreparedImageUrl::Remote(url));
    }
    if let Some((media_type, data)) = split_data_image_url(url) {
        return Ok(PreparedImageUrl::Data { media_type, data });
    }
    Err(UNSUPPORTED_IMAGE_URL)
}

fn split_data_image_url(url: &str) -> Option<(&'static str, &str)> {
    const PREFIXES: [(&str, &str); 4] = [
        ("data:image/png;base64,", "image/png"),
        ("data:image/jpeg;base64,", "image/jpeg"),
        ("data:image/gif;base64,", "image/gif"),
        ("data:image/webp;base64,", "image/webp"),
    ];
    for (prefix, media_type) in PREFIXES {
        if let Some(data) = url.strip_prefix(prefix) {
            return Some((media_type, data));
        }
    }
    None
}

pub fn decode_data_url(url: &str) -> Result<Vec<u8>, &'static str> {
    let payload = data_url_payload(url)?;
    let decoded_len = standard_decoded_len(payload)?;
    if decoded_len > MAX_RAW_IMAGE_BYTES {
        return Err(IMAGE_TOO_LARGE);
    }
    // `decode_slice` allocates nothing itself, but the output buffer must cover its estimate.
    let estimate = base64::decoded_len_estimate(payload.len());
    let mut output = vec![0u8; estimate];
    let written = base64::engine::general_purpose::STANDARD
        .decode_slice(payload, &mut output)
        .map_err(|_| INVALID_IMAGE_DATA)?;
    output.truncate(written);
    if output.len() > MAX_RAW_IMAGE_BYTES {
        return Err(IMAGE_TOO_LARGE);
    }
    Ok(output)
}

fn data_url_payload(url: &str) -> Result<&str, &'static str> {
    split_data_image_url(url)
        .map(|(_, data)| data)
        .ok_or(UNSUPPORTED_IMAGE_URL)
}

fn standard_decoded_len(payload: &str) -> Result<usize, &'static str> {
    let bytes = payload.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err(INVALID_IMAGE_DATA);
    }
    let padding = match bytes {
        [.., b'=', b'='] => 2,
        [.., b'='] => 1,
        _ => 0,
    };
    if padding == 2 && bytes.len() >= 3 && bytes[bytes.len() - 3] == b'=' {
        return Err(INVALID_IMAGE_DATA);
    }
    Ok(bytes.len() / 4 * 3 - padding)
}

fn sniff_mime(input: &[u8]) -> Option<&'static str> {
    if input.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if input.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if input.starts_with(b"GIF87a") || input.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if input.len() >= 12 && input.starts_with(b"RIFF") && &input[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn read_dimensions(input: &[u8]) -> Result<(u32, u32), &'static str> {
    let reader = ImageReader::new(Cursor::new(input))
        .with_guessed_format()
        .map_err(|_| INVALID_IMAGE_DATA)?;
    reader.into_dimensions().map_err(image_failure)
}

fn decode_within_limits(
    input: &[u8],
    width: u32,
    height: u32,
) -> Result<DynamicImage, &'static str> {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(width);
    limits.max_image_height = Some(height);
    limits.max_alloc = Some(
        u64::from(width)
            .saturating_mul(u64::from(height))
            .saturating_mul(8)
            .saturating_add(32 * 1024 * 1024),
    );
    let mut reader = ImageReader::new(Cursor::new(input))
        .with_guessed_format()
        .map_err(|_| INVALID_IMAGE_DATA)?;
    reader.limits(limits);
    let allocation = u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(8)
        .saturating_add(32 * 1024 * 1024);
    let mut reservation = crate::delivery::reserve_encode_copy(
        usize::try_from(allocation).map_err(|_| IMAGE_TOO_LARGE)?,
    )
    .map_err(|_| "content budget exceeded")?;
    let image = reader.decode().map_err(image_failure)?;
    if let Some(mut peak) = reservation.take() {
        let retained = peak
            .split(1, image.as_bytes().len())
            .map_err(|_| "content budget exceeded")?;
        crate::delivery::keep_encode_copy(retained);
        // Return transient decoder capacity, keeping the resulting pixels charged.
    }
    Ok(image)
}

fn image_failure(error: ImageError) -> &'static str {
    match error {
        ImageError::Limits(_) => IMAGE_TOO_LARGE,
        _ => INVALID_IMAGE_DATA,
    }
}

fn scale_long_side(image: DynamicImage) -> DynamicImage {
    let (width, height) = image.dimensions();
    if width <= MAX_IMAGE_EDGE && height <= MAX_IMAGE_EDGE {
        return image;
    }
    let scaled = image.resize(MAX_IMAGE_EDGE, MAX_IMAGE_EDGE, FilterType::Triangle);
    let (scaled_width, scaled_height) = scaled.dimensions();
    if scaled_width <= MAX_IMAGE_EDGE
        && scaled_height <= MAX_IMAGE_EDGE
        && scaled_width <= width
        && scaled_height <= height
    {
        return scaled;
    }
    let long_side = width.max(height);
    image.resize_exact(
        proportional_edge(width, long_side),
        proportional_edge(height, long_side),
        FilterType::Triangle,
    )
}

fn proportional_edge(side: u32, long_side: u32) -> u32 {
    let scaled = u64::from(side) * u64::from(MAX_IMAGE_EDGE) / u64::from(long_side);
    u32::try_from(scaled.max(1))
        .unwrap_or(MAX_IMAGE_EDGE)
        .min(MAX_IMAGE_EDGE)
}

fn encode_png(image: &DynamicImage) -> Result<Vec<u8>, &'static str> {
    let mut bytes = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
        .map_err(|_| INVALID_IMAGE_DATA)?;
    Ok(bytes)
}

fn encode_jpeg(image: &DynamicImage) -> Result<Vec<u8>, &'static str> {
    let rgb = composite_on_white(image);
    let mut bytes = Vec::new();
    JpegEncoder::new_with_quality(&mut bytes, 85)
        .encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            ExtendedColorType::Rgb8,
        )
        .map_err(|_| INVALID_IMAGE_DATA)?;
    Ok(bytes)
}

fn composite_on_white(image: &DynamicImage) -> image::RgbImage {
    let (width, height) = image.dimensions();
    let mut canvas = RgbaImage::from_pixel(width, height, Rgba([255, 255, 255, 255]));
    image::imageops::overlay(&mut canvas, &image.to_rgba8(), 0, 0);
    DynamicImage::ImageRgba8(canvas).into_rgb8()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_encoded_image_keeps_the_original_png() {
        let png = [
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 2, 0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 224, 81,
            178, 0, 0, 0, 164, 0, 103, 152, 208, 224, 152, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96,
            130,
        ];
        let accepted = accept_encoded_image(&png).expect("png header");
        assert_eq!(accepted.bytes, png);
        assert_eq!(accepted.mime, "image/png");
        assert_eq!((accepted.width, accepted.height), (1, 1));
    }

    #[test]
    fn legacy_string_and_objects_round_trip() {
        let legacy: ImageRef = serde_json::from_str(r#""https://x/i.png""#).unwrap();
        assert_eq!(legacy, ImageRef::remote("https://x/i.png").unwrap());
        let data: ImageRef = serde_json::from_str(r#""data:image/png;base64,aaaa""#).unwrap();
        assert!(matches!(data, ImageRef::Url { url } if url.starts_with("data:")));
        let path: ImageRef =
            serde_json::from_str(r#"{"kind":"path","path":"/tmp/a.png"}"#).unwrap();
        assert_eq!(path, ImageRef::path("/tmp/a.png"));
        let line = serde_json::to_string(&path).unwrap();
        assert_eq!(line, r#"{"kind":"path","path":"/tmp/a.png"}"#);
        assert!(ImageRef::remote("file:///tmp/a.png").is_err());
        assert!(serde_json::from_str::<ImageRef>(r#"{"kind":"nope","path":"x"}"#).is_err());
        assert!(serde_json::from_str::<ImageRef>(r#"{"kind":"url"}"#).is_err());
    }

    #[test]
    fn image_projection_preserves_file_mention_boundaries() {
        let label = "[Image #1]";
        for (left, right, expected) in [
            (
                "@",
                r#""docs/design notes.md""#,
                "@\n\"docs/design notes.md\"",
            ),
            (
                r#"Read @"docs/design"#,
                " notes.md\"",
                "Read @\"docs/design\n notes.md\"",
            ),
            (
                "Read @docs/design ",
                "notes.md",
                "Read @docs/design \nnotes.md",
            ),
            (
                r#"@"docs/design notes.md""#,
                ":L3",
                "@\"docs/design notes.md\"\n:L3",
            ),
            (
                "Review",
                r#"@"docs/design notes.md""#,
                "Review\n@\"docs/design notes.md\"",
            ),
            (
                "Review ",
                r#"@"docs/design notes.md""#,
                "Review @\"docs/design notes.md\"",
            ),
            (
                r#"Review @"notes.md" "#,
                "again",
                "Review @\"notes.md\" again",
            ),
            (
                "Literal [Image #1] and ",
                " more",
                "Literal [Image #1] and  more",
            ),
            ("", " look", " look"),
            ("", "", ""),
        ] {
            let input = format!("{left}{label}{right}");
            let span = ImageSpan {
                id: "1".into(),
                start: left.len(),
                end: left.len() + label.len(),
                placeholder: label.into(),
                image: ImageRef::path("/tmp/a.png"),
            };
            assert_eq!(
                text_without_image_spans(&input, &[span]),
                expected,
                "{input}"
            );
        }
    }

    #[test]
    fn span_check_rejects_overlap_and_hand_typed_lookalikes() {
        let text = "[Image: a.png] [Image: a.png]";
        let image = ImageRef::path("/tmp/a.png");
        let span = ImageSpan {
            id: "1".into(),
            start: 0,
            end: "[Image: a.png]".len(),
            placeholder: "[Image: a.png]".into(),
            image: image.clone(),
        };
        assert!(validate_image_spans(text, std::slice::from_ref(&span)).is_ok());
        let mut overlap = span.clone();
        overlap.id = "2".into();
        overlap.start = 1;
        assert_eq!(
            validate_image_spans(text, &[span.clone(), overlap]).unwrap_err(),
            "image attachment state invalid"
        );
        let mut drifted = span.clone();
        drifted.placeholder = "[Image: other]".into();
        assert!(validate_image_spans(text, &[drifted]).is_err());
    }

    #[test]
    fn empty_fields_bounds_and_shift_overflow() {
        assert!(serde_json::from_str::<ImageRef>(r#"{"kind":"path","path":""}"#).is_err());
        assert!(serde_json::from_str::<ImageRef>(r#"{"kind":"url","url":""}"#).is_err());
        assert!(serde_json::from_str::<ImageRef>(r#"{"kind":"path"}"#).is_err());
        assert!(serde_json::from_str::<ImageRef>(r#"{"kind":"url","path":"x"}"#).is_err());
        let url: ImageRef =
            serde_json::from_str(r#"{"kind":"url","url":"https://x/i.png"}"#).unwrap();
        assert_eq!(
            serde_json::to_string(&url).unwrap(),
            r#"{"kind":"url","url":"https://x/i.png"}"#
        );
        assert_eq!(
            ImageRef::remote("not-a-url").unwrap_err(),
            "unsupported image URL"
        );
        assert!(ImageRef::remote("https://x").is_ok());
        assert!(ImageRef::remote("http://x").is_ok());

        let text = "[Image: a.png] [Image: b.png]";
        let image = ImageRef::path("/tmp/a.png");
        let first_end = "[Image: a.png]".len();
        let second_start = "[Image: a.png] ".len();
        let first = ImageSpan {
            id: "1".into(),
            start: 0,
            end: first_end,
            placeholder: "[Image: a.png]".into(),
            image: image.clone(),
        };
        let second = ImageSpan {
            id: "2".into(),
            start: second_start,
            end: second_start + "[Image: b.png]".len(),
            placeholder: "[Image: b.png]".into(),
            image,
        };
        assert!(validate_image_spans(text, &[first.clone(), second.clone()]).is_ok());
        assert!(validate_image_spans(text, &[second.clone(), first.clone()]).is_err());
        let mut duplicate = second.clone();
        duplicate.id = "1".into();
        assert!(validate_image_spans(text, &[first.clone(), duplicate]).is_err());
        let mut inverted = first.clone();
        inverted.start = 2;
        inverted.end = 1;
        assert!(validate_image_spans(text, &[inverted]).is_err());
        let unicode = "é[Image: a.png]";
        let mut split = first.clone();
        split.start = 1;
        split.end = 1 + first_end;
        assert!(validate_image_spans(unicode, &[split]).is_err());

        let mut spans = vec![first];
        try_shift_image_spans(&mut spans, 3).unwrap();
        assert_eq!(spans[0].start, 3);
        assert_eq!(spans[0].end, 3 + first_end);
        assert_eq!(
            try_shift_image_spans(&mut spans, usize::MAX).unwrap_err(),
            "image attachment state invalid"
        );
        assert_eq!(spans[0].start, 3);
        shift_image_spans(&mut spans, 1);
        assert_eq!(spans[0].start, 4);
    }

    #[test]
    fn tiny_png_passes_through_and_wide_png_shrinks() {
        let png = tiny_png();
        let fitted = fit_image(&png).unwrap();
        assert_eq!(fitted.mime, "image/png");
        assert_eq!(fitted.bytes, png);
        let wide = solid_png(3000, 10);
        let shrunk = fit_image(&wide).unwrap();
        assert!(shrunk.width <= 2048 && shrunk.height <= 2048);
        assert!(shrunk.width < 3000);
        assert!(shrunk.bytes.len() <= 5 * 1024 * 1024);

        let jpeg = encode_rgb(1, 1, image::ImageFormat::Jpeg);
        let fitted_jpeg = fit_image(&jpeg).unwrap();
        assert_eq!(fitted_jpeg.mime, "image/jpeg");
        assert_eq!(fitted_jpeg.bytes, jpeg);
        assert_eq!((fitted_jpeg.width, fitted_jpeg.height), (1, 1));

        let webp = encode_rgb(1, 1, image::ImageFormat::WebP);
        let fitted_webp = fit_image(&webp).unwrap();
        assert_eq!(fitted_webp.mime, "image/webp");
        assert_eq!(fitted_webp.bytes, webp);
        assert_eq!((fitted_webp.width, fitted_webp.height), (1, 1));

        let gif = encode_rgb(1, 1, image::ImageFormat::Gif);
        let fitted_gif = fit_image(&gif).unwrap();
        assert_ne!(fitted_gif.bytes, gif);
        assert_eq!(fitted_gif.mime, "image/png");
        assert_eq!((fitted_gif.width, fitted_gif.height), (1, 1));
        assert!(fitted_gif.bytes.starts_with(&[0x89, b'P', b'N', b'G']));

        assert_eq!(extension_for_mime("image/png"), Some(".png"));
        assert_eq!(extension_for_mime("image/jpeg"), Some(".jpg"));
        assert_eq!(extension_for_mime("image/webp"), Some(".webp"));
        assert_eq!(extension_for_mime("image/gif"), None);
        assert_eq!(extension_for_mime("text/plain"), None);

        assert_eq!(
            (fitted.decoded_width, fitted.decoded_height),
            (fitted.width, fitted.height)
        );
        assert_eq!((shrunk.decoded_width, shrunk.decoded_height), (3000, 10));
        assert_eq!(
            (fitted_jpeg.decoded_width, fitted_jpeg.decoded_height),
            (fitted_jpeg.width, fitted_jpeg.height)
        );

        let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
        assert_eq!(
            decode_data_url(&format!("data:image/png;base64,{encoded}")).unwrap(),
            png
        );
        for (prefix, bytes) in [
            ("data:image/jpeg;base64,", jpeg.as_slice()),
            ("data:image/gif;base64,", gif.as_slice()),
            ("data:image/webp;base64,", webp.as_slice()),
        ] {
            let payload = base64::engine::general_purpose::STANDARD.encode(bytes);
            assert_eq!(
                decode_data_url(&format!("{prefix}{payload}")).unwrap(),
                bytes
            );
        }
    }

    #[test]
    fn fit_rejects_bad_and_huge_inputs() {
        assert_eq!(
            fit_image(b"not an image").unwrap_err(),
            "unsupported image format"
        );
        assert_eq!(
            fit_image(&vec![0; 32 * 1024 * 1024 + 1]).unwrap_err(),
            "image is too large"
        );
        assert_eq!(
            fit_image(&truncated_png_header()).unwrap_err(),
            "invalid image data"
        );
        let over_pixel_cap = png_header_over_pixel_cap();
        assert!(over_pixel_cap.len() < 1024);
        assert!(u64::from(8192u32) * u64::from(8192u32) > 48 * 1024 * 1024u64);
        assert_eq!(
            fit_image(&over_pixel_cap).unwrap_err(),
            "image is too large"
        );

        assert_eq!(
            decode_data_url("https://example.com/a.png").unwrap_err(),
            "unsupported image URL"
        );
        assert_eq!(
            decode_data_url("data:image/bmp;base64,YQ==").unwrap_err(),
            "unsupported image URL"
        );
        assert_eq!(
            decode_data_url("data:image/jpg;base64,YQ==").unwrap_err(),
            "unsupported image URL"
        );
        assert_eq!(
            decode_data_url("data:image/png;charset=utf-8;base64,YQ==").unwrap_err(),
            "unsupported image URL"
        );
        assert_eq!(
            decode_data_url("data:image/png;base64,@@@@").unwrap_err(),
            "invalid image data"
        );

        let too_large = base64_payload_for_decoded_len(32 * 1024 * 1024 + 1);
        assert_eq!(
            decode_data_url(&format!("data:image/png;base64,{too_large}")).unwrap_err(),
            "image is too large"
        );
        let at_limit = base64_payload_for_decoded_len(32 * 1024 * 1024);
        assert_eq!(
            decode_data_url(&format!("data:image/png;base64,{at_limit}"))
                .unwrap()
                .len(),
            32 * 1024 * 1024
        );
    }

    #[test]
    fn decoder_reserves_budget_before_reading_pixels() {
        let mut encoded = tiny_png();
        // Keep IHDR and dimensions valid, but make the compressed pixel payload invalid.
        encoded[45] ^= 0xff;
        assert!(accept_encoded_image(&encoded).is_ok());
        crate::enter_encode_budget(Some(crate::ContentBudget::new(10, 0)));
        let result = fit_image(&encoded);
        let _ = crate::take_encode_charges();
        assert_eq!(result.unwrap_err(), "content budget exceeded");
    }

    fn tiny_png() -> Vec<u8> {
        solid_png(1, 1)
    }

    fn solid_png(width: u32, height: u32) -> Vec<u8> {
        encode_rgb(width, height, image::ImageFormat::Png)
    }

    fn encode_rgb(width: u32, height: u32, format: image::ImageFormat) -> Vec<u8> {
        let image = image::RgbImage::from_pixel(width, height, image::Rgb([12, 34, 56]));
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgb8(image)
            .write_to(&mut std::io::Cursor::new(&mut bytes), format)
            .expect("encode test image");
        bytes
    }

    fn truncated_png_header() -> Vec<u8> {
        vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
    }

    /// IHDR for 8192×8192 (above the pixel cap) plus the start of an empty IDAT.
    /// One decoded row is a few kilobytes, so rejecting this does not allocate the bitmap.
    fn png_header_over_pixel_cap() -> Vec<u8> {
        let width: u32 = 8192;
        let height: u32 = 8192;
        let mut ihdr_data = Vec::with_capacity(13);
        ihdr_data.extend(width.to_be_bytes());
        ihdr_data.extend(height.to_be_bytes());
        ihdr_data.extend([8, 2, 0, 0, 0]);
        let mut crc_input = b"IHDR".to_vec();
        crc_input.extend(&ihdr_data);
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        bytes.extend(13u32.to_be_bytes());
        bytes.extend(b"IHDR");
        bytes.extend(&ihdr_data);
        bytes.extend(png_crc32(&crc_input).to_be_bytes());
        bytes.extend(0u32.to_be_bytes());
        bytes.extend(b"IDAT");
        bytes
    }

    fn png_crc32(data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = 0u32.wrapping_sub(crc & 1);
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }

    fn base64_payload_for_decoded_len(decoded_len: usize) -> String {
        let padding = (3 - (decoded_len % 3)) % 3;
        let groups = (decoded_len + padding) / 3;
        let mut payload = "A".repeat(groups * 4);
        if padding > 0 {
            let start = payload.len() - padding;
            payload.replace_range(start.., &"=".repeat(padding));
        }
        payload
    }
}
