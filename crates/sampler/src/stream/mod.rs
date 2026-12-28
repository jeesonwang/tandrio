pub mod chat_completions;
pub mod messages;
pub mod responses;

use std::time::Instant;

use protocol::{
    pack_responses_tool_id, ApiBackend, ConversationItem, TokenUsage, ToolCall, UsageCompleteness,
};

pub const MAX_SSE_EVENT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSseEvent {
    pub event: String,
    pub raw_data: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseParseError {
    InvalidUtf8,
    EventTooLarge { bytes: usize, limit: usize },
}

impl std::fmt::Display for SseParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidUtf8 => f.write_str("SSE event contains invalid UTF-8"),
            Self::EventTooLarge { bytes, limit } => {
                write!(f, "SSE event too large: {bytes} bytes exceeds {limit}")
            }
        }
    }
}

impl std::error::Error for SseParseError {}

pub enum StreamKind {
    ChatCompletions,
    Responses,
    Messages,
}

impl StreamKind {
    pub fn from_backend(backend: ApiBackend) -> Self {
        match backend {
            ApiBackend::ChatCompletions => Self::ChatCompletions,
            ApiBackend::Responses => Self::Responses,
            ApiBackend::Messages => Self::Messages,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delta {
    Text(String),
    ThinkingStarted,
    Thinking(String),
    ThinkingFinished {
        duration_ms: Option<u64>,
    },
    Tool {
        index: u32,
        id: Option<String>,
        name: Option<String>,
        arguments_delta: Option<String>,
    },
    ToolDone {
        index: u32,
        call: ToolCall,
    },
}

/// In-band stream failure captured before the terminal `[DONE]` or stop event.
/// `fatal` policy stops never retry. Payload errors stay retryable until
/// overflow classification and the already-produced-output guard.
#[derive(Clone, PartialEq, Eq)]
pub struct StreamFault {
    pub body: String,
    pub fatal: bool,
}

impl std::fmt::Debug for StreamFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamFault")
            .field("body", &"<redacted>")
            .field("fatal", &self.fatal)
            .finish()
    }
}

/// Prefer a nested provider `error` object so normalization sees its code and
/// message. `response.failed` nests that object under `response`.
pub(crate) fn error_payload_body(data: &serde_json::Value) -> String {
    match data
        .get("error")
        .or_else(|| data.pointer("/response/error"))
    {
        Some(value) => value.to_string(),
        None => data.to_string(),
    }
}

pub(crate) fn remember_fault(slot: &mut Option<StreamFault>, body: String, fatal: bool) {
    if slot.is_none() {
        *slot = Some(StreamFault { body, fatal });
    }
}

pub struct AccumTool {
    pub id: String,
    pub name: String,
    pub arguments: String,
    /// Responses item id (`fc_…`). Packed into [`ToolCall::id`] only for that prefix.
    pub provider_item_id: Option<String>,
}

impl AccumTool {
    pub fn to_tool_call(&self) -> ToolCall {
        ToolCall {
            id: pack_responses_tool_id(&self.id, self.provider_item_id.as_deref()),
            name: self.name.clone(),
            arguments: self.arguments.clone(),
        }
    }

