use std::cell::Cell;
use std::time::Duration;

use protocol::AuthScheme;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{RequestBuilder, Url};

/// Handshake only. Sampling has no total deadline, so a long reasoning stream
/// is not cancelled while bytes are still arriving.
const SAMPLING_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Silence between response bytes. A successful read resets the timer.
const SAMPLING_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

// The final URL alone cannot detect a 303 back to the same URL as a GET.
tokio::task_local! {
    static REDIRECT: RedirectTracking;
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RedirectOutcome {
    Direct,
    Followed,
    Blocked,
}

pub(crate) fn blocked_redirect_error(
    status: u16,
    cache_identified: bool,
    has_dynamic_values: bool,
    has_sensitive_headers: bool,
) -> crate::SamplingError {
    let message = match (cache_identified, has_dynamic_values, has_sensitive_headers) {
        (true, false, false) => "cross-origin redirect blocked for an identified cache request",
        (false, true, _) => "cross-origin redirect blocked for a request with dynamic headers",
        (false, false, true) => {
            "cross-origin redirect blocked for a request with sensitive headers"
        }
        (true, false, true) => {
            "cross-origin redirect blocked for an identified cache request with sensitive headers"
        }
        _ => "cross-origin redirect blocked for an identified cache request with dynamic headers",
    };
    crate::SamplingError::Api {
        status,
        message: message.into(),
        error_code: None,
        should_retry: None,
    }
}

pub(crate) fn untracked_redirect_client_message(
    cache_identified: bool,
    has_dynamic_values: bool,
    has_sensitive_headers: bool,
) -> &'static str {
    match (cache_identified, has_dynamic_values || has_sensitive_headers) {
        (true, false) => {
            "cache-identified one-shot requests require shared_sampling_client or SamplingHttpClient::from_builder"
        }
        (false, true) => {
            "dynamic-header one-shot requests require shared_sampling_client or SamplingHttpClient::from_builder"
        }
        _ => {
            "cache-identified or dynamic-header one-shot requests require shared_sampling_client or SamplingHttpClient::from_builder"
        }
    }
}

struct RedirectTracking {
    scope: RedirectScope,
    outcome: Cell<RedirectOutcome>,
}

#[derive(Clone, Copy)]
pub(crate) enum RedirectScope {
    Any,
    SameOrigin,
    FixedEndpoint,
}

impl RedirectScope {
    pub(crate) fn for_request(same_origin_only: bool) -> Self {
        if same_origin_only {
            Self::SameOrigin
        } else {
            Self::Any
        }
    }
}

/// Report redirects for this execution only. The policy runs while reqwest's
/// response future is polled, including when Tokio moves it between workers.
pub(crate) async fn execute_tracked(
    client: &SamplingHttpClient,
    request: reqwest::Request,
    scope: RedirectScope,
) -> Result<(reqwest::Response, RedirectOutcome), reqwest::Error> {
    REDIRECT
        .scope(
            RedirectTracking {
                scope,
                outcome: Cell::new(RedirectOutcome::Direct),
            },
            async {
                let response = client.execute(request).await?;
                Ok((response, REDIRECT.with(|state| state.outcome.get())))
            },
        )
        .await
}

/// An HTTP client with known redirect behavior for cache-identified requests.
#[derive(Clone)]
pub struct SamplingHttpClient {
    inner: reqwest::Client,
    tracks_redirects: bool,
}

impl SamplingHttpClient {
    /// Keep the caller's transport settings and default headers and install the
    /// sampler's redirect policy. For Tandrio's default client, use
    /// [`shared_sampling_client`].
    pub fn from_builder(builder: reqwest::ClientBuilder) -> Result<Self, reqwest::Error> {
        let inner = builder
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                let blocked = REDIRECT
                    .try_with(|state| {
                        let blocked = match state.scope {
                            RedirectScope::Any => false,
                            RedirectScope::FixedEndpoint => true,
                            RedirectScope::SameOrigin => attempt
                                .previous()
                                .last()
                                .is_some_and(|from| from.origin() != attempt.url().origin()),
                        };
                        state.outcome.set(if blocked {
                            RedirectOutcome::Blocked
                        } else {
                            RedirectOutcome::Followed
                        });
                        blocked
                    })
                    .unwrap_or(false);
                if blocked {
                    return attempt.stop();
                }
                reqwest::redirect::Policy::default().redirect(attempt)
            }))
            .build()?;
        Ok(Self {
            inner,
            tracks_redirects: true,
        })
    }

    pub(crate) fn tracks_redirects(&self) -> bool {
        self.tracks_redirects
    }
}

