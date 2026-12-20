//! Resolve model grades and explicit user requests before approval or child creation.
use super::model_directives::Choice;
use agent::AgentRole;
use tools::{ForkTurns, SubagentError};

use crate::{RouteSnapshot, SmallModelRoute};

/// Only catalog identifiers are retained. Neither prompt text nor endpoint credentials
/// are copied into the per-call capture or the persisted fork surface.
#[derive(Clone, Debug, Default)]
pub(crate) struct SpawnModels {
    small: Option<String>,
    requested: Option<Choice>,
}

pub(crate) struct SpawnSelection<'a> {
    pub fork_turns: ForkTurns,
    pub model: Option<&'a str>,
    pub fallback_model: Option<&'a str>,
    pub caller_model_requested: bool,
    pub small_grade_unconfigured: bool,
}

pub(super) fn fixed_role_model(role: &AgentRole) -> Option<&str> {
    role.default_model.as_deref().map(str::trim).filter(|name| {
        !matches!(*name, "" | "@default" | "@small") && !name.eq_ignore_ascii_case("inherit")
    })
}

pub(super) fn route_token(route: &RouteSnapshot) -> String {
    if route.route_name.is_empty() {
        route.model_id.clone()
    } else {
        format!("{}/{}", route.route_name, route.model_id)
    }
}

pub(super) fn resolve_route<'a>(
    routes: &'a [RouteSnapshot],
    token: &str,
) -> Result<&'a RouteSnapshot, protocol::ModelTokenError> {
    protocol::resolve_model_identity(
        token,
        routes.iter().map(|r| r.route_name.as_str()),
        routes
            .iter()
            .map(|r| (r.route_name.as_str(), r.model_id.as_str(), r)),
    )
}

pub(super) fn resolve_route_preferring_provider<'a>(
    routes: &'a [RouteSnapshot],
    parent_provider: Option<&str>,
    token: &str,
) -> Result<&'a RouteSnapshot, protocol::ModelTokenError> {
    match resolve_route(routes, token) {
        Err(protocol::ModelTokenError::Ambiguous {
            token: tok,
            choices,
        }) => {
            if let Some(provider) = parent_provider.map(str::trim).filter(|p| !p.is_empty()) {
                let mut matching = routes
                    .iter()
                    .filter(|r| r.model_id == tok && r.route_name == provider);
                if let (Some(route), None) = (matching.next(), matching.next()) {
                    return Ok(route);
                }
            }
            Err(protocol::ModelTokenError::Ambiguous {
                token: tok,
                choices,
            })
        }
        other => other,
    }
}

impl SpawnModels {
    pub(crate) fn configured(small: &SmallModelRoute) -> Self {
        Self {
            small: match small {
                SmallModelRoute::Available(route) => Some(route_token(route)),
                _ => None,
            },
            requested: None,
        }
    }

    pub(crate) fn for_session(ctx: &crate::TurnCtx) -> Self {
        if ctx.bridge.agent_control().is_none() {
            return Self::default();
        }
        let small = ctx.aux_model.small_model();
        if let SmallModelRoute::Available(route) = &small {
            if ctx.aux_model.is_provider_disabled(&route.route_name)
                || !ctx
                    .sampler
                    .allows_child_model(&route.route_name, &route.model_id)
            {
                return Self::default();
            }
        }
        Self::configured(&small)
    }

    pub(crate) fn has_grades(&self) -> bool {
        self.small.is_some()
    }

    pub(crate) fn with_request(&self, requested: Option<Choice>) -> Self {
        Self {
            small: self.small.clone(),
            requested,
        }
    }

    pub(crate) fn select<'a>(
        &'a self,
        role: &AgentRole,
        fork: Option<ForkTurns>,
        grade: Option<&str>,
    ) -> Result<SpawnSelection<'a>, SubagentError> {
        let role_model = role.default_model.as_deref().map(str::trim);
        let fixed = fixed_role_model(role).is_some();
        let fallback_requested = self.requested.as_ref().and_then(|c| c.as_deref().ok());
        let requested = if fixed {
            None
        } else {
            self.requested
                .as_ref()
                .map(|choice| {
                    choice
                        .as_deref()
                        .map_err(|reason| SubagentError::InvalidArguments(reason.to_owned()))
                })
                .transpose()?
        };
        let fork_turns = fork.or(role.fork_turns).unwrap_or_else(|| {
            if requested.is_some() || fixed || role_model == Some("@small") {
                ForkTurns::None
            } else {
                ForkTurns::All
            }
        });
        if fork_turns == ForkTurns::All {
            if grade.is_some() || requested.is_some() {
                return Err(SubagentError::InvalidArguments(
                    "model cannot be passed when fork_turns is 'all'. Use fork_turns='none'."
                        .into(),
                ));
            }
            return Ok(SpawnSelection {
                fork_turns,
                model: None,
                fallback_model: None,
                caller_model_requested: false,
                small_grade_unconfigured: false,
            });
        }
        let caller_choice = match grade {
            Some(_) if self.small.is_none() => {
                return Err(SubagentError::InvalidArguments(
                    "No small model configured (model grades unavailable). Omit model, or configure one with /model --small <model>.".into(),
                ))
            }
            Some("small") => self.small.as_deref(),
            Some("default") | None => None,
            Some(_) => {
                return Err(SubagentError::InvalidArguments(
                    "unknown model grade. Use 'small', 'default', or omit model.".into(),
                ))
            }
        };
        // A pinned role is resolved by the route resolver. A caller-supplied grade
        // applies to unpinned roles directly, and acts as fallback if a fixed role model is missing.
        let model = match role_model {
            _ if fixed => None,
            _ if requested.is_some() => requested,
            Some("@small") => self.small.as_deref(),
            Some("@default") => None,
            _ => caller_choice,
        };
        let caller_model_requested =
            grade.is_some() || requested.is_some() || (fixed && fallback_requested.is_some());
        let fallback_model = if fixed {
            fallback_requested.or(caller_choice)
        } else {
            None
        };
        let small_grade_unconfigured =
            !fixed && requested.is_none() && role_model == Some("@small") && self.small.is_none();
        Ok(SpawnSelection {
            fork_turns,
            model,
            fallback_model,
            caller_model_requested,
            small_grade_unconfigured,
        })
    }
}