    pub fn into_tool_call(self) -> ToolCall {
        ToolCall {
            id: pack_responses_tool_id(&self.id, self.provider_item_id.as_deref()),
            name: self.name,
            arguments: self.arguments,
        }
    }
}

pub(crate) fn token_usage_from_fields(
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    total_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
) -> Option<TokenUsage> {
    token_usage_from_observed(
        input_tokens,
        output_tokens,
        total_tokens,
        cached_input_tokens,
        cache_creation_input_tokens,
        reasoning_tokens,
        input_tokens.is_some(),
        output_tokens.is_some(),
        true,
    )
}

/// Completeness follows observed required keys, not synthesized compact totals.
/// `allow_total_complete` is for Responses/CC (`total_tokens > 0` may stand in).
#[allow(clippy::too_many_arguments)]
pub(crate) fn token_usage_from_observed(
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    total_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
    input_observed: bool,
    output_observed: bool,
    allow_total_complete: bool,
) -> Option<TokenUsage> {
    if input_tokens.is_none()
        && output_tokens.is_none()
        && total_tokens.is_none()
        && cached_input_tokens.is_none()
        && cache_creation_input_tokens.is_none()
        && reasoning_tokens.is_none()
    {
        return None;
    }
    // Cache creation is already part of input and does not establish completeness.
    let appeared = [
        input_tokens,
        output_tokens,
        total_tokens,
        cached_input_tokens,
        reasoning_tokens,
    ];
    let all_zero = appeared.into_iter().flatten().all(|value| value == 0);
    let complete = (input_observed && output_observed)
        || (allow_total_complete && total_tokens.is_some_and(|t| t > 0));
    let completeness = if all_zero {
        UsageCompleteness::Missing
    } else if complete {
        UsageCompleteness::Complete
    } else {
        UsageCompleteness::Partial
    };
    Some(TokenUsage {
        input_tokens_synthesized: input_tokens.is_some() && !input_observed,
        input_tokens,
        output_tokens,
        total_tokens,
        cached_input_tokens,
        cache_creation_input_tokens,
        reasoning_tokens,
        completeness,
    })
}

pub(crate) fn opt_u64(value: &serde_json::Value, key: &str) -> Option<u64> {
    value.get(key).and_then(|value| value.as_u64())
}

pub(crate) fn pointer_u64(value: &serde_json::Value, pointer: &str) -> Option<u64> {
    value.pointer(pointer).and_then(|value| value.as_u64())
}

pub(crate) fn flush_assistant(
    items: &mut Vec<ConversationItem>,
    text: &mut String,
    tools: &mut Vec<ToolCall>,
) {
    if !text.is_empty() || !tools.is_empty() {
        items.push(ConversationItem::assistant(
            std::mem::take(text),
            std::mem::take(tools),
        ));
    }
}

#[derive(Default)]
pub struct SseParser {
    strict_utf8: bool,
    buf: Vec<u8>,
    event: String,
    data: String,
}

impl SseParser {
    pub(crate) fn with_strict_utf8(strict_utf8: bool) -> Self {
        Self {
            strict_utf8,
            ..Self::default()
        }
    }