impl std::ops::Deref for SamplingHttpClient {
    type Target = reqwest::Client;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

// A built reqwest client does not expose its redirect policy. Existing callers
// can use it for unkeyed requests, including the normal auxiliary path.
impl From<reqwest::Client> for SamplingHttpClient {
    fn from(inner: reqwest::Client) -> Self {
        Self {
            inner,
            tracks_redirects: false,
        }
    }
}

impl From<&reqwest::Client> for SamplingHttpClient {
    fn from(inner: &reqwest::Client) -> Self {
        inner.clone().into()
    }
}

impl From<&SamplingHttpClient> for SamplingHttpClient {
    fn from(client: &SamplingHttpClient) -> Self {
        client.clone()
    }
}

pub(crate) fn sampling_client() -> SamplingHttpClient {
    default_sampling_client()
}

/// Shared HTTP client configured with the sampler's connect and stream idle timeouts.
pub fn shared_sampling_client() -> SamplingHttpClient {
    static CLIENT: std::sync::OnceLock<SamplingHttpClient> = std::sync::OnceLock::new();
    CLIENT.get_or_init(default_sampling_client).clone()
}

fn default_sampling_client() -> SamplingHttpClient {
    SamplingHttpClient::from_builder(
        reqwest::Client::builder()
            .user_agent(crate::DEFAULT_USER_AGENT)
            .connect_timeout(SAMPLING_CONNECT_TIMEOUT)
            .read_timeout(SAMPLING_STREAM_IDLE_TIMEOUT),
    )
    .expect("reqwest client")
}

fn parse_http_url(value: &str) -> Result<Url, String> {
    let url = Url::parse(value).map_err(|e| format!("invalid URL: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
        return Err("URL must use http or https and include a host".to_string());
    }
    Ok(url)
}

pub fn validate_http_url(value: &str) -> Result<(), String> {
    parse_http_url(value).map(|_| ())
}

pub(crate) fn same_origin(left: &str, right: &str) -> Result<bool, String> {
    let left = parse_http_url(left)?;
    let right = parse_http_url(right)?;
    Ok(left.scheme() == right.scheme()
        && left.host() == right.host()
        && left.port_or_known_default() == right.port_or_known_default())
}

/// Build a request URL by appending `path` to `base_url` and merging
/// `query_params`. Params provided here override same-name keys already
/// present in `base_url`; all keys and values are percent-encoded.
pub fn endpoint_url(
    base_url: &str,
    path: &str,
    query_params: &[(String, String)],
) -> Result<String, String> {
    let mut url = parse_http_url(base_url).map_err(|e| format!("invalid base_url: {e}"))?;
    if !path.is_empty() {
        // Push segments instead of set_path so the already-encoded base path
        // is not percent-encoded a second time.
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| "invalid base_url: URL cannot be used as a base".to_string())?;
        segments.pop_if_empty();
        for segment in path.trim_start_matches('/').split('/') {
            segments.push(segment);
        }
    }
    let mut pairs: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| !query_params.iter().any(|(name, _)| name == key))
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    pairs.extend(query_params.iter().cloned());
    if pairs.is_empty() {
        url.set_query(None);
    } else {
        url.query_pairs_mut().clear().extend_pairs(pairs);
    }
    Ok(url.to_string())
}

pub(crate) fn auth_requires_same_origin_redirect(
    scheme: AuthScheme,
    api_key: Option<&str>,
) -> bool {
    scheme == AuthScheme::XApiKey && api_key.is_some_and(|key| !key.trim().is_empty())
}

/// Apply only credential headers. Protocol headers such as
/// `anthropic-version` belong in configured extra headers, not here.
pub fn apply_auth(
    builder: RequestBuilder,
    scheme: AuthScheme,
    api_key: Option<&str>,
) -> Result<RequestBuilder, String> {
    let key = || {
        api_key
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .ok_or_else(|| {
                format!(
                    "auth_scheme {} requires a non-empty api_key",
                    scheme.as_str()
                )
            })
    };
    match scheme {
        AuthScheme::None => Ok(builder),
        AuthScheme::Bearer => {
            Ok(builder.header(reqwest::header::AUTHORIZATION, format!("Bearer {}", key()?)))
        }
        AuthScheme::XApiKey => Ok(builder.header("x-api-key", key()?)),
    }
}

