//! Typed authenticate, logout, and provider handlers.

use std::sync::Arc;
#[cfg(any(test, feature = "test-support"))]
use std::sync::Mutex;

use agent_client_protocol::schema::{v1, v2};
use agent_client_protocol::{Error, RequestCancellation};
#[cfg(any(test, feature = "test-support"))]
use tokio::sync::Notify;

use crate::gateway::GatewayInner;
use crate::{
    map_wire_api, wire_api_label, AuthError, ConnectionAuth, ProtocolError, CONFIGURED_CREDENTIALS,
    REDACTED_BASE_URL,
};

pub const TERMINAL_METHOD_ID: &str = "terminal";
pub const TERMINAL_LOGIN_ARG: &str = "--_acp-terminal-login-worker";

#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("terminal authentication handoff is unavailable")]
pub struct TerminalAuthHandoffError;

/// Production-specific, one-use handoff for the terminal authentication process.
pub trait TerminalAuthHandoff: Send + Sync {
    fn issue(&self, provider: &str, flavor: crate::ProtocolFlavor) -> Option<Vec<String>>;
    fn claim(
        &self,
        provider: &str,
        flavor: crate::ProtocolFlavor,
    ) -> Result<bool, TerminalAuthHandoffError>;
    /// Claim only a login issued by this still-live connection.
    fn claim_issued(
        &self,
        _provider: &str,
        _flavor: crate::ProtocolFlavor,
    ) -> Result<bool, TerminalAuthHandoffError> {
        Ok(false)
    }
    fn revoke(&self) -> Result<(), TerminalAuthHandoffError>;
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Clone)]
pub struct AuthCommitGate {
    pub entered: Arc<Notify>,
    pub release: Arc<Notify>,
}

#[cfg(any(test, feature = "test-support"))]
fn commit_gate() -> &'static Mutex<Option<Arc<AuthCommitGate>>> {
    static GATE: std::sync::OnceLock<Mutex<Option<Arc<AuthCommitGate>>>> =
        std::sync::OnceLock::new();
    GATE.get_or_init(|| Mutex::new(None))
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn arm_auth_commit_gate() -> Arc<AuthCommitGate> {
    let gate = Arc::new(AuthCommitGate {
        entered: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    });
    *commit_gate().lock().expect("auth commit gate") = Some(Arc::clone(&gate));
    gate
}

