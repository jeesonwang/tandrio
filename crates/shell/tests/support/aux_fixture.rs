use protocol::{ConversationResponse, StopReason, ToolCall};
use sampler::SamplingEndpointIdentity;
use shell::RouteSnapshot;

// This fixture is itself the transport. Its route is the endpoint it simulates.
pub fn endpoint(
    route: &RouteSnapshot,
    contract: shell::AuxResponseContract,
) -> Option<SamplingEndpointIdentity> {
    if !matches!(contract, shell::AuxResponseContract::Approval(_)) {
        return None;
    }
    let config =
        shell::sampler_config_from_route(route, sampler::DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT)
            .unwrap();
    let url = sampler::endpoint_url(
        &config.base_url,
        config.api_backend.path(),
        &config.query_params,
    )
    .unwrap();
    Some(SamplingEndpointIdentity::from_url(&config, &url).unwrap())
}

pub fn approval_response(arguments: &str) -> ConversationResponse {
    let mut response = ConversationResponse::assistant(
        "",
        vec![ToolCall {
            id: "approval".into(),
            name: "respond_approval".into(),
            arguments: arguments.into(),
        }],
    );
    response.stop_reason = Some(StopReason::ToolCalls);
    response
}