    fn decode_line_bytes<'a>(
        strict_utf8: bool,
        bytes: &'a [u8],
    ) -> Result<std::borrow::Cow<'a, str>, SseParseError> {
        if !strict_utf8 {
            return Ok(String::from_utf8_lossy(bytes));
        }
        std::str::from_utf8(bytes)
            .map(std::borrow::Cow::Borrowed)
            .map_err(|_| SseParseError::InvalidUtf8)
    }

    fn decode_line<'a>(
        &mut self,
        bytes: &'a [u8],
    ) -> Result<std::borrow::Cow<'a, str>, SseParseError> {
        Self::decode_line_bytes(self.strict_utf8, bytes).inspect_err(|_| self.reset())
    }

    pub(crate) fn buffered_bytes(&self) -> usize {
        self.buf
            .len()
            .saturating_add(self.event.len())
            .saturating_add(self.data.len())
    }

    fn reset(&mut self) {
        self.buf.clear();
        self.event.clear();
        self.data.clear();
    }

    fn too_large(bytes: usize) -> SseParseError {
        SseParseError::EventTooLarge {
            bytes,
            limit: MAX_SSE_EVENT_BYTES,
        }
    }

    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<ParsedSseEvent>, SseParseError> {
        if self.buf.len().saturating_add(bytes.len()) > MAX_SSE_EVENT_BYTES
            && !self.buf.contains(&b'\n')
            && !bytes.contains(&b'\n')
        {
            let n = self.buf.len().saturating_add(bytes.len());
            self.reset();
            return Err(Self::too_large(n));
        }
        self.buf.extend_from_slice(bytes);
        if self.buf.len() > MAX_SSE_EVENT_BYTES && !self.buf.contains(&b'\n') {
            let n = self.buf.len();
            self.reset();
            return Err(Self::too_large(n));
        }
        let mut out = Vec::new();
        let buf = std::mem::take(&mut self.buf);
        let mut offset = 0usize;
        while let Some(rel_pos) = buf[offset..].iter().position(|&b| b == b'\n') {
            let line_len = rel_pos + 1;
            if line_len > MAX_SSE_EVENT_BYTES {
                self.reset();
                return Err(Self::too_large(line_len));
            }
            let mut slice = &buf[offset..offset + rel_pos];
            if slice.last() == Some(&b'\r') {
                slice = &slice[..slice.len() - 1];
            }
            offset += line_len;
            let line = match Self::decode_line_bytes(self.strict_utf8, slice) {
                Ok(line) => line,
                Err(err) => {
                    self.reset();
                    return Err(err);
                }
            };
            if let Some(ev) = self.push_line(&line)? {
                out.push(ev);
            }
        }
        let remaining = &buf[offset..];
        if remaining.len() > MAX_SSE_EVENT_BYTES {
            let n = remaining.len();
            self.reset();
            return Err(Self::too_large(n));
        }
        if !remaining.is_empty() {
            self.buf.extend_from_slice(remaining);
        }
        Ok(out)
    }

    pub fn finish(&mut self) -> Result<Option<ParsedSseEvent>, SseParseError> {
        if !self.buf.is_empty() {
            if self.buf.len() > MAX_SSE_EVENT_BYTES {
                let n = self.buf.len();
                self.reset();
                return Err(Self::too_large(n));
            }
            let leftover = std::mem::take(&mut self.buf);
            let line = self.decode_line(&leftover)?;
            let line = line.trim_end_matches(['\r', '\n']);
            if let Some(ev) = self.push_line(line)? {
                return Ok(Some(ev));
            }
        }
        Ok(self.flush())
    }

    fn push_line(&mut self, line: &str) -> Result<Option<ParsedSseEvent>, SseParseError> {
        if line.is_empty() {
            return Ok(self.flush());
        }
        if line.starts_with(':') {
            return Ok(None);
        }
        if let Some(rest) = line.strip_prefix("event:") {
            self.event = strip_one_space(rest).to_string();
        } else if let Some(rest) = line.strip_prefix("data:") {
            let rest = strip_one_space(rest);
            let extra = usize::from(!self.data.is_empty());
            let next_len = self
                .data
                .len()
                .saturating_add(extra)
                .saturating_add(rest.len());
            if next_len > MAX_SSE_EVENT_BYTES {
                self.reset();
                return Err(Self::too_large(next_len));
            }
            if !self.data.is_empty() {
                self.data.push('\n');
            }
            self.data.push_str(rest);
        }
        Ok(None)
    }

    fn flush(&mut self) -> Option<ParsedSseEvent> {
        if self.event.is_empty() && self.data.is_empty() {
            return None;
        }
        let event = if self.event.is_empty() {
            "message".to_string()
        } else {
            std::mem::take(&mut self.event)
        };
        let raw_data = std::mem::take(&mut self.data);
        Some(ParsedSseEvent { event, raw_data })
    }
}

fn strip_one_space(s: &str) -> &str {
    s.strip_prefix(' ').unwrap_or(s)
}

/// One reasoning segment's wall clock. Starts on block start when available,
/// or on the first observed thinking delta, and freezes when the reasoning
/// block completes, visible text starts, tool calling starts, or the response
/// is assembled.
#[derive(Debug, Default, Clone)]
pub(crate) struct ReasoningClock {
    segments: Vec<ReasoningSegment>,
}

#[derive(Debug, Clone)]
struct ReasoningSegment {
    key: u64,
    start: Instant,
    end: Option<Instant>,
    observed: bool,
}

impl ReasoningClock {
    /// Open an unstreamed reasoning segment at `now` without overwriting an
    /// existing start time. Remains hidden from `duration_ms` until observed.
    pub(crate) fn start_pending(&mut self, key: u64, now: Instant) {
        if self.segments.iter().any(|segment| segment.key == key) {
            return;
        }
        self.segments.push(ReasoningSegment {
            key,
            start: now,
            end: None,
            observed: false,
        });
    }