#[cfg(any(test, feature = "test-support"))]
async fn allow_commit(cancel: &RequestCancellation) -> bool {
    let gate = commit_gate().lock().expect("auth commit gate").take();
    let Some(gate) = gate else {
        return !cancel.is_cancelled();
    };
    gate.entered.notify_one();
    tokio::select! {
        _ = gate.release.notified() => !cancel.is_cancelled(),
        _ = cancel.cancelled() => false,
    }
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
async fn allow_commit(cancel: &RequestCancellation) -> bool {
    !cancel.is_cancelled()
}

fn cancelled() -> Error {
    Error::request_cancelled()
}

fn to_error(error: ProtocolError) -> Error {
    crate::gateway::to_sdk(error)
}

fn auth_error(error: AuthError) -> Error {
    let code = match error {
        AuthError::AuthRequired => ProtocolError::AUTH_REQUIRED,
        AuthError::Unavailable => ProtocolError::INTERNAL_ERROR,
        AuthError::InvalidMethod
        | AuthError::InvalidProvider
        | AuthError::InvalidConfiguration
        | AuthError::ProviderDisabled
        | AuthError::AmbiguousTarget => ProtocolError::INVALID_PARAMS,
    };
    to_error(ProtocolError::new(code, error.to_string()))
}

fn connection_auth(inner: &GatewayInner) -> Result<Arc<ConnectionAuth>, Error> {
    inner
        .auth
        .lock()
        .expect("connection auth")
        .clone()
        .ok_or_else(|| {
            to_error(ProtocolError::new(
                ProtocolError::AUTH_REQUIRED,
                "authentication required",
            ))
        })
}

pub(crate) fn prompt_authorized(
    inner: &GatewayInner,
    provider: Option<&str>,
    flavor: crate::ProtocolFlavor,
) -> Result<(), Error> {
    let Some(auth) = inner.auth.lock().expect("connection auth").clone() else {
        return Ok(());
    };
    if !auth.has_any_grant() {
        let handoff = inner
            .terminal_login_handoff
            .lock()
            .expect("terminal login handoff")
            .clone();
        if let Some(handoff) = handoff {
            let generation = auth.generation();
            if handoff.claim_issued(auth.target(), flavor).unwrap_or(false) {
                // Logout or a competing login cannot be undone by a late claim.
                let _ = auth.login_handoff_if_current(auth.target(), generation);
            }
        }
    }
    let provider = provider.unwrap_or_else(|| auth.target());
    if auth.has_grant(provider) && !auth.is_disabled(provider) {
        Ok(())
    } else {
        Err(to_error(ProtocolError::new(
            ProtocolError::AUTH_REQUIRED,
            "authentication required",
        )))
    }
}

fn terminal_args(inner: &GatewayInner, provider: &str) -> Vec<String> {
    let mut args = vec![
        TERMINAL_LOGIN_ARG.to_string(),
        "--provider".into(),
        provider.to_string(),
    ];
    if let Some(path) = inner
        .terminal_login_config
        .lock()
        .expect("terminal login config")
        .as_ref()
    {
        args.extend(["--config".into(), path.to_string_lossy().into_owned()]);
    }
    args
}

fn terminal_handoff(inner: &GatewayInner, flavor: crate::ProtocolFlavor) -> Option<Vec<String>> {
    let auth = inner.auth.lock().ok()?.clone()?;
    let handoff = inner.terminal_login_handoff.lock().ok()?.clone()?;
    let generation = auth.generation();
    if !auth.has_any_grant() && handoff.claim(auth.target(), flavor).ok()? {
        // Reload credentials and reject a handoff overtaken by logout.
        let _ = auth.login_handoff_if_current(auth.target(), generation);
    }
    let mut args = terminal_args(inner, auth.target());
    args.extend(handoff.issue(auth.target(), flavor)?);
    Some(args)
}

pub(crate) fn v1_auth_methods(inner: &GatewayInner, terminal: bool) -> Vec<v1::AuthMethod> {
    let mut methods = vec![v1::AuthMethod::Agent(
        v1::AuthMethodAgent::new(CONFIGURED_CREDENTIALS, "Configured credentials")
            .description("Reload credentials for the selected provider"),
    )];
    if terminal
        && inner
            .terminal_login_ready
            .load(std::sync::atomic::Ordering::SeqCst)
    {
        if let Some(args) = terminal_handoff(inner, crate::ProtocolFlavor::V1) {
            methods.push(v1::AuthMethod::Terminal(
                v1::AuthMethodTerminal::new(TERMINAL_METHOD_ID, "Terminal login")
                    .description("Open a masked terminal login for this provider")
                    .args(args),
            ));
        }
    }
    methods
}

pub(crate) fn v2_auth_methods(inner: &GatewayInner, terminal: bool) -> Vec<v2::AuthMethod> {
    let mut methods = vec![v2::AuthMethod::Agent(
        v2::AuthMethodAgent::new(CONFIGURED_CREDENTIALS, "Configured credentials")
            .description("Reload credentials for the selected provider"),
    )];
    if terminal
        && inner
            .terminal_login_ready
            .load(std::sync::atomic::Ordering::SeqCst)
    {
        if let Some(args) = terminal_handoff(inner, crate::ProtocolFlavor::V2) {
            methods.push(v2::AuthMethod::Terminal(
                v2::AuthMethodTerminal::new(TERMINAL_METHOD_ID, "Terminal login")
                    .description("Open a masked terminal login for this provider")
                    .args(args),
            ));
        }
    }
    methods
}

pub(crate) async fn login(
    inner: &GatewayInner,
    method_id: &str,
    cancel: RequestCancellation,
) -> Result<(), Error> {
    inner.ensure_ready()?;
    if method_id == TERMINAL_METHOD_ID || method_id != CONFIGURED_CREDENTIALS {
        return Err(Error::invalid_params().data("invalid authentication method"));
    }
    if !allow_commit(&cancel).await {
        return Err(cancelled());
    }
    let auth = connection_auth(inner)?;
    let provider = auth.prepare_login(method_id).await.map_err(auth_error)?;
    if cancel.is_cancelled() {
        auth.abandon_prepared(&provider);
        return Err(cancelled());
    }
    auth.commit_login(&provider).map_err(auth_error)
}

pub(crate) async fn logout(inner: &GatewayInner, cancel: RequestCancellation) -> Result<(), Error> {
    inner.ensure_ready()?;
    if !allow_commit(&cancel).await {
        return Err(cancelled());
    }
    let auth = connection_auth(inner)?;
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    auth.logout().map_err(auth_error)?;
    if let Some(handoff) = inner
        .terminal_login_handoff
        .lock()
        .expect("terminal login handoff")
        .clone()
    {
        handoff.revoke().map_err(|_| {
            to_error(ProtocolError::internal(
                "terminal login revocation unavailable",
            ))
        })?;
    }
    Ok(())
}

fn wire_protocol_v1(internal: &str) -> Option<v1::LlmProtocol> {
    match wire_api_label(internal)? {
        "openai" => Some(v1::LlmProtocol::OpenAi),
        "anthropic" => Some(v1::LlmProtocol::Anthropic),
        "responses" => Some(v1::LlmProtocol::Other("responses".into())),
        _ => None,
    }
}

fn wire_protocol_v2(internal: &str) -> Option<v2::LlmProtocol> {
    match wire_api_label(internal)? {
        "openai" => Some(v2::LlmProtocol::OpenAi),
        "anthropic" => Some(v2::LlmProtocol::Anthropic),
        "responses" => Some(v2::LlmProtocol::Other("responses".into())),
        _ => None,
    }
}

fn wire_name(protocol: &v1::LlmProtocol) -> Result<&'static str, AuthError> {
    match protocol {
        v1::LlmProtocol::OpenAi => Ok("openai"),
        v1::LlmProtocol::Anthropic => Ok("anthropic"),
        v1::LlmProtocol::Other(name) if name == "responses" => Ok("responses"),
        v1::LlmProtocol::Azure
        | v1::LlmProtocol::Vertex
        | v1::LlmProtocol::Bedrock
        | v1::LlmProtocol::Other(_)
        | _ => Err(AuthError::InvalidConfiguration),
    }
}

