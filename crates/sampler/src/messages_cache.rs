//! Compatibility limits confirmed by a completed Messages stream.
use serde_json::Value;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

#[derive(Clone, Default)]
pub(crate) struct CacheLimit(Arc<AtomicU8>);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub(crate) enum MessagesCacheFormat {
    Full,
    Basic,
    Disabled,
}

impl CacheLimit {
    pub(crate) fn format(&self) -> MessagesCacheFormat {
        match self.0.load(Ordering::Relaxed) {
            0 => MessagesCacheFormat::Full,
            1 => MessagesCacheFormat::Basic,
            _ => MessagesCacheFormat::Disabled,
        }
    }

    pub(crate) fn confirm(&self, format: MessagesCacheFormat) {
        self.0.fetch_max(format as u8, Ordering::Relaxed);
    }
}

impl MessagesCacheFormat {
    /// Apply this request's limit and report the format actually being sent.
    pub(crate) fn apply(self, body: &mut Value) -> Self {
        let mut sent = Self::Disabled;
        let mut visit = |block: &mut Value| {
            let Some(block) = block.as_object_mut() else {
                return;
            };
            let Some(marker) = block
                .get_mut("cache_control")
                .and_then(Value::as_object_mut)
            else {
                return;
            };
            match self {
                Self::Disabled => {
                    block.remove("cache_control");
                }
                Self::Basic => {
                    marker.remove("scope");
                    marker.remove("ttl");
                    sent = Self::Basic;
                }
                Self::Full => {
                    let extended = marker.contains_key("ttl") || marker.contains_key("scope");
                    sent = sent.min(if extended { Self::Full } else { Self::Basic });
                }
            }
        };
        // Only inspect encoder-owned block metadata. In particular, tool schemas,
        // tool inputs and nested result content are arbitrary caller-owned data.
        for field in ["tools", "system"] {
            if let Some(blocks) = body.get_mut(field).and_then(Value::as_array_mut) {
                blocks.iter_mut().for_each(&mut visit);
            }
        }
        if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
            for message in messages {
                if let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) {
                    blocks.iter_mut().for_each(&mut visit);
                }
            }
        }
        sent
    }
}

pub(crate) fn next_cache_format(
    sent: MessagesCacheFormat,
    status: u16,
    error_body: &str,
) -> Option<MessagesCacheFormat> {
    use MessagesCacheFormat::*;
    if status != 400 || sent == Disabled {
        return None;
    }
    let lower = error_body.to_ascii_lowercase();
    if lower.contains("cache_control")
        && [
            "unsupported",
            "not supported",
            "not_supported",
            "not allowed",
            "extra_forbidden",
            "unknown",
            "unrecognized",
            "invalid",
            "unexpected",
            "disallowed",
        ]
        .iter()
        .any(|word| lower.contains(word))
    {
        Some(if sent == Full { Basic } else { Disabled })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use MessagesCacheFormat::*;

    #[test]
    fn pc_fallback_late_basic_cannot_relax_disabled() {
        let limit = CacheLimit::default();
        let late = limit.clone();
        let both_started = std::sync::Barrier::new(2);
        let disabled_confirmed = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let initial = late.format();
                both_started.wait();
                disabled_confirmed.wait();
                late.confirm(Basic);
                assert_eq!(initial, Full);
            });
            both_started.wait();
            limit.confirm(Disabled);
            disabled_confirmed.wait();
        });
        assert_eq!(limit.format(), Disabled);
    }
}