    pub(crate) fn observe_thinking(&mut self, key: u64, now: Instant) {
        if let Some(segment) = self.segments.iter_mut().find(|segment| segment.key == key) {
            segment.observed = true;
            return;
        }
        self.segments.push(ReasoningSegment {
            key,
            start: now,
            end: None,
            observed: true,
        });
    }

    /// Observe a reasoning segment anchored at an explicit earlier boundary
    /// (for example, `redacted_thinking` delivered whole on block start).
    pub(crate) fn observe_thinking_at(&mut self, key: u64, start: Instant) {
        self.observe_thinking(key, start);
    }

    /// Freeze an observed open segment at `now` and return its duration.
    pub(crate) fn finish_segment(&mut self, key: u64, now: Instant) -> Option<u64> {
        let segment = self
            .segments
            .iter_mut()
            .find(|segment| segment.key == key)?;
        if segment.observed && segment.end.is_none() {
            segment.end = Some(now);
            Some(millis_between(segment.start, now))
        } else {
            None
        }
    }

    /// Close a segment if still open. Returns `Some(Some(ms))` if observed,
    /// `Some(None)` if pending and never observed, or `None` if already closed
    /// or unknown.
    pub(crate) fn finish_or_cancel_segment(
        &mut self,
        key: u64,
        now: Instant,
    ) -> Option<Option<u64>> {
        let segment = self
            .segments
            .iter_mut()
            .find(|segment| segment.key == key)?;
        if segment.end.is_some() {
            return None;
        }
        segment.end = Some(now);
        if segment.observed {
            Some(Some(millis_between(segment.start, now)))
        } else {
            Some(None)
        }
    }

    /// Freeze observed segments that are still open. A later call is a no-op.
    pub(crate) fn observe_text(&mut self, now: Instant) -> Option<u64> {
        let mut frozen = None;
        for segment in &mut self.segments {
            if segment.observed && segment.end.is_none() {
                segment.end = Some(now);
                frozen = Some(millis_between(segment.start, now));
            }
        }
        frozen
    }

    pub(crate) fn finish(&mut self, now: Instant) {
        let _ = self.observe_text(now);
    }

    pub(crate) fn duration_ms(&self, key: u64) -> Option<u64> {
        let segment = self.segments.iter().find(|segment| segment.key == key)?;
        if !segment.observed {
            return None;
        }
        let end = segment.end.unwrap_or(segment.start);
        Some(millis_between(segment.start, end))
    }

    pub(crate) fn durations_ms(&self) -> Vec<u64> {
        self.segments
            .iter()
            .filter(|segment| segment.observed)
            .filter_map(|segment| self.duration_ms(segment.key))
            .collect()
    }
}