fn wire_name_v2(protocol: &v2::LlmProtocol) -> Result<&'static str, AuthError> {
    match protocol {
        v2::LlmProtocol::OpenAi => Ok("openai"),
        v2::LlmProtocol::Anthropic => Ok("anthropic"),
        v2::LlmProtocol::Other(name) if name == "responses" => Ok("responses"),
        v2::LlmProtocol::Azure
        | v2::LlmProtocol::Vertex
        | v2::LlmProtocol::Bedrock
        | v2::LlmProtocol::Other(_)
        | _ => Err(AuthError::InvalidConfiguration),
    }
}

pub(crate) fn list_v1(inner: &GatewayInner) -> Result<v1::ListProvidersResponse, Error> {
    inner.ensure_ready()?;
    let auth = connection_auth(inner)?;
    let providers = auth
        .listed_providers()
        .into_iter()
        .map(|provider| {
            let api = wire_protocol_v1(&provider.api_type);
            let supported = api.clone().into_iter().collect();
            let current = if provider.enabled {
                api.map(|api_type| v1::ProviderCurrentConfig::new(api_type, REDACTED_BASE_URL))
            } else {
                None
            };
            v1::ProviderInfo::new(provider.id, supported, false, current)
        })
        .collect();
    Ok(v1::ListProvidersResponse::new(providers))
}

