//! Negotiated `_tandrio/queue`, `_tandrio/steer`, and `_tandrio/tasks/kill`.

use agent_client_protocol::Error;
use serde_json::{json, Value};
use shell::FollowUpRoute;

use crate::gateway::{to_sdk, GatewayInner};
use crate::session::SessionCell;

#[derive(Clone, Copy, Debug, Default)]
pub struct NegotiatedExtensions {
    pub queue: bool,
    pub steer: bool,
    pub task_kill: bool,
    pub agent_events: bool,
}

pub fn negotiate(capabilities: &Value) -> NegotiatedExtensions {
    let extension = capabilities
        .pointer("/_meta/tandrio")
        .or_else(|| capabilities.pointer("/tandrio"))
        .cloned()
        .unwrap_or(Value::Null);
    if extension.get("version") != Some(&json!(1)) {
        return NegotiatedExtensions::default();
    }
    NegotiatedExtensions {
        queue: extension.get("queue").is_some_and(Value::is_object),
        steer: extension.get("steer").is_some_and(Value::is_object),
        task_kill: extension.get("taskKill").is_some_and(Value::is_object),
        agent_events: extension.get("agentEvents").is_some_and(Value::is_object),
    }
}

pub fn advertise_meta(existing_legacy: bool) -> Value {
    let mut body = json!({
        "version": 1,
        "queue": {},
        "steer": {},
        "taskKill": {},
        "agentEvents": {}
    });
    if existing_legacy {
        body["legacyModelSelection"] = json!({});
    }
    json!({"tandrio": body})
}

#[derive(
    Debug, Clone, serde::Serialize, serde::Deserialize, agent_client_protocol::JsonRpcRequest,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[request(method = "_tandrio/queue", response = AcceptedResponse)]
pub struct QueueRequest {
    pub session_id: String,
    pub text: String,
}

#[derive(
    Debug, Clone, serde::Serialize, serde::Deserialize, agent_client_protocol::JsonRpcRequest,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[request(method = "_tandrio/steer", response = AcceptedResponse)]
pub struct SteerRequest {
    pub session_id: String,
    pub text: String,
    pub prompt_id: String,
    pub generation: u64,
}

#[derive(
    Debug, Clone, serde::Serialize, serde::Deserialize, agent_client_protocol::JsonRpcRequest,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[request(method = "_tandrio/tasks/kill", response = KillResponse)]
pub struct KillTaskRequest {
    pub session_id: String,
    pub task_id: String,
}

#[derive(
    Debug, Clone, serde::Serialize, serde::Deserialize, agent_client_protocol::JsonRpcResponse,
)]
#[serde(rename_all = "camelCase")]
pub struct AcceptedResponse {
    pub accepted: bool,
}

#[derive(
    Debug, Clone, serde::Serialize, serde::Deserialize, agent_client_protocol::JsonRpcResponse,
)]
#[serde(rename_all = "camelCase")]
pub struct KillResponse {
    pub outcome: String,
}

pub async fn queue(
    inner: &GatewayInner,
    request: QueueRequest,
    flavor: crate::ProtocolFlavor,
) -> Result<AcceptedResponse, Error> {
    if !inner.extensions.lock().expect("extensions").queue {
        return Err(Error::method_not_found());
    }
    let cell = session(inner, &request.session_id)?;
    crate::auth_wire::prompt_authorized(inner, cell.active_provider().as_deref(), flavor)?;
    if request.text.trim().is_empty() {
        return Err(Error::invalid_params().data("queue text is empty"));
    }
    if cell.lifecycle_hold() {
        return Err(Error::invalid_params().data("session is closing"));
    }
    cell.enqueue_follow_up(request.text, FollowUpRoute::Queue)
        .await
        .map_err(to_sdk)?;
    Ok(AcceptedResponse { accepted: true })
}

pub async fn steer(
    inner: &GatewayInner,
    request: SteerRequest,
    flavor: crate::ProtocolFlavor,
) -> Result<AcceptedResponse, Error> {
    if !inner.extensions.lock().expect("extensions").steer {
        return Err(Error::method_not_found());
    }
    let cell = session(inner, &request.session_id)?;
    crate::auth_wire::prompt_authorized(inner, cell.active_provider().as_deref(), flavor)?;
    let running = cell.handle().running_turn();
    if running.as_ref().is_none_or(|key| {
        key.prompt_id != request.prompt_id || key.generation != request.generation
    }) {
        return Err(Error::invalid_params().data("steer target is not active"));
    }
    let key = running.expect("checked");
    cell.enqueue_follow_up(
        request.text,
        FollowUpRoute::ClientSteer {
            expected_target: key,
        },
    )
    .await
    .map_err(to_sdk)?;
    Ok(AcceptedResponse { accepted: true })
}

pub async fn kill_task(
    inner: &GatewayInner,
    request: KillTaskRequest,
) -> Result<KillResponse, Error> {
    if !inner.extensions.lock().expect("extensions").task_kill {
        return Err(Error::method_not_found());
    }
    let cell = session(inner, &request.session_id)?;
    let owner_session_id = match cell.handle().list_tree_tasks().await {
        Ok(tasks) => tasks
            .into_iter()
            .find(|task| task.id == request.task_id)
            .and_then(|task| task.owner_session_id),
        Err(err) => return Err(Error::internal_error().data(err.to_string())),
    };
    let outcome = match cell
        .handle()
        .kill_tree_task(owner_session_id.as_deref(), &request.task_id)
        .await
    {
        Ok(outcome) => outcome,
        Err(tools::SubagentError::NotFound) => tools::KillOutcome::NotFound,
        Err(err) => return Err(Error::internal_error().data(err.to_string())),
    };
    let outcome = match outcome {
        tools::KillOutcome::Killed => "killed",
        tools::KillOutcome::AlreadyExited => "alreadyExited",
        tools::KillOutcome::Unconfirmed => {
            return Err(Error::internal_error().data("task termination or cleanup is unconfirmed"));
        }
        tools::KillOutcome::NotFound => "notFound",
    };
    Ok(KillResponse {
        outcome: outcome.into(),
    })
}

fn session(inner: &GatewayInner, id: &str) -> Result<SessionCell, Error> {
    inner.ensure_ready()?;
    inner
        .lifecycle
        .session(id)
        .ok_or_else(|| Error::invalid_params().data("unknown session"))
}
