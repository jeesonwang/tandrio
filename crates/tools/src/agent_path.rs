use std::fmt;

use serde::{de, Deserialize, Deserializer, Serialize, Serializer};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PathError {
    #[error("invalid agent path: {0}")]
    InvalidPath(String),
    #[error("agent not found")]
    NonPathId,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AgentPath(String);

impl AgentPath {
    pub const ROOT_STR: &'static str = "/root";

    pub fn root() -> Self {
        Self(Self::ROOT_STR.to_string())
    }

    pub fn parse_absolute(raw: &str) -> Result<Self, PathError> {
        if is_bare_non_path_id(raw) {
            return Err(PathError::NonPathId);
        }
        if raw == Self::ROOT_STR {
            return Ok(Self::root());
        }
        let Some(rest) = raw.strip_prefix("/root/") else {
            return Err(PathError::InvalidPath(format!(
                "absolute agent path must start with '/root': '{raw}'"
            )));
        };
        if rest.is_empty() {
            return Err(PathError::InvalidPath(format!(
                "trailing slash is not allowed: '{raw}'"
            )));
        }
        for segment in rest.split('/') {
            Self::validate_task_name(segment)?;
        }
        Ok(Self(raw.to_string()))
    }

    pub fn resolve(&self, raw: &str) -> Result<Self, PathError> {
        if raw.is_empty() {
            return Err(PathError::InvalidPath(
                "agent path must not be empty".to_string(),
            ));
        }
        if raw.starts_with('/') {
            return Self::parse_absolute(raw);
        }
        if is_bare_non_path_id(raw) {
            return Err(PathError::NonPathId);
        }
        for segment in raw.split('/') {
            Self::validate_task_name(segment)?;
        }
        Ok(Self(format!("{}/{}", self.0, raw)))
    }

    pub fn validate_task_name(name: &str) -> Result<(), PathError> {
        if name.is_empty() {
            return Err(PathError::InvalidPath(
                "agent path segment must not be empty".to_string(),
            ));
        }
        if name == "root" {
            return Err(PathError::InvalidPath(
                "task_name 'root' is reserved".to_string(),
            ));
        }
        // A child must also be addressable by its bare name. Keep legacy IDs
        // reserved even when they are embedded in an absolute path.
        if is_bare_non_path_id(name) {
            return Err(PathError::InvalidPath(format!(
                "task name '{name}' looks like an agent ID"
            )));
        }
        if !name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        }) {
            return Err(PathError::InvalidPath(format!(
                "invalid segment '{name}'; expected [a-z0-9_]+(-[a-z0-9_]+)*"
            )));
        }
        Ok(())
    }

    pub fn child(&self, task_name: &str) -> Result<Self, PathError> {
        Self::validate_task_name(task_name)?;
        Ok(Self(format!("{}/{}", self.0, task_name)))
    }

    pub fn parent(&self) -> Option<Self> {
        if self.0 == Self::ROOT_STR {
            return None;
        }
        self.0
            .rsplit_once('/')
            .map(|(parent, _)| Self(parent.to_string()))
    }

    pub fn matches_prefix(&self, prefix: &AgentPath) -> bool {
        self.0 == prefix.0
            || (self.0.starts_with(&prefix.0)
                && self.0.as_bytes().get(prefix.0.len()) == Some(&b'/'))
    }

    /// Informational depth helper (`/root` = 0, `/root/build` = 1, etc.).
    /// No hardcoded depth limit is enforced; tree capacity governs residency.
    pub fn depth(&self) -> usize {
        if self.0 == Self::ROOT_STR {
            return 0;
        }
        self.0
            .strip_prefix("/root/")
            .map(|rest| rest.split('/').count())
            .unwrap_or(0)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn task_name(&self) -> Option<&str> {
        if self.0 == Self::ROOT_STR {
            None
        } else {
            self.0.rsplit_once('/').map(|(_, name)| name)
        }
    }

    pub fn is_root(&self) -> bool {
        self.0 == Self::ROOT_STR
    }
}

impl Default for AgentPath {
    fn default() -> Self {
        Self::root()
    }
}

impl AsRef<str> for AgentPath {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for AgentPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for AgentPath {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for AgentPath {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::parse_absolute(&raw).map_err(de::Error::custom)
    }
}

fn is_bare_non_path_id(raw: &str) -> bool {
    if raw.is_empty() || raw.contains('/') {
        return false;
    }
    if !raw.starts_with('{')
        && !raw.starts_with("urn:")
        && raw.contains('-')
        && uuid::Uuid::try_parse(raw).is_ok()
    {
        return true;
    }
    if let Some(rest) = raw.strip_prefix("agent-") {
        if !rest.is_empty()
            && !rest.starts_with('-')
            && !rest.ends_with('-')
            && !rest.contains("--")
            && rest.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
            && (rest.bytes().any(|b| b.is_ascii_digit())
                || rest.bytes().filter(|b| b.is_ascii_hexdigit()).count() >= 8)
        {
            return true;
        }
    }
    raw.contains('-')
        && !raw.starts_with('-')
        && !raw.ends_with('-')
        && !raw.contains("--")
        && raw.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
        && raw.bytes().any(|b| b.is_ascii_digit())
        && raw.bytes().filter(|b| b.is_ascii_hexdigit()).count() >= 8
        && raw.split('-').any(|part| part.len() >= 4)
}