pub(crate) fn list_v2(inner: &GatewayInner) -> Result<v2::ListProvidersResponse, Error> {
    inner.ensure_ready()?;
    let auth = connection_auth(inner)?;
    let providers = auth
        .listed_providers()
        .into_iter()
        .map(|provider| {
            let api = wire_protocol_v2(&provider.api_type);
            let supported = api.clone().into_iter().collect();
            let current = if provider.enabled {
                api.map(|api_type| v2::ProviderCurrentConfig::new(api_type, REDACTED_BASE_URL))
            } else {
                None
            };
            v2::ProviderInfo::new(provider.id, supported, false, current)
        })
        .collect();
    Ok(v2::ListProvidersResponse::new(providers))
}

pub(crate) async fn set_provider(
    inner: &GatewayInner,
    provider_id: &str,
    wire: &str,
    base_url: &str,
    headers: Vec<(String, String)>,
    cancel: RequestCancellation,
) -> Result<(), Error> {
    inner.ensure_ready()?;
    if !allow_commit(&cancel).await {
        return Err(cancelled());
    }
    let auth = connection_auth(inner)?;
    let existing = auth.current_encoder(provider_id);
    let api = map_wire_api(wire, existing.as_deref()).map_err(auth_error)?;
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    let model_ids = auth
        .install_endpoint(provider_id, api, base_url, headers)
        .await
        .map_err(auth_error)?;
    let routes = overlay_routes(inner, provider_id, &model_ids)?;
    publish_catalog(inner, routes).await;
    Ok(())
}

fn overlay_routes(
    inner: &GatewayInner,
    provider_id: &str,
    model_ids: &[String],
) -> Result<Vec<shell::RouteSnapshot>, Error> {
    if model_ids.is_empty() {
        return Ok(Vec::new());
    }
    let snapshot = inner.catalog.snapshot();
    let overlay = snapshot
        .overrides
        .get(provider_id)
        .ok_or_else(|| Error::internal_error().data("provider overlay was not published"))?;
    model_ids
        .iter()
        .map(|model| {
            crate::factory::route_snapshot_for(provider_id, overlay, model)
                .map_err(crate::gateway::to_sdk)
        })
        .collect()
}

async fn publish_catalog(inner: &GatewayInner, routes: Vec<shell::RouteSnapshot>) {
    let cells = inner.lifecycle.resident_cells();
    for cell in cells {
        let _ = cell
            .handle()
            .submit_config(
                shell::SessionConfigChange::Catalog {
                    routes: routes.clone(),
                },
                tokio_util::sync::CancellationToken::new(),
            )
            .await;
    }
}

pub(crate) async fn set_v1(
    inner: &GatewayInner,
    request: v1::SetProviderRequest,
    cancel: RequestCancellation,
) -> Result<(), Error> {
    let wire = wire_name(&request.api_type).map_err(auth_error)?;
    let headers = request.headers.into_iter().collect();
    set_provider(
        inner,
        request.provider_id.0.as_ref(),
        wire,
        &request.base_url,
        headers,
        cancel,
    )
    .await
}

pub(crate) async fn set_v2(
    inner: &GatewayInner,
    request: v2::SetProviderRequest,
    cancel: RequestCancellation,
) -> Result<(), Error> {
    let wire = wire_name_v2(&request.api_type).map_err(auth_error)?;
    let headers = request.headers.into_iter().collect();
    set_provider(
        inner,
        request.provider_id.0.as_ref(),
        wire,
        &request.base_url,
        headers,
        cancel,
    )
    .await
}

pub(crate) async fn disable_provider(
    inner: &GatewayInner,
    provider_id: &str,
    cancel: RequestCancellation,
) -> Result<(), Error> {
    inner.ensure_ready()?;
    if !allow_commit(&cancel).await {
        return Err(cancelled());
    }
    let auth = connection_auth(inner)?;
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    auth.disable_provider(provider_id).map_err(auth_error)?;
    publish_catalog(inner, Vec::new()).await;
    Ok(())
}
