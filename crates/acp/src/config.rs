//! ACP configuration catalogs projected from the actor's committed state.
use crate::{AcpResult, ProtocolError};
use agent_client_protocol::schema::{v1, v2};
use shell::{CommittedConfig, PermissionMode, SessionConfigChange};

#[derive(Clone, Copy, Default)]
pub struct ConfigCapabilities {
    pub boolean: bool,
}

pub struct ConfigView {
    pub v1_options: Vec<v1::SessionConfigOption>,
    pub v2_options: Vec<v2::SessionConfigOption>,
    pub modes: v1::SessionModeState,
    pub legacy_models: LegacyModelState,
}
fn route_id(provider: &str, model: &str) -> String {
    // JSON tuple encoding is stable and cannot alias provider/model delimiters.
    serde_json::to_string(&(provider, model)).expect("route id")
}
fn mode_id(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Default => "default",
        PermissionMode::AcceptEdits => "accept-edits",
        PermissionMode::Auto => "auto",
        PermissionMode::Bypass => "bypass",
    }
}
impl ConfigView {
    pub fn from_runtime(snapshot: &CommittedConfig, _caps: ConfigCapabilities) -> Self {
        let unavailable = &snapshot.unavailable_providers;
        let mut model_values: Vec<(String, String)> = snapshot
            .routes
            .iter()
            .filter(|r| !unavailable.contains(&r.route_name))
            .map(|r| {
                (
                    route_id(&r.route_name, &r.model_id),
                    format!("{} / {}", r.route_name, r.model_id),
                )
            })
            .collect();
        let current_model = route_id(&snapshot.route.route_name, &snapshot.route.model_id);
        // A disabled active provider stays the historical selection and is not
        // put back into the selectable list or replaced by another provider.
        if !unavailable.contains(&snapshot.route.route_name)
            && !model_values.iter().any(|(id, _)| id == &current_model)
        {
            model_values.push((
                current_model.clone(),
                format!(
                    "{} / {}",
                    snapshot.route.route_name, snapshot.route.model_id
                ),
            ));
        }
        let modes = [
            ("default", "Ask permissions"),
            ("accept-edits", "Accept edits"),
            ("auto", "Auto approve"),
            ("bypass", "Bypass confirmations"),
        ];
        let mut rows = vec![
            ("model", "Model", current_model, model_values),
            (
                "mode",
                "Permission mode",
                mode_id(snapshot.mode).into(),
                modes
                    .iter()
                    .map(|(id, name)| ((*id).into(), (*name).into()))
                    .collect(),
            ),
        ];
        if snapshot.route.reasoning {
            let mut values: Vec<_> = protocol::ThinkingLevel::ORDER
                .into_iter()
                .filter(|level| snapshot.route.thinking_map.contains_key(level))
                .map(|level| (level.as_str().into(), level.as_str().into()))
                .collect();
            values.push(("auto".into(), "auto".into()));
            let current = if snapshot.effort_auto {
                Some("auto".into())
            } else {
                snapshot.effort.map(|level| level.as_str().into())
            };
            if let Some(current) = current {
                rows.push(("effort", "Reasoning effort", current, values));
            }
        }
        let mut thresholds: Vec<u8> = (10..=100).step_by(10).collect();
        if !thresholds.contains(&snapshot.compact_threshold) {
            thresholds.push(snapshot.compact_threshold);
            thresholds.sort_unstable();
        }
        rows.push((
            "auto-compact",
            "Auto compact threshold",
            snapshot.compact_threshold.to_string(),
            thresholds
                .iter()
                .map(|value| (value.to_string(), format!("{value}%")))
                .collect(),
        ));
        // Runtime windows are observable but not mutable independently of a route.
        let v1_options = rows
            .iter()
            .map(|(id, name, current, values)| {
                v1::SessionConfigOption::select(
                    *id,
                    *name,
                    current.clone(),
                    values
                        .iter()
                        .map(|(value, name)| {
                            v1::SessionConfigSelectOption::new(value.clone(), name.clone())
                        })
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        let v2_options = rows
            .iter()
            .map(|(id, name, current, values)| {
                v2::SessionConfigOption::select(
                    *id,
                    *name,
                    current.clone(),
                    values
                        .iter()
                        .map(|(value, name)| {
                            v2::SessionConfigSelectOption::new(value.clone(), name.clone())
                        })
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        Self {
            v1_options,
            v2_options,
            legacy_models: LegacyModelState::from_runtime(snapshot),
            modes: v1::SessionModeState::new(
                mode_id(snapshot.mode),
                modes
                    .iter()
                    .map(|(id, name)| v1::SessionMode::new(*id, *name))
                    .collect(),
            ),
        }
    }
    pub fn change(id: &str, value: &str) -> AcpResult<SessionConfigChange> {
        let invalid = || ProtocolError::invalid_params("invalid configuration id or value");
        match id {
            "model" => {
                let (provider, model): (String, String) =
                    serde_json::from_str(value).map_err(|_| invalid())?;
                Ok(SessionConfigChange::Route { provider, model })
            }
            "effort" => {
                if value == "auto" {
                    Ok(SessionConfigChange::EffortAuto(true))
                } else {
                    protocol::ThinkingLevel::parse(value)
                        .filter(|level| level.as_str() == value)
                        .map(SessionConfigChange::Effort)
                        .ok_or_else(invalid)
                }
            }
            "mode" => match value {
                "default" => Ok(SessionConfigChange::PermissionMode(PermissionMode::Default)),
                "accept-edits" => Ok(SessionConfigChange::PermissionMode(
                    PermissionMode::AcceptEdits,
                )),
                "auto" => Ok(SessionConfigChange::PermissionMode(PermissionMode::Auto)),
                "bypass" => Ok(SessionConfigChange::PermissionMode(PermissionMode::Bypass)),
                _ => Err(invalid()),
            },
            "auto-compact" => value
                .parse::<u8>()
                .ok()
                .map(SessionConfigChange::AutoCompactThreshold)
                .ok_or_else(invalid),
            _ => Err(invalid()),
        }
    }
}

/// Deliberately isolated compatibility types. These are not stable ACP methods.
#[derive(
    Debug, Clone, serde::Serialize, serde::Deserialize, agent_client_protocol::JsonRpcRequest,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[request(method = "session/set_model", response = LegacySetModelResponse)]
pub struct LegacySetModelRequest {
    pub session_id: String,
    pub model_id: String,
}
#[derive(
    Debug, Clone, serde::Serialize, serde::Deserialize, agent_client_protocol::JsonRpcResponse,
)]
pub struct LegacySetModelResponse {}
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyModelState {
    pub current_model_id: String,
    pub available_models: Vec<LegacyModelInfo>,
}
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyModelInfo {
    pub model_id: String,
    pub name: String,
}
impl LegacyModelState {
    pub fn from_runtime(snapshot: &CommittedConfig) -> Self {
        let mut routes: Vec<_> = snapshot
            .routes
            .iter()
            .filter(|r| !snapshot.unavailable_providers.contains(&r.route_name))
            .cloned()
            .collect();
        if !snapshot
            .unavailable_providers
            .contains(&snapshot.route.route_name)
            && !routes.iter().any(|r| {
                r.route_name == snapshot.route.route_name && r.model_id == snapshot.route.model_id
            })
        {
            routes.push(snapshot.route.clone());
        }
        Self {
            current_model_id: legacy_model_id(&snapshot.route.route_name, &snapshot.route.model_id),
            available_models: routes
                .iter()
                .map(|r| LegacyModelInfo {
                    model_id: legacy_model_id(&r.route_name, &r.model_id),
                    name: format!("{} / {}", r.route_name, r.model_id),
                })
                .collect(),
        }
    }
}
pub fn legacy_model_id(provider: &str, model: &str) -> String {
    use base64::Engine;
    format!(
        "nb1:{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(route_id(provider, model))
    )
}
pub fn legacy_model_change(id: &str) -> AcpResult<SessionConfigChange> {
    use base64::Engine;
    let invalid = || ProtocolError::invalid_params("invalid legacy model id");
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(id.strip_prefix("nb1:").ok_or_else(invalid)?)
        .map_err(|_| invalid())?;
    let decoded = std::str::from_utf8(&bytes).map_err(|_| invalid())?;
    ConfigView::change("model", decoded)
}
/// Both initialize peers advertise the versioned extension before this gate is used.
pub fn legacy_model_selection(capabilities: &serde_json::Value) -> bool {
    let extension = &capabilities["_meta"]["tandrio"];
    extension["version"] == 1 && extension["legacyModelSelection"].is_object()
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn reject_next_config_update_for(session_id: String) {
    config_notify_faults()
        .lock()
        .expect("config notification faults")
        .insert(session_id);
}
#[cfg(any(test, feature = "test-support"))]
fn config_notify_faults() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static FAULTS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    FAULTS.get_or_init(Default::default)
}
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn take_config_notification_fault(session_id: &str) -> bool {
    config_notify_faults()
        .lock()
        .expect("config notification faults")
        .remove(session_id)
}
#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
pub(crate) fn take_config_notification_fault(_session_id: &str) -> bool {
    false
}
