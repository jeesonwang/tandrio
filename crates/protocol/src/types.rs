use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::{Result, TypesError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiBackend {
    ChatCompletions,
    Responses,
    Messages,
}

impl FromStr for ApiBackend {
    type Err = TypesError;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "chat_completions" => Ok(Self::ChatCompletions),
            "responses" => Ok(Self::Responses),
            "messages" => Ok(Self::Messages),
            other => Err(TypesError::UnknownApiBackend(other.to_string())),
        }
    }
}

impl ApiBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat_completions",
            Self::Responses => "responses",
            Self::Messages => "messages",
        }
    }

    pub fn path(self) -> &'static str {
        match self {
            Self::ChatCompletions => "/chat/completions",
            Self::Responses => "/responses",
            Self::Messages => "/messages",
        }
    }

    /// Whether [`ConversationRequest::prompt_cache_key`] is sent on the wire.
    /// Chat Completions relies on automatic prefix caching; Messages uses `cache_control`.
    pub fn forwards_prompt_cache_key(self) -> bool {
        matches!(self, Self::Responses)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthScheme {
    Bearer,
    XApiKey,
    None,
}

impl AuthScheme {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bearer => "bearer",
            Self::XApiKey => "x_api_key",
            Self::None => "none",
        }
    }
}

impl FromStr for AuthScheme {
    type Err = TypesError;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "bearer" => Ok(Self::Bearer),
            "x_api_key" => Ok(Self::XApiKey),
            "none" => Ok(Self::None),
            other => Err(TypesError::UnknownAuthScheme(other.to_string())),
        }
    }
}

pub fn default_auth_scheme(backend: ApiBackend) -> AuthScheme {
    match backend {
        ApiBackend::Messages => AuthScheme::XApiKey,
        ApiBackend::ChatCompletions | ApiBackend::Responses => AuthScheme::Bearer,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_defaults_to_x_api_key() {
        assert_eq!(
            default_auth_scheme(ApiBackend::Messages),
            AuthScheme::XApiKey
        );
        assert_eq!(
            default_auth_scheme(ApiBackend::ChatCompletions),
            AuthScheme::Bearer
        );
        assert_eq!(
            default_auth_scheme(ApiBackend::Responses),
            AuthScheme::Bearer
        );
    }

    #[test]
    fn prompt_cache_key_is_only_forwarded_on_responses() {
        assert!(!ApiBackend::ChatCompletions.forwards_prompt_cache_key());
        assert!(ApiBackend::Responses.forwards_prompt_cache_key());
        assert!(!ApiBackend::Messages.forwards_prompt_cache_key());
    }

    #[test]
    fn api_backend_from_cli_string() {
        assert_eq!(
            "chat_completions".parse::<ApiBackend>().unwrap(),
            ApiBackend::ChatCompletions
        );
        assert_eq!(
            "responses".parse::<ApiBackend>().unwrap(),
            ApiBackend::Responses
        );
        assert_eq!(
            "messages".parse::<ApiBackend>().unwrap(),
            ApiBackend::Messages
        );
        assert!("nope".parse::<ApiBackend>().is_err());
    }
}
