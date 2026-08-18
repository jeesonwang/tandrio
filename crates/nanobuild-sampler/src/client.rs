use nanobuild_types::AuthScheme;
use reqwest::RequestBuilder;

pub fn join_url(base_url: &str, path: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if path.is_empty() {
        base.to_string()
    } else if path.starts_with('/') {
        format!("{base}{path}")
    } else {
        format!("{base}/{path}")
    }
}

pub fn apply_auth(builder: RequestBuilder, scheme: AuthScheme, api_key: &str) -> RequestBuilder {
    match scheme {
        AuthScheme::Bearer => {
            builder.header(reqwest::header::AUTHORIZATION, format!("Bearer {api_key}"))
        }
        AuthScheme::XApiKey => builder
            .header("x-api-key", api_key)
            .header("anthropic-version", "2023-06-01"),
    }
}