pub fn validate_header(name: &str, value: &str) -> Result<(), String> {
    HeaderName::from_bytes(name.as_bytes())
        .map_err(|e| format!("invalid header name {name:?}: {e}"))?;
    HeaderValue::from_str(value).map_err(|e| format!("invalid header value for {name:?}: {e}"))?;
    Ok(())
}

/// Validate a user-configured header name, rejecting HTTP transport/framing and
/// `Content-Type` headers that cannot be overridden by config.
pub fn validate_configured_header_name(name: &str) -> Result<(), String> {
    validate_header(name, "")?;
    if crate::headers::is_protected_header_name(name) {
        return Err(format!(
            "header {name:?} is protected and cannot be configured"
        ));
    }
    Ok(())
}

pub fn apply_headers(
    builder: RequestBuilder,
    headers: &[(String, String)],
) -> Result<RequestBuilder, String> {
    let mut merged = HeaderMap::new();
    for (name, value) in headers {
        if crate::headers::is_protected_header_name(name) {
            return Err(format!(
                "header {name:?} is protected and cannot be configured"
            ));
        }
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|e| format!("invalid header name {name:?}: {e}"))?;
        let value = HeaderValue::from_str(value)
            .map_err(|e| format!("invalid header value for {name:?}: {e}"))?;
        merged.insert(name, value);
    }
    Ok(builder.headers(merged))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_path_to_base_url() {
        assert_eq!(
            endpoint_url("https://api.openai.com/v1", "/chat/completions", &[]).unwrap(),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            endpoint_url("https://api.openai.com/v1/", "/chat/completions", &[]).unwrap(),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            endpoint_url("http://192.168.1.107:7225", "/v1/models", &[]).unwrap(),
            "http://192.168.1.107:7225/v1/models"
        );
    }

    #[test]
    fn preserves_pre_encoded_base_path() {
        assert_eq!(
            endpoint_url("https://host/my%20api/v1", "/chat/completions", &[]).unwrap(),
            "https://host/my%20api/v1/chat/completions"
        );
    }

    #[test]
    fn preserves_query_from_base_url() {
        assert_eq!(
            endpoint_url(
                "https://host/v1?api-version=preview",
                "/chat/completions",
                &[]
            )
            .unwrap(),
            "https://host/v1/chat/completions?api-version=preview"
        );
    }

    #[test]
    fn configured_params_override_base_url_params() {
        assert_eq!(
            endpoint_url(
                "https://host/v1?api-version=old&keep=1",
                "/models",
                &[("api-version".to_string(), "2024-05-01".to_string())]
            )
            .unwrap(),
            "https://host/v1/models?keep=1&api-version=2024-05-01"
        );
    }

    #[test]
    fn percent_encodes_query_params() {
        assert_eq!(
            endpoint_url(
                "https://host/v1",
                "/models",
                &[("filter".to_string(), "a b&c=d".to_string())]
            )
            .unwrap(),
            "https://host/v1/models?filter=a+b%26c%3Dd"
        );
    }

    #[test]
    fn rejects_invalid_base_url() {
        assert!(endpoint_url("not a url", "/models", &[]).is_err());
        assert!(endpoint_url("ftp://host/v1", "/models", &[]).is_err());
        assert!(validate_http_url("https://[").is_err());
    }

    #[test]
    fn rejects_invalid_headers() {
        assert!(validate_header("ok-name", "value").is_ok());
        assert!(validate_header("bad name", "value").is_err());
        assert!(validate_header("ok-name", "bad\nvalue").is_err());
    }

    #[test]
    fn configured_headers_replace_auth_and_case_insensitive_duplicates() {
        let client = reqwest::Client::new();
        let builder = apply_auth(
            client.get("https://example.test"),
            AuthScheme::Bearer,
            Some("generated"),
        )
        .unwrap();
        let request = apply_headers(
            builder,
            &[
                ("Authorization".to_string(), "Bearer static".to_string()),
                ("authorization".to_string(), "Bearer env".to_string()),
            ],
        )
        .unwrap()
        .build()
        .unwrap();

        let values = request
            .headers()
            .get_all(reqwest::header::AUTHORIZATION)
            .iter()
            .collect::<Vec<_>>();
        assert_eq!(values.len(), 1);
        assert_eq!(values[0], "Bearer env");
    }
}