fn millis_between(start: Instant, end: Instant) -> u64 {
    u64::try_from(end.saturating_duration_since(start).as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    const SENTINEL: &str = "SSE-PAYLOAD-SENTINEL-DO-NOT-ECHO";

    #[test]
    fn unterminated_buffer_over_limit_returns_typed_error_without_payload() {
        let mut parser = SseParser::default();
        let mut bytes = vec![b'x'; MAX_SSE_EVENT_BYTES + 1];
        bytes[0..SENTINEL.len()].copy_from_slice(SENTINEL.as_bytes());
        let err = parser.push(&bytes).expect_err("16 MiB+1 with no newline");
        assert!(matches!(
            err,
            SseParseError::EventTooLarge {
                bytes,
                limit: MAX_SSE_EVENT_BYTES
            } if bytes > MAX_SSE_EVENT_BYTES
        ));
        let rendered = format!("{err} {err:?}");
        assert!(!rendered.contains(SENTINEL), "{rendered}");
        let events = parser
            .push(b"event: message\ndata: {\"ok\":true}\n\n")
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].raw_data, r#"{"ok":true}"#);
    }

    #[test]
    fn token_usage_requires_observed_input_and_output_for_complete() {
        let missing_input =
            token_usage_from_fields(None, Some(2), None, Some(5), None, None).unwrap();
        assert_eq!(missing_input.completeness, UsageCompleteness::Partial);
        assert_eq!(missing_input.authoritative_context_total(), None);

        let all_zero =
            token_usage_from_fields(Some(0), Some(0), Some(0), Some(0), None, None).unwrap();
        assert_eq!(all_zero.completeness, UsageCompleteness::Missing);
        assert_eq!(all_zero.authoritative_context_total(), None);

        let zero_is_present =
            token_usage_from_fields(Some(0), Some(2), None, None, None, None).unwrap();
        assert_eq!(zero_is_present.completeness, UsageCompleteness::Complete);
        assert_eq!(zero_is_present.authoritative_context_total(), Some(2));

        let synthesized = token_usage_from_observed(
            Some(7),
            Some(2),
            None,
            Some(5),
            None,
            None,
            false,
            true,
            false,
        )
        .unwrap();
        assert!(synthesized.input_tokens_synthesized);
        assert!(!zero_is_present.input_tokens_synthesized);
        assert_eq!(synthesized.input_tokens, Some(7));
        assert_eq!(synthesized.completeness, UsageCompleteness::Partial);
        assert_eq!(synthesized.authoritative_context_total(), None);
    }

    #[test]
    fn oversized_data_event_returns_typed_error_without_payload() {
        let mut parser = SseParser::default();
        let mut event = b"data: ".to_vec();
        event.extend(std::iter::repeat_n(b'a', MAX_SSE_EVENT_BYTES + 1));
        event.extend_from_slice(SENTINEL.as_bytes());
        event.extend_from_slice(b"\n\n");
        let err = parser.push(&event).expect_err("oversized data event");
        assert!(matches!(err, SseParseError::EventTooLarge { .. }));
        let rendered = format!("{err} {err:?}");
        assert!(!rendered.contains(SENTINEL), "{rendered}");
        assert!(!rendered.contains("aaa"), "{rendered}");
    }

    #[test]
    fn reasoning_clock_text_freezes_and_finish_covers_tool_only_segments() {
        let start = Instant::now();
        let mut clock = ReasoningClock::default();
        clock.observe_thinking(0, start);
        clock.observe_text(start + Duration::from_millis(3200));
        clock.finish(start + Duration::from_millis(9000));
        assert_eq!(clock.duration_ms(0), Some(3200));

        let mut tools = ReasoningClock::default();
        tools.observe_thinking(1, start);
        tools.finish(start + Duration::from_millis(400));
        assert_eq!(tools.duration_ms(1), Some(400));
        assert_eq!(tools.duration_ms(2), None);

        let mut split = ReasoningClock::default();
        split.observe_thinking(0, start);
        split.observe_text(start + Duration::from_millis(100));
        split.observe_thinking(1, start + Duration::from_millis(500));
        split.finish(start + Duration::from_millis(800));
        assert_eq!(split.duration_ms(0), Some(100));
        assert_eq!(split.duration_ms(1), Some(300));
        assert_eq!(split.durations_ms(), vec![100, 300]);
    }

    #[test]
    fn reasoning_clock_pending_start_preserves_silent_time_and_cancels_when_unobserved() {
        let start = Instant::now();
        let mut clock = ReasoningClock::default();
        clock.start_pending(0, start);
        assert_eq!(clock.duration_ms(0), None);
        assert_eq!(
            clock.observe_text(start + Duration::from_millis(5000)),
            None
        );
        clock.observe_thinking(0, start + Duration::from_millis(8000));
        assert_eq!(
            clock.finish_or_cancel_segment(0, start + Duration::from_millis(8200)),
            Some(Some(8200))
        );
        assert_eq!(
            clock.finish_or_cancel_segment(0, start + Duration::from_millis(9000)),
            None
        );
        assert_eq!(clock.duration_ms(0), Some(8200));

        let mut unstreamed = ReasoningClock::default();
        unstreamed.start_pending(1, start);
        assert_eq!(
            unstreamed.finish_or_cancel_segment(1, start + Duration::from_millis(2000)),
            Some(None)
        );
        assert_eq!(unstreamed.duration_ms(1), None);
        assert!(unstreamed.durations_ms().is_empty());
    }
}
