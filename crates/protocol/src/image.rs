use serde::de::Error;
use serde::{Deserialize, Deserializer, Serialize};

const IMAGE_ATTACHMENT_INVALID: &str = "image attachment state invalid";
const UNSUPPORTED_IMAGE_URL: &str = "unsupported image URL";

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

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(validate_image_spans(text, &[span.clone()]).is_ok());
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
}
