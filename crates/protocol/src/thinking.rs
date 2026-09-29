use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ThinkingLevel {
    pub const ORDER: [ThinkingLevel; 7] = [
        Self::Off,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Xhigh,
        Self::Max,
    ];

    /// ASCII case-insensitive. Any other spelling, including `x-high`, is `None`.
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ORDER
            .into_iter()
            .find(|level| level.as_str().eq_ignore_ascii_case(raw))
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

impl Serialize for ThinkingLevel {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ThinkingLevel {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).ok_or_else(|| {
            D::Error::unknown_variant(
                &raw,
                &["off", "minimal", "low", "medium", "high", "xhigh", "max"],
            )
        })
    }
}

/// `requested` when present in `available`. Otherwise the next later level in
/// [`ThinkingLevel::ORDER`], then the nearest earlier one. Empty `available` is `None`.
pub fn clamp_thinking_level(
    requested: ThinkingLevel,
    available: &[ThinkingLevel],
) -> Option<ThinkingLevel> {
    if available.is_empty() {
        return None;
    }
    if available.contains(&requested) {
        return Some(requested);
    }

    let requested_index = ThinkingLevel::ORDER
        .iter()
        .position(|level| *level == requested)?;

    for level in ThinkingLevel::ORDER.iter().skip(requested_index + 1) {
        if available.contains(level) {
            return Some(*level);
        }
    }
    for level in ThinkingLevel::ORDER.iter().take(requested_index).rev() {
        if available.contains(level) {
            return Some(*level);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_walks_forward_then_backward() {
        let available = [ThinkingLevel::Low, ThinkingLevel::High];
        assert_eq!(
            clamp_thinking_level(ThinkingLevel::Medium, &available),
            Some(ThinkingLevel::High)
        );
        assert_eq!(
            clamp_thinking_level(ThinkingLevel::Xhigh, &available),
            Some(ThinkingLevel::High)
        );
        assert_eq!(
            clamp_thinking_level(ThinkingLevel::Off, &available),
            Some(ThinkingLevel::Low)
        );
        assert_eq!(
            clamp_thinking_level(ThinkingLevel::High, &available),
            Some(ThinkingLevel::High)
        );
    }

    #[test]
    fn parse_rejects_unknown_and_accepts_any_ascii_case() {
        assert_eq!(ThinkingLevel::parse("HIGH"), Some(ThinkingLevel::High));
        assert_eq!(ThinkingLevel::parse("x-high"), None);
    }
}
