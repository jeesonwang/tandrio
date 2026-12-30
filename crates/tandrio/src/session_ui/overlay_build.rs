use std::collections::{BTreeMap, HashSet};
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use mcp::McpServerInfo;
use protocol::{
    clamp_thinking_level, ApiBackend, AuthScheme, ConversationItem, SessionMetaItem, ThinkingLevel,
};
use shell::{
    clamp_retained_thinking, ProviderOrigin, RewindReport, SessionHandle, SmallModelRoute,
};
use skills::{SkillDiagnostic, SkillInfo};
use tokio::sync::oneshot;

use crate::config::{
    available_provider_count, catalog_is_implicit_only, load_catalog_for_display,
    load_process_catalog, resolve_model_token, resolve_model_token_preferring_provider,
    write_model_thinking_level, write_skills_disabled, write_small_model, ConfigDocument,
    ConfigSources, ConfigWriteError, CredentialPolicy, FollowUpBehavior, ModelCapabilities,
    ModelTokenError, ProcessEndpointInputs, ProviderCatalog, ProviderDefinition, ResolvedModel,
    DEFAULT_BASE_URL,
};
use crate::extensions_ui::{
    classify_skill_source, format_mcp_status, format_skills_status, mcp_tools_by_server,
};
#[cfg(test)]
use crate::permission_ui::InteractivePermission;
use crate::route_snapshots_from_catalog;
use crate::tui::{model_footer_label, model_status_label};
use crate::tui::{
    permission_label, shorten_cwd, skill_slash_entries, slash_commands, SystemKind, ToastKind,
};
use crate::ui::{
    McpsOverlayRow, McpsServerSnapshot, ModelPickerEntry, OverlayAck, OverlayCommand, OverlayKind,
    OverlayOpen, OverlayRefresh, PromptQueueView, RewindPick, RoleCatalogItem, SessionPickerEntry,
    SessionView, SkillsOverlayItem,
};

use super::runtime::{
    publish_model_footer, ResumeScanWorkerEvent, RouteMemory, RouteReceipt, SessionRuntime,
    StatusSnapshot,
};
use super::session_ops::{reject_rewind_message, session_busy};

#[cfg(test)]
mod subagent_refresh_tests;

pub(crate) fn normalize_user_title(text: &str) -> Option<String> {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!normalized.is_empty()).then(|| {
        normalized
            .chars()
            .take(chat::SESSION_PREVIEW_TITLE_CHARS)
            .collect()
    })
}

pub(crate) fn rename_overlay_from(path: &Path, items: &[ConversationItem]) -> String {
    chat::session_picker_title(path)
        .or_else(|| first_user_title_from_items(items))
        .unwrap_or_default()
}

pub(crate) fn first_user_title_from_items(items: &[ConversationItem]) -> Option<String> {
    items.iter().find_map(|item| {
        if item.is_environment_context() {
            return None;
        }
        let ConversationItem::User(user) = item else {
            return None;
        };
        normalize_user_title(&user.content)
            .or_else(|| (!user.images.is_empty()).then(|| "Untitled session".into()))
    })
}

pub(crate) fn resolve_parent_session_name(items: &[ConversationItem]) -> Option<String> {
    let mut explicit_title: Option<String> = None;
    let mut first_user_summary: Option<String> = None;
    for item in items {
        match item {
            ConversationItem::SessionMeta(meta) => {
                if meta.is_creation_source_only() {
                    continue;
                }
                if meta.manual {
                    explicit_title = meta
                        .title
                        .as_deref()
                        .map(str::trim)
                        .filter(|title| !title.is_empty())
                        .map(|title| {
                            title
                                .chars()
                                .take(chat::SESSION_PREVIEW_TITLE_CHARS)
                                .collect()
                        });
                } else if meta.title.is_none() {
                    explicit_title = None;
                }
            }
            ConversationItem::User(user)
                if !item.is_environment_context() && first_user_summary.is_none() =>
            {
                first_user_summary = normalize_user_title(&user.content);
            }
            _ => {}
        }
    }
    explicit_title.or(first_user_summary)
}

pub(crate) fn sync_changes_parent_name_from_items(
    items: &[ConversationItem],
    view: &mut dyn SessionView,
) {
    let name = resolve_parent_session_name(items);
    view.set_changes_parent_name(name.as_deref());
}

pub(crate) async fn sync_changes_parent_name(handle: &SessionHandle, view: &mut dyn SessionView) {
    if let Ok(items) = handle.items().await {
        sync_changes_parent_name_from_items(&items, view);
    }
}

pub(crate) async fn sync_changes_parent_name_for_prompt_started(
    handle: &SessionHandle,
    prompt_text: &str,
    view: &mut dyn SessionView,
) {
    let resolved = handle
        .items()
        .await
        .ok()
        .and_then(|items| resolve_parent_session_name(&items))
        .or_else(|| normalize_user_title(prompt_text));
    view.set_changes_parent_name(resolved.as_deref());
}

pub(crate) fn small_model_picker_token(
    catalog: &ProviderCatalog,
    route: &SmallModelRoute,
) -> Option<String> {
    let implicit = catalog_is_implicit_only(catalog);
    match route {
        SmallModelRoute::Available(snap) => {
            let provider = if snap.route_name.is_empty() {
                "default"
            } else {
                snap.route_name.as_str()
            };
            Some(model_footer_label(provider, &snap.model_id, implicit))
        }
        SmallModelRoute::UnavailableInConnection { provider, model } => {
            let provider = if provider.is_empty() {
                "default"
            } else {
                provider.as_str()
            };
            Some(model_footer_label(provider, model, implicit))
        }
        SmallModelRoute::Unconfigured => None,
    }
}

pub(crate) fn model_overlay_from(
    catalog: &ProviderCatalog,
    route_name: &str,
    model_id: &str,
    small_model: &SmallModelRoute,
) -> (String, Option<String>, Vec<ModelPickerEntry>) {
    let implicit = catalog_is_implicit_only(catalog);
    let current = model_footer_label(route_name, model_id, implicit);
    let small = small_model_picker_token(catalog, small_model);
    let mut entries = Vec::new();
    for provider in &catalog.providers {
        for model in &provider.models {
            entries.push(ModelPickerEntry {
                context_window: model.context_window,
                token: model_footer_label(&provider.route_name, &model.id, implicit),
                model_id: model.id.clone(),
                provider: if implicit {
                    String::new()
                } else {
                    provider.route_name.clone()
                },
                name: picker_name(model),
            });
        }
    }
    (current, small, entries)
}

fn picker_name(model: &ModelCapabilities) -> String {
    if model.name.is_empty() {
        model.id.clone()
    } else {
        model.name.clone()
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn status_overlay_from(
    model: &str,
    thinking: &str,
    input: &str,
    max_output: u32,
    bypass: bool,
    accept_edits: bool,
    auto_approve: bool,
    session_id: &str,
    cwd: &Path,
    home: Option<&Path>,
    base_url: &str,
    follow_up: FollowUpBehavior,
    small_model: &str,
    cache_enabled: bool,
) -> Vec<crate::ui::StatusLine> {
    vec![
        (crate::ui::StatusKey::Model, model.to_string()),
        (crate::ui::StatusKey::Thinking, thinking.to_string()),
        (crate::ui::StatusKey::Input, input.to_string()),
        (crate::ui::StatusKey::MaxOutput, max_output.to_string()),
        (
            crate::ui::StatusKey::Permission,
            permission_label(bypass, accept_edits, auto_approve).to_string(),
        ),
        (
            crate::ui::StatusKey::FollowUp,
            follow_up.as_str().to_string(),
        ),
        (crate::ui::StatusKey::Session, session_id.to_string()),
        (crate::ui::StatusKey::Cwd, shorten_cwd(cwd, home)),
        (crate::ui::StatusKey::Endpoint, status_endpoint(base_url)),
        (crate::ui::StatusKey::SmallModel, small_model.to_string()),
        (
            crate::ui::StatusKey::PromptCache,
            if cache_enabled { "on" } else { "off" }.to_owned(),
        ),
    ]
}

pub(crate) fn small_model_status_label(route: &SmallModelRoute) -> String {
    match route {
        SmallModelRoute::Available(snap) => {
            if snap.route_name.is_empty() {
                snap.model_id.clone()
            } else {
                format!("{}/{}", snap.route_name, snap.model_id)
            }
        }
        SmallModelRoute::UnavailableInConnection { provider, model } => {
            format!("{provider}/{model} (unavailable)")
        }
        SmallModelRoute::Unconfigured => "main (fallback) · /model --small <model>".to_string(),
    }
}

pub(crate) fn status_endpoint(base_url: &str) -> String {
    match url::Url::parse(base_url) {
        Ok(parsed) => parsed
            .host_str()
            .map(str::to_string)
            .unwrap_or_else(|| strip_url_userinfo(base_url)),
        Err(_) => strip_url_userinfo(base_url),
    }
}

pub(crate) fn strip_url_userinfo(raw: &str) -> String {
    let Some(scheme_end) = raw.find("://") else {
        return raw.to_string();
    };
    let rest_start = scheme_end + 3;
    let rest = &raw[rest_start..];
    let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..host_end];
    match authority.rfind('@') {
        Some(at) => format!(
            "{}{}{}",
            &raw[..rest_start],
            &authority[at + 1..],
            &rest[host_end..]
        ),
        None => raw.to_string(),
    }
}

pub(crate) fn copy_overlay_from_items(items: &[ConversationItem]) -> Option<Vec<String>> {
    let items: Vec<String> = items
        .iter()
        .rev()
        .filter_map(|item| match item {
            ConversationItem::Assistant(assistant) if !assistant.content.trim().is_empty() => {
                Some(assistant.content.clone())
            }
            _ => None,
        })
        .collect();
    if items.is_empty() {
        None
    } else {
        Some(items)
    }
}

const REWIND_PREVIEW_MAX_CHARS: usize = 60;

pub fn rewind_preview(content: &str) -> String {
    let first = content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if first.is_empty() {
        return "(no preview)".into();
    }
    if first.chars().count() > REWIND_PREVIEW_MAX_CHARS {
        let truncated: String = first
            .chars()
            .take(REWIND_PREVIEW_MAX_CHARS.saturating_sub(1))
            .collect();
        format!("{truncated}\u{2026}")
    } else {
        first.to_string()
    }
}

pub fn rewind_picks_from_items(items: &[ConversationItem]) -> Vec<RewindPick> {
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::User(_) if item.is_environment_context() => None,
            ConversationItem::User(user) => Some(RewindPick {
                prompt_index: user.prompt_index?,
                preview: rewind_preview(&user.content),
            }),
            ConversationItem::SessionMeta(_) => None,
            _ => None,
        })
        .collect()
}

pub(crate) async fn handle_copy_command(handle: &SessionHandle, view: &mut dyn SessionView) {
    let items = match handle.items().await {
        Ok(items) => items,
        Err(err) => {
            session_operation_error(view, &format!("cannot load replies: {err}"));
            return;
        }
    };
    show_copy_overlay(view, copy_overlay_from_items(&items).unwrap_or_default());
}

fn show_copy_overlay(view: &mut dyn SessionView, items: Vec<String>) {
    let newest = items.first().cloned();
    if view.overlay(OverlayCommand::Open(OverlayOpen::Copy { items })) == OverlayAck::Unhosted {
        match newest {
            Some(text) => crate::tui::copy_text_best_effort(text),
            None => view.system("no assistant reply to copy", SystemKind::Info),
        }
    }
}

pub(crate) async fn handle_subagent_copy_command(
    handle: &SessionHandle,
    session_id: &str,
    agent_path: &str,
    last_only: bool,
    view: &mut dyn SessionView,
) {
    let result = async {
        let target = if session_id.is_empty() {
            agent_path.to_owned()
        } else {
            handle
                .agent_snapshots()
                .await
                .map_err(|err| err.to_string())?
                .into_iter()
                .find(|row| row.session_id == session_id)
                .map(|row| row.canonical_path)
                .ok_or("subagent no longer available")?
        };
        handle
            .agent_control()
            .ok_or("subagents unavailable")?
            .read_transcript(&target)
            .map_err(|err| err.to_string())
    }
    .await;
    let items = match result {
        Ok(items) => items,
        Err(err) => {
            session_operation_error(view, &format!("cannot load subagent replies: {err}"));
            return;
        }
    };
    let mut replies = copy_overlay_from_items(&items).unwrap_or_default();
    if last_only {
        replies.truncate(1);
    }
    show_copy_overlay(view, replies);
}

pub(crate) async fn open_subagents_overlay_or_text(
    handle: &SessionHandle,
    view: &mut dyn SessionView,
) {
    if view.overlay(OverlayCommand::Open(OverlayOpen::Subagents)) == OverlayAck::Unhosted {
        match handle.agent_snapshots().await {
            Ok(agents) => {
                let children: Vec<_> = agents
                    .into_iter()
                    .filter(|agent| agent.canonical_path != "/root")
                    .collect();
                if children.is_empty() {
                    view.system("no subagents", SystemKind::Info);
                } else {
                    let summary = children
                        .into_iter()
                        .map(|agent| {
                            format!(
                                "{} {:?} resident={} resumable={}",
                                agent.canonical_path, agent.status, agent.resident, agent.resumable
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    view.system(&summary, SystemKind::Info);
                }
            }
            Err(error) => view.system(
                &format!("subagents unavailable: {error}"),
                SystemKind::Error,
            ),
        }
    }
}

pub(crate) fn open_agents_overlay_or_text(handle: &SessionHandle, view: &mut dyn SessionView) {
    let roles = {
        let catalog_lock = handle.role_catalog();
        let catalog = catalog_lock.read().unwrap_or_else(|p| p.into_inner());
        let mut roles = catalog.roles();
        roles.sort_by(|a, b| a.name.cmp(&b.name));
        roles
            .into_iter()
            .map(|role| RoleCatalogItem::from_role(role, catalog.source(&role.name)))
            .collect::<Vec<_>>()
    };
    let summary = if roles.is_empty() {
        "No agent roles".into()
    } else {
        roles
            .iter()
            .map(|role| {
                let label = RoleCatalogItem::source_label(role.source_kind).to_ascii_lowercase();
                let location = tools::sanitize_display_text(&role.source_location);
                let prefix = format!("{} [{label}: {location}]", role.name);
                let description = role.description.trim();
                if description.is_empty() {
                    prefix
                } else {
                    format!("{prefix} — {description}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    if view.overlay(OverlayCommand::Open(OverlayOpen::Agents { roles })) == OverlayAck::Unhosted {
        view.system(&summary, SystemKind::Info);
    }
}

pub(crate) fn handle_status_command_with_flags(
    handle: &SessionHandle,
    requested: shell::PermissionMode,
    trust: shell::WorkspaceTrust,
    snapshot: &StatusSnapshot,
    follow_up: FollowUpBehavior,
    view: &mut dyn SessionView,
) {
    let thinking =
        thinking_status_label(snapshot.reasoning, snapshot.thinking, snapshot.effort_auto);
    let input = input_status_label(snapshot.accepts_images);
    let small_model = small_model_status_label(&snapshot.small_model);
    let active = requested.effective_for_trust(trust);
    let permission_flags = active.flags();
    let mut lines = status_overlay_from(
        &snapshot.model,
        &thinking,
        input,
        snapshot.max_completion_tokens,
        permission_flags.0,
        permission_flags.1,
        permission_flags.2,
        &handle.session_id(),
        &handle.cwd(),
        dirs::home_dir().as_deref(),
        &snapshot.base_url,
        follow_up,
        &small_model,
        snapshot.prompt_cache_enabled,
    );
    if let Some(index) = lines
        .iter()
        .position(|(name, _)| *name == crate::ui::StatusKey::Permission)
    {
        let level = match trust {
            shell::WorkspaceTrust::Trusted => "trusted",
            shell::WorkspaceTrust::Untrusted => "untrusted",
            shell::WorkspaceTrust::Unknown => "unknown",
        };
        lines.insert(index + 1, (crate::ui::StatusKey::Trust, level.into()));
        if active != requested {
            lines.insert(
                index + 1,
                (
                    crate::ui::StatusKey::Requested,
                    requested.as_slash_str().into(),
                ),
            );
        }
    }
    if view.overlay(OverlayCommand::Open(OverlayOpen::Status {
        lines: lines.clone(),
    })) == OverlayAck::Unhosted
    {
        for (label, value) in &lines {
            view.system(&format!("{}  {value}", label.as_str()), SystemKind::Info);
        }
    }
}

pub(crate) fn show_context_report(
    result: Result<shell::ContextReport, String>,
    view: &mut dyn SessionView,
) {
    let report = match result {
        Ok(report) => report,
        Err(error) => {
            session_operation_error(
                view,
                &format!(
                    "context usage query failed: {error}. Retry /context after the current turn."
                ),
            );
            return;
        }
    };
    if !report.available() {
        let message = shell::CONTEXT_UNAVAILABLE;
        if view.hosts_overlays() {
            view.toast(message, Duration::from_secs(4), ToastKind::Danger);
        } else {
            view.system(message, SystemKind::Error);
        }
        return;
    }
    let report = std::sync::Arc::new(report);
    let ack = view.overlay(OverlayCommand::Open(OverlayOpen::Context {
        report: report.clone(),
    }));
    if ack == OverlayAck::Unhosted {
        match report.plain_text(None) {
            Ok(text) => view.system(&text, SystemKind::Info),
            Err(error) => session_operation_error(
                view,
                &format!(
                    "context usage unavailable: {error}. Retry /context after the current turn."
                ),
            ),
        }
    }
}

pub(crate) fn current_only_catalog(current_model: &str) -> ProviderCatalog {
    let mut catalog = ProviderCatalog {
        prompt_cache_enabled: true,
        providers: vec![ProviderDefinition {
            prompt_cache_overrides: Default::default(),
            route_name: "default".into(),
            api: ApiBackend::ChatCompletions,
            base_url: DEFAULT_BASE_URL.into(),
            auth: AuthScheme::None,
            api_key: None,
            headers: Vec::new(),
            query_params: Vec::new(),
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            include_stream_options: true,
            models: vec![ModelCapabilities {
                prompt_cache: Default::default(),
                prompt_cache_overrides: Default::default(),
                id: current_model.to_string(),
                name: current_model.to_string(),
                headers: Vec::new(),
                context_window: None,
                max_completion_tokens: None,
                parallel_tool_calls: None,
                accepts_images: true,
                reasoning: false,
                startup_thinking: None,
                thinking_map: BTreeMap::new(),
            }],
        }],
        warnings: Vec::new(),
        default_thinking_level: ThinkingLevel::Medium,
        implicit_context_window: None,
        implicit_max_completion_tokens: None,
    };
    crate::config::resolve_catalog_cache(&mut catalog);
    catalog
}

pub(crate) fn thinking_status_label(
    reasoning: bool,
    level: Option<ThinkingLevel>,
    effort_auto: bool,
) -> String {
    if !reasoning {
        return "unsupported".into();
    }
    if effort_auto {
        return match level {
            Some(base) => format!("auto (base: {})", base.as_str()),
            None => "auto".into(),
        };
    }
    level
        .map(|level| level.as_str().to_string())
        .unwrap_or_else(|| "unsupported".into())
}

pub(crate) fn input_status_label(accepts_images: bool) -> &'static str {
    if accepts_images {
        "text, image"
    } else {
        "text"
    }
}

fn offered_effort(map: &BTreeMap<ThinkingLevel, String>) -> String {
    ThinkingLevel::ORDER
        .iter()
        .filter(|level| map.contains_key(level))
        .map(|level| level.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn unknown_effort_message(raw: &str, map: &BTreeMap<ThinkingLevel, String>) -> String {
    let offered = offered_effort(map);
    if offered.is_empty() {
        format!("unknown effort: {raw} (auto). Use auto.")
    } else {
        format!("unknown effort: {raw} ({offered}, auto). Choose one of the listed levels.")
    }
}

fn effort_levels(map: &BTreeMap<ThinkingLevel, String>) -> Vec<String> {
    ThinkingLevel::ORDER
        .iter()
        .filter(|level| map.contains_key(level))
        .map(|level| level.as_str().to_string())
        .collect()
}

fn thinking_after_switch(
    model: &ModelCapabilities,
    default_level: ThinkingLevel,
) -> Option<ThinkingLevel> {
    if !model.reasoning {
        return None;
    }
    let requested = match model.startup_thinking {
        Some(level) => level,
        None => default_level,
    };
    let available: Vec<ThinkingLevel> = model.thinking_map.keys().copied().collect();
    clamp_thinking_level(requested, &available)
}

fn preserve_startup_windows(
    routes: &mut [shell::RouteSnapshot],
    startup: &shell::RouteSnapshot,
    inputs: &ProcessEndpointInputs,
) {
    let Some(route) = routes
        .iter_mut()
        .find(|route| route.route_name == startup.route_name && route.model_id == startup.model_id)
    else {
        return;
    };
    if let Some(context) = inputs
        .cli_context_window
        .filter(|value| *value > 0)
        .or(inputs.env_context_window.filter(|value| *value > 0))
    {
        route.endpoint.context_window = context;
        route.endpoint.context_window_overridden = true;
    }
    if let Some(max_tokens) = inputs
        .cli_max_completion_tokens
        .filter(|value| *value > 0)
        .or(inputs.env_max_completion_tokens.filter(|value| *value > 0))
    {
        route.endpoint.max_completion_tokens = max_tokens;
        route.endpoint.max_completion_tokens_overridden = true;
    }
}

fn refresh_status_windows(
    routes: &[shell::RouteSnapshot],
    status: &mut StatusSnapshot,
    route_name: &str,
    model_id: &str,
) {
    let Some(route) = routes
        .iter()
        .find(|route| route.route_name == route_name && route.model_id == model_id)
    else {
        return;
    };
    status.context_window = route
        .endpoint
        .context_window_overridden
        .then_some(route.endpoint.context_window)
        .filter(|&value| value > 0);
    status.max_completion_tokens = route.endpoint.max_completion_tokens;
    status.base_url = route.endpoint.base_url.clone();
    status.prompt_cache_enabled = route.endpoint.prompt_cache.enabled;
    status.accepts_images = route.endpoint.accepts_images;
}

pub(crate) fn model_notice(view: &mut dyn SessionView, text: &str) {
    if view.hosts_overlays() {
        view.toast(text, Duration::from_secs(2), ToastKind::Danger);
    } else {
        view.system(text, SystemKind::Error);
    }
}

pub(crate) fn ephemeral_info(view: &mut dyn SessionView, text: &str, kind: ToastKind) {
    if view.hosts_overlays() {
        view.toast(text, Duration::from_secs(2), kind);
    } else {
        view.system(text, SystemKind::Info);
    }
}

pub(crate) fn session_operation_error(view: &mut dyn SessionView, text: &str) {
    if view.hosts_overlays() {
        view.toast(text, Duration::from_secs(4), ToastKind::Danger);
    } else {
        view.system(text, SystemKind::Error);
    }
}

pub(super) struct ReloadedCatalog {
    small_model: Option<SmallModelRoute>,
    catalog: ProviderCatalog,
    origins: BTreeMap<String, ProviderOrigin>,
    pub(super) preserved_endpoint: Option<sampler::EndpointUpdate>,
}

#[cfg(test)]
pub(crate) fn reload_model_catalog(
    path: Option<&Path>,
    current_model: &str,
    catalog: &mut ProviderCatalog,
    inputs: &ProcessEndpointInputs,
    view: &mut dyn SessionView,
) -> bool {
    let mut shown_warnings = HashSet::new();
    let Some(loaded) = reload_model_catalog_with_origins(
        path,
        current_model,
        catalog,
        inputs,
        None,
        &mut shown_warnings,
        view,
    ) else {
        return false;
    };
    *catalog = loaded.catalog;
    true
}

pub(super) fn reload_model_catalog_with_origins(
    path: Option<&Path>,
    current_model: &str,
    catalog: &mut ProviderCatalog,
    inputs: &ProcessEndpointInputs,
    active: Option<&shell::RouteSnapshot>,
    shown_warnings: &mut HashSet<String>,
    view: &mut dyn SessionView,
) -> Option<ReloadedCatalog> {
    let cli = inputs.cli();
    let env = inputs.env();
    let current_only = || {
        // Missing/deleted config keeps the one-model picker, using the running
        // route's effective endpoint and credentials when one exists.
        let mut cli = cli.clone();
        cli.model = Some(current_model.to_owned());
        let mut fallback = current_only_catalog(current_model);
        let mut preserved = None;
        if let Some(route) = active {
            let e = &route.endpoint;
            fallback.prompt_cache_enabled = catalog.prompt_cache_enabled;
            let p = &mut fallback.providers[0];
            p.route_name = route.route_name.clone();
            if p.route_name.is_empty() {
                p.route_name = "default".into();
            }
            p.api = e.api_backend;
            p.base_url.clone_from(&e.base_url);
            p.api_key.clone_from(&e.api_key);
            p.auth = e.auth_scheme;
            p.headers.clone_from(&e.headers);
            p.query_params.clone_from(&e.query_params);
            p.model_discovery = e.model_discovery;
            p.models_url.clone_from(&e.models_url);
            p.models_inherit_request_config = e.models_inherit_request_config;
            p.include_stream_options = e.include_stream_options;
            let m = &mut p.models[0];
            m.prompt_cache_overrides = e.prompt_cache_overrides.clone();
            m.prompt_cache = e.prompt_cache.clone();
            m.accepts_images = e.accepts_images;
            m.reasoning = route.reasoning;
            m.startup_thinking = route.startup_thinking;
            m.thinking_map.clone_from(&route.thinking_map);
            m.context_window = e.context_window_overridden.then_some(e.context_window);
            m.max_completion_tokens = e
                .max_completion_tokens_overridden
                .then_some(e.max_completion_tokens);
            m.parallel_tool_calls = route.parallel_tool_calls;
            preserved = Some(e.clone());
        } else if let Ok(loaded) = load_process_catalog(None, &cli, &env) {
            fallback = loaded;
        }
        let catalog = fallback;
        let origins = ConfigSources::ephemeral_provider_origins(&catalog);
        (catalog, origins, preserved, None)
    };
    let loaded = match path {
        None => Ok(current_only()),
        Some(path) => match std::fs::read_to_string(path) {
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(current_only()),
            Err(err) => Err(format!(
                "{}: {err}. Check the file path and read permissions.",
                path.display()
            )),
            Ok(text) => ConfigDocument::parse_with_path(Some(&text), Some(path))
                .map_err(crate::config::LoadError::from)
                .and_then(|doc| {
                    let mut catalog = load_catalog_for_display(
                        &doc,
                        &cli,
                        &env,
                        CredentialPolicy::RequireCredentials,
                        None,
                    )?;
                    let origins =
                        ConfigSources::new(&doc).provider_origins(Some(path), &catalog, &env, &cli);
                    let small_model = crate::config::resolve_small_model(
                        doc.values()?.get("small_model").cloned(),
                        &mut catalog,
                    )
                    .map_or(SmallModelRoute::Unconfigured, SmallModelRoute::Available);
                    Ok((catalog, origins, None, Some(small_model)))
                })
                .map_err(|err| err.to_string()),
        },
    };
    match loaded {
        Ok((loaded, origins, preserved_endpoint, small_model)) => {
            for warning in &loaded.warnings {
                if shown_warnings.insert(warning.clone()) {
                    model_notice(view, &crate::config::catalog_warning(warning));
                }
            }
            Some(ReloadedCatalog {
                small_model,
                catalog: loaded,
                origins,
                preserved_endpoint,
            })
        }
        Err(err) => {
            model_notice(view, &err);
            if catalog.providers.is_empty() {
                *catalog = current_only_catalog(current_model);
            }
            None
        }
    }
}

pub(crate) fn dump_model_catalog(
    view: &mut dyn SessionView,
    current: &str,
    small: Option<&str>,
    entries: &[ModelPickerEntry],
) {
    let mut current_name = None;
    for entry in entries {
        let marker = if entry.token == current { "› " } else { "  " };
        let mut line = format!("{marker}{}", entry.model_id);
        if !entry.provider.is_empty() {
            line.push_str(&format!(" [{}]", entry.provider));
        }
        if small == Some(entry.token.as_str()) {
            line.push_str(" [small]");
        }
        view.system(&line, SystemKind::Info);
        if entry.token == current {
            current_name = Some(entry.name.clone());
        }
    }
    if let Some(name) = current_name {
        view.system("", SystemKind::Info);
        view.system(&format!("  Model Name: {name}"), SystemKind::Info);
    }
    if let Some(small_token) = small {
        view.system(&format!("  Small Model: {small_token}"), SystemKind::Info);
    }
}

fn display_model_label(catalog: &ProviderCatalog, route_name: &str, model_id: &str) -> String {
    model_status_label(model_id, route_name, available_provider_count(catalog))
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_model_command(
    handle: &SessionHandle,
    id: Option<String>,
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &Option<crate::session_ui::runtime::RewindOperation>,
    skills_rx: &Option<oneshot::Receiver<Result<(), String>>>,
    reload_rx: &Option<oneshot::Receiver<Result<String, String>>>,
    config_path: Option<&Path>,
    catalog: &mut ProviderCatalog,
    memory: &mut RouteMemory,
    status: &mut StatusSnapshot,
    view: &mut dyn SessionView,
) {
    let mut shown_warnings = HashSet::new();
    let mut request_sequence = 0;
    if let Some(mut pending) = start_model_switch(
        handle,
        id.map(ModelTarget::Command),
        &None,
        queue,
        compact_rx,
        rewind_rx,
        skills_rx,
        reload_rx,
        config_path,
        catalog,
        &mut shown_warnings,
        memory,
        status,
        &mut request_sequence,
        view,
    )
    .await
    {
        let res = (&mut pending.rx).await;
        let committed = if matches!(res, Ok(Ok(_))) {
            handle.config_snapshot().await.ok()
        } else {
            None
        };
        let mut images_omitted_noted = false;
        finish_route_receipt(
            pending,
            res,
            catalog,
            memory,
            status,
            &mut images_omitted_noted,
            view,
            committed.as_ref(),
            None,
        );
    }
}

enum CatalogRefresh {
    Reload,
    Picker,
}

/// Publish the picker and child routes only after the session accepts the catalog.
/// The active endpoint is bound separately by a confirmed model switch.
#[allow(clippy::too_many_arguments)]
async fn refresh_model_routes<'a>(
    purpose: CatalogRefresh,
    handle: &SessionHandle,
    config_path: Option<&Path>,
    catalog: &'a mut ProviderCatalog,
    shown_warnings: &mut HashSet<String>,
    memory: &RouteMemory,
    status: &mut StatusSnapshot,
    view: &mut dyn SessionView,
) -> Option<(&'a ModelCapabilities, Option<SmallModelRoute>)> {
    let inputs = &memory.endpoint_inputs;
    let reloaded = reload_model_catalog_with_origins(
        config_path,
        &status.model_id,
        catalog,
        inputs,
        Some(&memory.configuration_for_call(false).chosen),
        shown_warnings,
        view,
    )?;
    let mut routes = route_snapshots_from_catalog(&reloaded.catalog);
    // Replacing the actor catalog also rebinds its auxiliary route. Reject
    // an unusable reload before either route changes. The picker must still
    // be able to offer replacements for a model removed from the file.
    if matches!(purpose, CatalogRefresh::Reload)
        && !routes
            .iter()
            .any(|route| route.route_name == status.route_name && route.model_id == status.model_id)
    {
        model_notice(
            view,
            "current model missing. Use /model to select another model.",
        );
        return None;
    }
    // A missing file projects the active route, including session-only fields.
    if let (Some(endpoint), Some(route)) = (reloaded.preserved_endpoint, routes.first_mut()) {
        route.endpoint = endpoint;
    }
    preserve_startup_windows(&mut routes, &memory.startup, inputs);
    let default_level = reloaded.catalog.default_thinking_level;
    let cache_enabled = reloaded.catalog.prompt_cache_enabled;
    if let Err(err) = handle
        .replace_routes_with_provider_origins(
            routes.clone(),
            default_level,
            memory.route_catalog_origins(reloaded.origins.clone(), None, Some(cache_enabled)),
        )
        .await
    {
        model_notice(
            view,
            &format!(
                "failed to update routes: {err}. Check the providers in config.toml and retry."
            ),
        );
        return None;
    }
    *catalog = reloaded.catalog;
    sampler::invalidate_header_commands();
    memory.set_catalog_with_provider_origins(
        routes,
        default_level,
        reloaded.origins,
        cache_enabled,
    );
    status.prompt_cache_enabled = memory
        .configuration_for_call(false)
        .chosen
        .endpoint
        .prompt_cache
        .enabled;
    publish_model_footer(view, status, catalog);
    status.model = display_model_label(catalog, &status.route_name, &status.model_id);
    let current = catalog
        .providers
        .iter()
        .find(|provider| provider.route_name == status.route_name)
        .and_then(|provider| {
            provider
                .models
                .iter()
                .find(|model| model.id == status.model_id)
        });
    if current.is_none() {
        model_notice(
            view,
            "current model missing. Use /model to select another model.",
        );
    }
    current.map(|model| (model, reloaded.small_model))
}

impl SessionRuntime {
    pub(super) async fn finish_resources_reload(
        &mut self,
        summary: String,
        view: &mut dyn SessionView,
    ) {
        let Some(path) = self.config_path.as_deref() else {
            ephemeral_info(view, &summary, ToastKind::Info);
            return;
        };
        if matches!(tokio::fs::try_exists(path).await, Ok(false)) {
            ephemeral_info(view, &summary, ToastKind::Info);
            return;
        }
        // A prompt submitted during the resource scan can already be running.
        if session_busy(
            &self.queue,
            &self.compact_rx,
            &self.rewind_rx,
            &self.route_receipt,
        ) {
            session_operation_error(
                view,
                "Session busy. Retry /reload to apply provider changes.",
            );
            return;
        }
        let Some((model, small_model)) = refresh_model_routes(
            CatalogRefresh::Reload,
            &self.handle,
            Some(path),
            &mut self.catalog,
            &mut self.shown_config_warnings,
            &self.route_memory,
            &mut self.status,
            view,
        )
        .await
        else {
            return;
        };

        // Keep the exact session selection even if the startup model changed.
        let resolved = ResolvedModel {
            route_name: self.status.route_name.clone(),
            model: model.clone(),
        };
        self.route_request_sequence += 1;
        self.route_receipt = submit_model_switch(
            &self.handle,
            resolved,
            &self.route_memory,
            &self.status,
            Some(summary),
            self.route_request_sequence,
            view,
        );
        if let Some(receipt) = &mut self.route_receipt {
            receipt.reload_small_model = small_model.map(Box::new);
        }
        self.route_input_replay_cancelled = false;
    }
}

pub(crate) enum ModelTarget {
    Command(String),
    Picker(String),
}

impl ModelTarget {
    fn resolve(
        self,
        catalog: &ProviderCatalog,
        preferred: Option<&str>,
    ) -> Result<ResolvedModel, ModelTokenError> {
        match self {
            Self::Command(token) => {
                resolve_model_token_preferring_provider(catalog, preferred, &token)
            }
            Self::Picker(token) => {
                // A removed provider must not turn a qualified selection into a bare ID.
                let known_provider = token.split_once('/').is_some_and(|(provider, _)| {
                    catalog.providers.iter().any(|p| p.route_name == provider)
                });
                if !known_provider {
                    return Err(ModelTokenError::Unknown { token });
                }
                resolve_model_token(catalog, &token)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_model_switch(
    handle: &SessionHandle,
    id: Option<ModelTarget>,
    route_receipt: &Option<RouteReceipt>,
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &Option<crate::session_ui::runtime::RewindOperation>,
    skills_rx: &Option<oneshot::Receiver<Result<(), String>>>,
    reload_rx: &Option<oneshot::Receiver<Result<String, String>>>,
    config_path: Option<&Path>,
    catalog: &mut ProviderCatalog,
    shown_warnings: &mut HashSet<String>,
    memory: &mut RouteMemory,
    status: &mut StatusSnapshot,
    request_sequence: &mut u64,
    view: &mut dyn SessionView,
) -> Option<RouteReceipt> {
    if route_receipt.is_some() {
        model_notice(
            view,
            "Model switch already in progress. Wait for it to finish and try again.",
        );
        return None;
    }
    let Some(id) = id else {
        refresh_model_routes(
            CatalogRefresh::Picker,
            handle,
            config_path,
            catalog,
            shown_warnings,
            memory,
            status,
            view,
        )
        .await;
        let (current, small, entries) = model_overlay_from(
            catalog,
            &status.route_name,
            &status.model_id,
            &status.small_model,
        );
        if view.overlay(OverlayCommand::Open(OverlayOpen::Model {
            current: current.clone(),
            small: small.clone(),
            entries: entries.clone(),
        })) == OverlayAck::Unhosted
        {
            dump_model_catalog(view, &current, small.as_deref(), &entries);
        }
        return None;
    };
    let resolved = match id.resolve(catalog, None) {
        Ok(resolved) => resolved,
        Err(ModelTokenError::Unknown { token }) if token_is_current_session(&token, status) => {
            let _ = view.overlay(OverlayCommand::Close(OverlayKind::Model));
            return None;
        }
        Err(ModelTokenError::Unknown { .. }) => {
            model_notice(
                view,
                "unknown model. Use /model to select a configured model.",
            );
            return None;
        }
        Err(ModelTokenError::Ambiguous { token, choices }) => {
            model_notice(
                view,
                &format!(
                    "ambiguous model: {token} ({}). Specify one of these provider/model pairs.",
                    choices.join(", ")
                ),
            );
            return None;
        }
    };
    if session_busy(queue, compact_rx, rewind_rx, route_receipt)
        || skills_rx.is_some()
        || reload_rx.is_some()
    {
        if status.route_name == resolved.route_name && status.model_id == resolved.model.id {
            let _ = view.overlay(OverlayCommand::Close(OverlayKind::Model));
        } else {
            model_notice(
                view,
                "Session busy. Wait for the current operation to finish and retry.",
            );
        }
        return None;
    }
    *request_sequence += 1;
    submit_model_switch(
        handle,
        resolved,
        memory,
        status,
        None,
        *request_sequence,
        view,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_small_model_command(
    handle: &SessionHandle,
    target: Option<ModelTarget>,
    route_receipt: &Option<RouteReceipt>,
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &Option<crate::session_ui::runtime::RewindOperation>,
    skills_rx: &Option<oneshot::Receiver<Result<(), String>>>,
    reload_rx: &Option<oneshot::Receiver<Result<String, String>>>,
    config_path: Option<&Path>,
    catalog: &mut ProviderCatalog,
    shown_warnings: &mut HashSet<String>,
    memory: &mut RouteMemory,
    status: &mut StatusSnapshot,
    view: &mut dyn SessionView,
) {
    if route_receipt.is_some() {
        model_notice(
            view,
            "Model switch already in progress. Wait for it to finish and try again.",
        );
        return;
    }
    let Some(token) = target else {
        if let Some(path) = config_path {
            if let Err(err) = write_small_model(path, None) {
                model_notice(view, &format!("failed to clear small model: {err}. Check write access to config.toml and retry."));
                return;
            }
        }
        if let Err(err) = handle.set_small_model(SmallModelRoute::Unconfigured).await {
            model_notice(view, &format!("failed to clear small model: {err}. Check write access to config.toml and retry."));
            return;
        }
        memory.set_small_model(SmallModelRoute::Unconfigured);
        status.small_model = SmallModelRoute::Unconfigured;
        let (current, small, entries) = model_overlay_from(
            catalog,
            &status.route_name,
            &status.model_id,
            &status.small_model,
        );
        let _ = view.overlay(OverlayCommand::Refresh(OverlayRefresh::Model {
            current,
            small,
            entries,
        }));
        ephemeral_info(view, "small model cleared", ToastKind::Info);
        return;
    };
    let busy = session_busy(queue, compact_rx, rewind_rx, route_receipt)
        || skills_rx.is_some()
        || reload_rx.is_some();
    if !busy && config_path.is_some_and(Path::exists) {
        let _ = refresh_model_routes(
            CatalogRefresh::Picker,
            handle,
            config_path,
            catalog,
            shown_warnings,
            memory,
            status,
            view,
        )
        .await;
    }
    let parent_provider = if status.route_name.is_empty() {
        "default"
    } else {
        status.route_name.as_str()
    };
    let resolved = match token.resolve(catalog, Some(parent_provider)) {
        Ok(resolved) => resolved,
        Err(ModelTokenError::Unknown { token }) => {
            model_notice(
                view,
                &format!("unknown model: {token}. Use /model to select a configured model."),
            );
            return;
        }
        Err(ModelTokenError::Ambiguous { token, choices }) => {
            model_notice(
                view,
                &format!(
                    "ambiguous model: {token} ({}). Specify one of these provider/model pairs.",
                    choices.join(", ")
                ),
            );
            return;
        }
    };
    let snapshot = memory
        .routes()
        .into_iter()
        .find(|route| {
            let route_name = if route.route_name.is_empty() {
                "default"
            } else {
                route.route_name.as_str()
            };
            route_name == resolved.route_name && route.model_id == resolved.model.id
        })
        .or_else(|| {
            catalog
                .providers
                .iter()
                .find(|provider| provider.route_name == resolved.route_name)
                .map(|provider| crate::route_snapshot_for_model(catalog, provider, &resolved.model))
        });
    let Some(snapshot) = snapshot else {
        model_notice(
            view,
            "unknown model. Use /model to select a configured model.",
        );
        return;
    };
    if let Some(path) = config_path {
        if let Err(err) = write_small_model(path, Some((&resolved.route_name, &resolved.model.id)))
        {
            model_notice(view, &format!("failed to save small model: {err}. Check write access to config.toml and retry."));
            return;
        }
    }
    let next_route = SmallModelRoute::Available(snapshot);
    if let Err(err) = handle.set_small_model(next_route.clone()).await {
        model_notice(
            view,
            &format!("failed to update small model: {err}. Check the configured model and retry."),
        );
        return;
    }
    memory.set_small_model(next_route.clone());
    status.small_model = next_route;
    let (current, small, entries) = model_overlay_from(
        catalog,
        &status.route_name,
        &status.model_id,
        &status.small_model,
    );
    let _ = view.overlay(OverlayCommand::Refresh(OverlayRefresh::Model {
        current,
        small,
        entries,
    }));
    let label = model_footer_label(
        &resolved.route_name,
        &resolved.model.id,
        catalog_is_implicit_only(catalog),
    );
    ephemeral_info(view, &format!("small model: {label}"), ToastKind::Info);
}

fn submit_model_switch(
    handle: &SessionHandle,
    resolved: ResolvedModel,
    memory: &RouteMemory,
    status: &StatusSnapshot,
    reload_summary: Option<String>,
    request_sequence: u64,
    view: &mut dyn SessionView,
) -> Option<RouteReceipt> {
    let same = status.route_name == resolved.route_name && status.model_id == resolved.model.id;
    let routes = memory.routes();
    let current_endpoint = memory
        .live
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .endpoint
        .clone();
    let matched = routes.iter().find(|route| {
        route.route_name == resolved.route_name && route.model_id == resolved.model.id
    });
    let endpoint_changed =
        matched.is_some_and(|route| session_endpoint_changed(&current_endpoint, &route.endpoint));
    let rx = match handle.start_set_route(resolved.route_name.clone(), resolved.model.id.clone()) {
        Ok(rx) => rx,
        Err(err) => {
            session_operation_error(view, &err);
            return None;
        }
    };
    Some(RouteReceipt {
        resolved,
        same,
        endpoint_changed,
        matched_route: matched.cloned(),
        reload_summary,
        reload_small_model: None,
        rx,
        health: None,
        session_id: handle.session_id(),
        request_sequence,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_route_receipt(
    pending: RouteReceipt,
    res: Result<Result<shell::RouteChange, String>, oneshot::error::RecvError>,
    catalog: &ProviderCatalog,
    memory: &RouteMemory,
    status: &mut StatusSnapshot,
    images_omitted_noted: &mut bool,
    view: &mut dyn SessionView,
    committed: Option<&shell::CommittedConfig>,
    config_error: Option<&str>,
) {
    let routes = memory.routes();
    finish_route_receipt_with_routes(
        pending,
        res,
        catalog,
        &routes,
        memory,
        status,
        images_omitted_noted,
        view,
        committed,
        config_error,
    );
}

#[allow(clippy::too_many_arguments)]
fn finish_route_receipt_with_routes(
    pending: RouteReceipt,
    res: Result<Result<shell::RouteChange, String>, oneshot::error::RecvError>,
    catalog: &ProviderCatalog,
    routes: &[shell::RouteSnapshot],
    memory: &RouteMemory,
    status: &mut StatusSnapshot,
    images_omitted_noted: &mut bool,
    view: &mut dyn SessionView,
    committed: Option<&shell::CommittedConfig>,
    config_error: Option<&str>,
) {
    let changed = match res {
        Ok(Ok(shell::RouteChange::Changed)) => true,
        Ok(Ok(shell::RouteChange::Unchanged)) => false,
        Ok(Err(err)) => {
            session_operation_error(
                view,
                &format!("model route change failed: {err}. Use /model to check available routes."),
            );
            return;
        }
        Err(_) => {
            session_operation_error(view, "model route change was not confirmed: session closed. Reopen the session and check /model.");
            return;
        }
    };
    if let Some(err) = config_error {
        session_operation_error(view, &format!("cannot read confirmed model route: {err}. Reopen /model to verify the active route."));
        return;
    }
    let RouteReceipt {
        resolved,
        same,
        endpoint_changed,
        matched_route,
        reload_summary,
        ..
    } = pending;
    if !changed {
        if let Some(summary) = reload_summary {
            let message = if summary == "Nothing changed" {
                "Reloaded providers and models".to_string()
            } else {
                format!("{summary}, providers and models")
            };
            ephemeral_info(
                view,
                &format!("{message}. Restart for startup-only settings."),
                ToastKind::Info,
            );
        } else {
            let _ = view.overlay(OverlayCommand::Close(OverlayKind::Model));
        }
        return;
    }
    *images_omitted_noted = false;
    let matched = matched_route.as_ref();
    let label = display_model_label(catalog, &resolved.route_name, &resolved.model.id);
    let label_changed = status.model != label;
    let was_auto = status.effort_auto;
    let was_thinking = status.thinking;
    let was_reasoning = status.reasoning;
    apply_resolved_status(
        catalog,
        status,
        &resolved,
        same,
        endpoint_changed,
        matched,
        &label,
        label_changed,
    );
    if !same || endpoint_changed || was_reasoning != status.reasoning {
        refresh_status_windows(routes, status, &resolved.route_name, &resolved.model.id);
    }
    let live = memory
        .live
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let live_matches_success = (live.route_name == resolved.route_name
        || (live.route_name.is_empty() && resolved.route_name == "default"))
        && live.model_id == resolved.model.id
        && matched.is_none_or(|m| {
            m.reasoning == live.reasoning
                && m.endpoint.base_url == live.endpoint.base_url
                && m.thinking_map == live.thinking_map
        });
    if live_matches_success {
        if status.thinking_map != live.thinking_map {
            status.thinking_map = live.thinking_map;
            status.thinking = live.startup_thinking;
        }
        status.accepts_images = live.endpoint.accepts_images;
        status.prompt_cache_enabled = live.endpoint.prompt_cache.enabled;
        status.max_completion_tokens = live.endpoint.max_completion_tokens;
        if !live.endpoint.base_url.is_empty() {
            status.base_url = live.endpoint.base_url;
        }
        if !status.reasoning {
            status.effort_auto = false;
        }
    }
    if let Some(snapshot) = committed {
        status.context_window = snapshot.known_context_window();
        status.max_completion_tokens = snapshot.max_output;
    }
    if !same
        || label_changed
        || was_auto != status.effort_auto
        || was_thinking != status.thinking
        || was_reasoning != status.reasoning
    {
        publish_model_footer(view, status, catalog);
    }
    view.set_context_window(status.context_window);
    if let Some(ref summary) = reload_summary {
        let message = if summary == "Nothing changed" {
            "Reloaded providers and models".to_string()
        } else {
            format!("{summary}, providers and models")
        };
        ephemeral_info(
            view,
            &format!("{message}. Restart for startup-only settings."),
            ToastKind::Info,
        );
    } else {
        let _ = view.overlay(OverlayCommand::Close(OverlayKind::Model));
    }
    if reload_summary.is_none() && changed && (!same || label_changed) {
        let line = format!("model: {label}");
        if view.hosts_overlays() {
            ephemeral_info(view, &line, ToastKind::Info);
        } else {
            view.system(&line, SystemKind::Info);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_resolved_status(
    catalog: &ProviderCatalog,
    status: &mut StatusSnapshot,
    resolved: &ResolvedModel,
    same: bool,
    endpoint_changed: bool,
    matched: Option<&shell::RouteSnapshot>,
    label: &str,
    label_changed: bool,
) {
    if !same {
        remember_resolved_model(catalog, status, resolved);
    } else if endpoint_changed || matched.is_some_and(|route| route.reasoning != status.reasoning) {
        if let Some(route) = matched {
            status.reasoning = route.reasoning;
            status.thinking_map = route.thinking_map.clone();
            status.accepts_images = route.endpoint.accepts_images;
            status.thinking =
                clamp_retained_thinking(route.reasoning, &route.thinking_map, status.thinking);
            if !status.reasoning {
                status.effort_auto = false;
            }
        }
        if label_changed {
            status.model = label.to_string();
        }
    } else if label_changed {
        status.model = label.to_string();
    }
}

/// Discoverable windows can change on the live slot without an endpoint edit.
fn session_endpoint_changed(
    live: &sampler::EndpointUpdate,
    target: &sampler::EndpointUpdate,
) -> bool {
    if live.base_url != target.base_url
        || live.api_key != target.api_key
        || live.api_backend != target.api_backend
        || live.auth_scheme != target.auth_scheme
        || live.headers != target.headers
        || live.query_params != target.query_params
        || live.model != target.model
        || live.model_discovery != target.model_discovery
        || live.models_url != target.models_url
        || live.models_inherit_request_config != target.models_inherit_request_config
        || live.prompt_cache != target.prompt_cache
        || live.prompt_cache_overrides != target.prompt_cache_overrides
        || live.include_stream_options != target.include_stream_options
        || live.accepts_images != target.accepts_images
        || live.context_window_overridden != target.context_window_overridden
        || live.max_completion_tokens_overridden != target.max_completion_tokens_overridden
    {
        return true;
    }
    if target.context_window_overridden && live.context_window != target.context_window {
        return true;
    }
    target.max_completion_tokens_overridden
        && live.max_completion_tokens != target.max_completion_tokens
}

fn token_is_current_session(token: &str, status: &StatusSnapshot) -> bool {
    if token == status.model_id {
        return true;
    }
    if status.route_name.is_empty() || status.model_id.is_empty() {
        return false;
    }
    token == format!("{}/{}", status.route_name, status.model_id)
}

fn remember_resolved_model(
    catalog: &ProviderCatalog,
    status: &mut StatusSnapshot,
    resolved: &crate::config::ResolvedModel,
) {
    status.route_name = resolved.route_name.clone();
    status.model_id = resolved.model.id.clone();
    status.model = display_model_label(catalog, &resolved.route_name, &resolved.model.id);
    status.reasoning = resolved.model.reasoning;
    status.thinking_map = resolved.model.thinking_map.clone();
    status.accepts_images = resolved.model.accepts_images;
    status.thinking = thinking_after_switch(&resolved.model, catalog.default_thinking_level);
    if !status.reasoning {
        status.effort_auto = false;
    }
    let context = resolved.model.context_window.filter(|value| *value > 0);
    let max_tokens = resolved
        .model
        .max_completion_tokens
        .filter(|value| *value > 0)
        .unwrap_or(sampler::DEFAULT_MAX_COMPLETION_TOKENS);
    status.context_window = context;
    status.max_completion_tokens = max_tokens;
    if let Some(provider) = catalog
        .providers
        .iter()
        .find(|provider| provider.route_name == resolved.route_name)
    {
        status.base_url = provider.base_url.clone();
    }
}

pub(crate) async fn handle_effort_command(
    handle: &SessionHandle,
    level: Option<String>,
    status: &mut StatusSnapshot,
    catalog: &mut ProviderCatalog,
    memory: &mut RouteMemory,
    config_path: Option<&Path>,
    view: &mut dyn SessionView,
) -> bool {
    if !status.reasoning {
        model_notice(
            view,
            "does not support reasoning. Select a reasoning model with /model.",
        );
        return false;
    }
    let Some(raw) = level else {
        let mut levels = effort_levels(&status.thinking_map);
        levels.push("auto".to_string());
        let current = if status.effort_auto {
            "auto".to_string()
        } else {
            status
                .thinking
                .map(|level| level.as_str().to_string())
                .unwrap_or_default()
        };
        if view.overlay(OverlayCommand::Open(OverlayOpen::Effort {
            current: current.clone(),
            levels: levels.clone(),
        })) == OverlayAck::Unhosted
        {
            for level in &levels {
                let line = if level == &current {
                    format!("› {level}")
                } else {
                    level.clone()
                };
                view.system(&line, SystemKind::Info);
            }
        }
        return false;
    };
    if raw.trim().eq_ignore_ascii_case("auto") {
        if status.effort_auto {
            let _ = view.overlay(OverlayCommand::Close(OverlayKind::Effort));
            return false;
        }
        match handle.set_effort_auto(true).await {
            Ok(()) => {
                status.effort_auto = true;
                let _ = view.overlay(OverlayCommand::Close(OverlayKind::Effort));
                if matches!(status.small_model, SmallModelRoute::Unconfigured) {
                    ephemeral_info(
                        view,
                        "thinking auto · using main model (/model --small <model>)",
                        ToastKind::Info,
                    );
                } else if !view.hosts_overlays() {
                    view.system("thinking auto", SystemKind::Info);
                }
                return true;
            }
            Err(err) => {
                model_notice(view, &err);
                return false;
            }
        }
    }
    let Some(parsed) = ThinkingLevel::parse(&raw) else {
        model_notice(view, &unknown_effort_message(&raw, &status.thinking_map));
        return false;
    };
    if !status.thinking_map.contains_key(&parsed) {
        model_notice(view, &unknown_effort_message(&raw, &status.thinking_map));
        return false;
    }
    if !status.effort_auto && status.thinking == Some(parsed) {
        let _ = view.overlay(OverlayCommand::Close(OverlayKind::Effort));
        return false;
    }
    match handle.set_effort(parsed).await {
        Ok(()) => {
            status.thinking = Some(parsed);
            status.effort_auto = false;
            let _ = view.overlay(OverlayCommand::Close(OverlayKind::Effort));
            if !view.hosts_overlays() {
                view.system(&format!("thinking {}", parsed.as_str()), SystemKind::Info);
            }
            // Rewind can rebind the model while set_effort waits for its ack.
            let (route_name, model_id) = {
                let live = memory
                    .live
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                (live.route_name.clone(), live.model_id.clone())
            };
            if let Err(err) = save_model_effort(
                handle,
                catalog,
                memory,
                config_path,
                &route_name,
                &model_id,
                parsed,
            )
            .await
            {
                model_notice(view, &format!("thinking level save failed: {err}. Check write access to config.toml and retry."));
            }
            true
        }
        Err(err) if err == "unknown effort" => {
            model_notice(view, &unknown_effort_message(&raw, &status.thinking_map));
            false
        }
        Err(err) => {
            model_notice(view, &err);
            false
        }
    }
}

async fn save_model_effort(
    handle: &SessionHandle,
    catalog: &mut ProviderCatalog,
    memory: &mut RouteMemory,
    config_path: Option<&Path>,
    route_name: &str,
    model_id: &str,
    level: ThinkingLevel,
) -> Result<(), ConfigWriteError> {
    let route_name = if route_name.is_empty() {
        "default"
    } else {
        route_name
    };
    if let Some(path) = config_path {
        write_model_thinking_level(path, route_name, model_id, level)?;
    }
    if let Some(model) = catalog
        .providers
        .iter_mut()
        .find(|provider| provider.route_name == route_name)
        .and_then(|provider| {
            provider
                .models
                .iter_mut()
                .find(|model| model.id == model_id)
        })
    {
        model.startup_thinking = Some(level);
    }
    if memory.startup.route_name == route_name && memory.startup.model_id == model_id {
        memory.startup.startup_thinking = Some(level);
    }
    let mut routes = memory.routes();
    for route in &mut routes {
        if route.route_name == route_name && route.model_id == model_id {
            route.startup_thinking = Some(level);
        }
    }
    let default_level = memory.default_thinking_level();
    memory.set_routes(routes.clone(), default_level);
    handle
        .replace_routes(routes, default_level)
        .await
        .map_err(crate::config::ConfigWriteError::Session)?;
    Ok(())
}

pub(crate) async fn handle_rename_command(
    handle: &SessionHandle,
    title: Option<String>,
    reset: bool,
    small_model: &SmallModelRoute,
    view: &mut dyn SessionView,
) {
    if reset {
        let message = if matches!(small_model, SmallModelRoute::Unconfigured) {
            "title reset; auto-generating a title requires a small model (/model --small <model>)"
        } else {
            "title reset"
        };
        persist_session_meta(
            handle,
            SessionMetaItem {
                title: None,
                manual: false,
                creation_source: None,
            },
            message,
            view,
        )
        .await;
        return;
    }
    let Some(title) = title.filter(|title| !title.is_empty()) else {
        let title = match handle.items().await {
            Ok(items) => rename_overlay_from(&handle.session_path(), &items),
            Err(err) => match chat::session_picker_title(&handle.session_path()) {
                Some(title) => title,
                None => {
                    session_operation_error(view, &format!("cannot load session title: {err}"));
                    return;
                }
            },
        };
        if view.overlay(OverlayCommand::Open(OverlayOpen::Rename {
            initial: title.clone(),
        })) == OverlayAck::Unhosted
        {
            view.system(&format!("title: {title}"), SystemKind::Info);
            view.system(
                &format!("usage: {}", crate::input::RENAME_USAGE),
                SystemKind::Info,
            );
        }
        return;
    };
    let title: String = title
        .chars()
        .take(chat::SESSION_PREVIEW_TITLE_CHARS)
        .collect();
    persist_session_meta(
        handle,
        SessionMetaItem {
            title: Some(title),
            manual: true,
            creation_source: None,
        },
        "renamed",
        view,
    )
    .await;
}

pub(crate) fn handle_queue_command(queue: &PromptQueueView, view: &mut dyn SessionView) {
    if queue.queued.is_empty() {
        if view.hosts_overlays() {
            view.toast("queue empty", Duration::from_secs(2), ToastKind::Info);
        } else {
            view.system("queue empty", SystemKind::Info);
        }
        return;
    }
    if view.overlay(OverlayCommand::Open(OverlayOpen::Queue)) == OverlayAck::Unhosted {
        for (index, item) in queue.queued.iter().enumerate() {
            view.system(
                &format!("{}. {}", index + 1, item.preview),
                SystemKind::Info,
            );
        }
    }
}

async fn persist_session_meta(
    handle: &SessionHandle,
    meta: SessionMetaItem,
    toast: &str,
    view: &mut dyn SessionView,
) {
    if let Err(err) = handle.push_item(ConversationItem::SessionMeta(meta)).await {
        session_operation_error(
            view,
            &format!("rename failed: {err}. Check session storage permissions and retry."),
        );
        return;
    }
    sync_changes_parent_name(handle, view).await;
    let _ = view.overlay(OverlayCommand::Close(OverlayKind::Rename));
    ephemeral_info(view, toast, ToastKind::Info);
}

pub(crate) fn show_help(view: &mut dyn SessionView, session_id: &str) {
    if view.overlay(OverlayCommand::Open(OverlayOpen::Help {
        session_id: session_id.to_string(),
    })) == OverlayAck::Hosted
    {
        return;
    }
    view.system(&format!("session {session_id}"), SystemKind::Info);
    for entry in slash_commands() {
        view.system(
            &format!("  {:<16} {}", entry.command, entry.help),
            SystemKind::Info,
        );
    }
}

pub(crate) fn show_rewind_report(view: &mut dyn SessionView, report: &RewindReport) {
    if report.message == "rewound" {
        let notice = if report.had_images {
            "rewound · reattach images"
        } else {
            "rewound"
        };
        let mut notice = notice.to_string();
        if view.hosts_overlays() {
            let tasks = report
                .taints
                .iter()
                .any(|t| matches!(t, chat::rewind::CheckpointTaint::BackgroundTask));
            let agents = report
                .taints
                .iter()
                .any(|t| matches!(t, chat::rewind::CheckpointTaint::Subagent { .. }));
            notice.push_str(match (tasks, agents) {
                (true, true) => " · task files, subagent files and records kept",
                (false, true) => " · subagent files and records kept",
                (true, false) => " · background task files kept",
                _ => "",
            });
        }
        ephemeral_info(view, &notice, ToastKind::Info);
    } else if !report.message.is_empty() {
        session_operation_error(view, &report.message);
    }
    if !report.restored.is_empty() {
        view.system("restored:", SystemKind::Info);
        for path in &report.restored {
            view.system(&format!("  {}", path.display()), SystemKind::Info);
        }
    }
    if !report.deleted.is_empty() {
        view.system("deleted:", SystemKind::Info);
        for path in &report.deleted {
            view.system(&format!("  {}", path.display()), SystemKind::Info);
        }
    }
    if !report.conflicts.is_empty() {
        view.system("conflicts (files were not changed):", SystemKind::Info);
        for conflict in &report.conflicts {
            view.system(
                &format!("  {} ({:?})", conflict.path.display(), conflict.kind),
                SystemKind::Info,
            );
        }
    }
    if report.recovered_transaction {
        view.system(
            "recovered an incomplete rewind transaction",
            SystemKind::Info,
        );
    }
    if view.hosts_overlays() && report.message == "rewound" {
        return;
    }
    if report
        .taints
        .iter()
        .any(|t| matches!(t, chat::rewind::CheckpointTaint::BackgroundTask))
    {
        view.system(
            "files modified by background tasks are not rolled back",
            SystemKind::Info,
        );
    }
    if report
        .taints
        .iter()
        .any(|t| matches!(t, chat::rewind::CheckpointTaint::Subagent { .. }))
    {
        view.system(
            "subagent records and files modified by subagents are not rolled back",
            SystemKind::Info,
        );
    }
}

pub(crate) fn entry_from_scan_meta(
    path: std::path::PathBuf,
    meta: chat::SessionPickerMeta,
    now: std::time::SystemTime,
) -> Option<SessionPickerEntry> {
    let modified = match std::fs::metadata(&path).and_then(|meta| meta.modified()) {
        Ok(modified) => modified,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => now,
    };
    Some(SessionPickerEntry {
        last_turn: meta.last_turn,
        id: chat::session_file_id(&path),
        created_at: meta.created_at,
        git_branch: meta.git_branch,
        creation_source: meta.creation_source,
        path,
        title: meta.title,
        detail: chat::format_time_ago(modified, now),
        modified,
    })
}

#[cfg(test)]
pub(crate) fn resume_picker_entries(current: &Path) -> Result<Vec<SessionPickerEntry>, String> {
    let dir = current
        .parent()
        .ok_or_else(|| "no session directory".to_string())?;
    let paths = chat::list_session_paths(dir).map_err(|err| err.to_string())?;
    let now = std::time::SystemTime::now();
    let mut entries = Vec::new();
    for path in paths.into_iter().filter(|path| path != current) {
        if let chat::ResumeEligibility::Resumable(meta) = chat::inspect_resume_log(&path) {
            if let Some(entry) = entry_from_scan_meta(path, meta, now) {
                entries.push(entry);
            }
        }
    }
    Ok(entries)
}

pub(crate) fn report_unreadable_picker_sessions(view: &mut dyn SessionView, unreadable: usize) {
    if unreadable == 0 {
        return;
    }
    let noun = if unreadable == 1 {
        "session"
    } else {
        "sessions"
    };
    session_operation_error(
        view,
        &format!("Skipped {unreadable} unreadable {noun} from session history."),
    );
}

pub(crate) fn open_session_picker(
    runtime: &mut SessionRuntime,
    view: &mut dyn SessionView,
) -> bool {
    let current = runtime.handle.session_path();
    let generation = runtime.begin_resume_scan_generation();
    let ack = view.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation,
        scanning: true,
        entries: Vec::new(),
    }));
    if ack == OverlayAck::Unhosted {
        runtime.cancel_resume_scan();
        return false;
    }
    runtime.resume_overlay_active = true;
    if let Some(dir) = current.parent() {
        runtime.submit_resume_scan(generation, dir.to_path_buf(), current);
    } else {
        runtime.handle_resume_scan_event(
            ResumeScanWorkerEvent {
                update: crate::ui::ResumeScanUpdate {
                    generation,
                    status: crate::ui::ResumeScanStatus::DirectoryError(
                        "no session directory".into(),
                    ),
                },
                recovery_error: None,
                entry_paths: Vec::new(),
            },
            view,
        );
    }
    true
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn submit_skill_turn(
    handle: &SessionHandle,
    queue: &mut PromptQueueView,
    echoed: &mut HashSet<String>,
    compact_running: bool,
    view: &mut dyn SessionView,
    name: String,
    args: String,
    original_input: String,
    image_spans: Vec<protocol::ImageSpan>,
) {
    let submitted =
        handle.submit_skill_with_images(name.clone(), args, original_input.clone(), image_spans);
    let busy = queue.busy() || compact_running;
    if !busy {
        view.echo_skill_user(&submitted.prompt_id, &name, &original_input);
        view.begin_turn();
        echoed.insert(submitted.prompt_id.clone());
        queue.mark_submitted(submitted.prompt_id.clone());
    }
    let prompt_id = submitted.prompt_id.clone();
    tokio::spawn(async move {
        let _ = submitted.completion.await;
    });
    queue.note_unconfirmed(prompt_id);
    view.set_queue(queue);
}

pub(crate) fn cached_skill<'a>(skills: &'a [SkillInfo], query: &str) -> Option<&'a SkillInfo> {
    let key = skills::normalize_skill_name(query);
    if key.is_empty() {
        None
    } else {
        skills.iter().find(|skill| skill.name == key)
    }
}

pub(crate) fn cached_skill_mut<'a>(
    skills: &'a mut [SkillInfo],
    query: &str,
) -> Option<&'a mut SkillInfo> {
    let key = skills::normalize_skill_name(query);
    if key.is_empty() {
        None
    } else {
        skills.iter_mut().find(|skill| skill.name == key)
    }
}

pub(crate) fn unknown_skill_parts(raw: &str) -> Option<(String, String)> {
    let rest = raw.strip_prefix('/')?;
    if rest.is_empty() {
        return None;
    }
    match rest.split_once(char::is_whitespace) {
        Some((name, args)) if !name.is_empty() => {
            Some((name.to_string(), args.trim_start().to_string()))
        }
        None => Some((rest.to_string(), String::new())),
        _ => None,
    }
}

pub(crate) fn preview_skill_invoke(skills: &[SkillInfo], name: &str) -> Result<(), &'static str> {
    match cached_skill(skills, name) {
        Some(s) if s.enabled && s.user_invocable => Ok(()),
        Some(s) if !s.enabled => Err("skill is disabled"),
        Some(_) => Err("skill is not user-invocable"),
        None => Err("unknown skill"),
    }
}

pub(crate) fn is_removed_skill_slash(cmd: &str) -> bool {
    let Some(rest) = cmd.strip_prefix("/skill") else {
        return false;
    };
    rest.is_empty() || rest.starts_with(char::is_whitespace)
}

pub(crate) fn notify_user(
    view: &mut dyn SessionView,
    overlay_open: bool,
    text: &str,
    kind: SystemKind,
) {
    if overlay_open || view.hosts_overlays() {
        view.toast(
            text,
            Duration::from_secs(2),
            match kind {
                SystemKind::Error => ToastKind::Danger,
                SystemKind::Info => ToastKind::Info,
            },
        );
    } else {
        view.system(text, kind);
    }
}

pub(crate) fn report_skill_preview_error(
    view: &mut dyn SessionView,
    overlay_open: bool,
    name: &str,
    err: &'static str,
) {
    let message = match err {
        "unknown skill" => format!("unknown skill: {name}. Run /skills to see available skills."),
        "skill is disabled" => format!("{err}. Enable it in /skills and retry."),
        "skill is not user-invocable" => {
            format!("{err}. Choose a user-invocable skill in /skills.")
        }
        _ => err.to_string(),
    };
    notify_user(view, overlay_open, &message, SystemKind::Error);
}

pub(crate) fn mcp_tools_map(handle: &SessionHandle) -> BTreeMap<String, Vec<String>> {
    handle
        .mcp_snapshot()
        .as_ref()
        .map(mcp_tools_by_server)
        .unwrap_or_default()
}

pub(crate) fn mcps_server_snapshots(
    servers: &[McpServerInfo],
    tools_by_server: &BTreeMap<String, Vec<String>>,
) -> Vec<McpsServerSnapshot> {
    servers
        .iter()
        .map(|server| McpsOverlayRow {
            name: server.name.clone(),
            status: server.status,
            tool_count: server.tool_count,
            last_error: server.last_error.clone(),
            tools: tools_by_server
                .get(&server.name)
                .cloned()
                .unwrap_or_default(),
        })
        .collect()
}

pub(crate) fn skills_overlay_items(
    skills: &[SkillInfo],
    diagnostics: &[SkillDiagnostic],
    user_dir: Option<&Path>,
    home: Option<&Path>,
) -> Vec<SkillsOverlayItem> {
    skills
        .iter()
        .cloned()
        .map(|skill| {
            let group = classify_skill_source(Path::new(&skill.source), user_dir, home);
            SkillsOverlayItem::Skill { skill, group }
        })
        .chain(
            diagnostics
                .iter()
                .cloned()
                .map(SkillsOverlayItem::Diagnostic),
        )
        .collect()
}

pub(crate) fn open_mcps_overlay(
    view: &mut dyn SessionView,
    servers: &[McpServerInfo],
    tools_by_server: &BTreeMap<String, Vec<String>>,
) {
    if view.overlay(OverlayCommand::Open(OverlayOpen::Mcps {
        servers: mcps_server_snapshots(servers, tools_by_server),
    })) == OverlayAck::Unhosted
    {
        for line in format_mcp_status(servers) {
            view.system(&line, SystemKind::Info);
        }
    }
}

fn format_turn_changes_summary(snapshot: &tools::TurnDiffSnapshot) -> Vec<String> {
    match snapshot.availability {
        tools::ChangesAvailability::Loading => vec!["Loading turn changes\u{2026}".into()],
        tools::ChangesAvailability::Unavailable => {
            if snapshot.turn_id.is_some() {
                vec!["Turn changes incomplete".into()]
            } else {
                vec!["Turn changes unavailable".into()]
            }
        }
        tools::ChangesAvailability::Ready if snapshot.files.is_empty() => {
            vec!["No recorded changes this turn".into()]
        }
        tools::ChangesAvailability::Ready => {
            let mut files = snapshot.files.clone();
            files.sort_by(|a, b| a.path.cmp(&b.path));
            let mut lines = Vec::with_capacity(files.len() + 2);
            lines.push("Changes this turn".into());
            lines.push("Observed write and edit tool changes for this turn.".into());
            for file in files {
                let status = match file.status {
                    tools::FileChangeStatus::Added => "Added",
                    tools::FileChangeStatus::Modified => "Modified",
                    tools::FileChangeStatus::Deleted => "Deleted",
                    tools::FileChangeStatus::Unknown => "Unknown",
                };
                let counts = if file.status == tools::FileChangeStatus::Unknown {
                    None
                } else {
                    file.additions.zip(file.deletions)
                };
                let clean_path = crate::tui::sanitize_single_line_display(&file.path);
                match counts {
                    Some((added, deleted)) => lines.push(format!(
                        "  {status:<8}  {clean_path}  +{added} \u{2212}{deleted}",
                    )),
                    None => lines.push(format!("  {status:<8}  {clean_path}")),
                }
            }
            lines
        }
    }
}

pub(crate) fn open_changes_overlay_or_text(handle: &SessionHandle, view: &mut dyn SessionView) {
    if view.overlay(OverlayCommand::Open(OverlayOpen::Changes)) == OverlayAck::Unhosted {
        let snapshot = handle.subscribe_turn_diff().borrow().clone();
        for line in format_turn_changes_summary(&snapshot) {
            view.system(&line, SystemKind::Info);
        }
    }
}

pub(crate) async fn open_tasks_overlay(handle: &SessionHandle, view: &mut dyn SessionView) {
    let tasks = match handle.list_tree_tasks().await {
        Ok(tasks) => tasks,
        Err(err) => {
            session_operation_error(
                view,
                &format!(
                    "failed to list background tasks: {err}. Retry /tasks after the current turn."
                ),
            );
            return;
        }
    };
    if view.overlay(OverlayCommand::Open(OverlayOpen::Tasks {
        tasks: tasks.clone(),
    })) == OverlayAck::Unhosted
    {
        if tasks.is_empty() {
            view.system("no background tasks", SystemKind::Info);
        } else {
            for t in &tasks {
                let desc = t.description.as_deref().unwrap_or(&t.command);
                let owner = t
                    .owner_agent_path
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("/root");
                view.system(
                    &format!("{} [{}]: {} [{:?}]", t.id, owner, desc, t.phase),
                    SystemKind::Info,
                );
            }
        }
    }
}

pub(crate) fn refresh_mcps_overlay(
    view: &mut dyn SessionView,
    servers: &[McpServerInfo],
    tools_by_server: &BTreeMap<String, Vec<String>>,
) {
    let _ = view.overlay(OverlayCommand::Refresh(OverlayRefresh::Mcps {
        servers: mcps_server_snapshots(servers, tools_by_server),
    }));
}

pub(crate) fn open_skills_overlay(
    view: &mut dyn SessionView,
    skills: &[SkillInfo],
    diagnostics: &[SkillDiagnostic],
    cwd: &Path,
    home: Option<&Path>,
    user_dir: Option<&Path>,
    skill_home: Option<&Path>,
) {
    if view.overlay(OverlayCommand::Open(OverlayOpen::Skills {
        items: skills_overlay_items(skills, diagnostics, user_dir, skill_home),
    })) == OverlayAck::Unhosted
    {
        for line in format_skills_status(skills, diagnostics, cwd, home) {
            view.system(&line, SystemKind::Info);
        }
    }
}

pub(crate) fn refresh_skills_overlay(
    view: &mut dyn SessionView,
    skills: &[SkillInfo],
    diagnostics: &[SkillDiagnostic],
    user_dir: Option<&Path>,
    skill_home: Option<&Path>,
) {
    let _ = view.overlay(OverlayCommand::Refresh(OverlayRefresh::Skills {
        items: skills_overlay_items(skills, diagnostics, user_dir, skill_home),
    }));
}

pub(crate) fn sync_skills_cache_and_view(
    view: &mut dyn SessionView,
    handle: &SessionHandle,
    skills_cache: &mut Vec<SkillInfo>,
    fresh: Option<Vec<SkillInfo>>,
    user_dir: Option<&Path>,
    skill_home: Option<&Path>,
) {
    *skills_cache = fresh.unwrap_or_else(|| handle.skills_status());
    view.set_skill_slash_entries(&skill_slash_entries(skills_cache));
    if view.overlay_open(OverlayKind::Skills) {
        refresh_skills_overlay(
            view,
            skills_cache,
            &handle.skills_diagnostics(),
            user_dir,
            skill_home,
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn start_mcp_reconnect(
    handle: &SessionHandle,
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &Option<crate::session_ui::runtime::RewindOperation>,
    route_receipt: &Option<RouteReceipt>,
    reload_rx: &Option<oneshot::Receiver<Result<String, String>>>,
    mcp_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    view: &mut dyn SessionView,
    server: String,
) {
    let overlay_open = view.overlay_open(OverlayKind::Mcps);
    if session_busy(queue, compact_rx, rewind_rx, route_receipt)
        || handle.extension_snapshot().in_flight.is_some()
        || mcp_rx.is_some()
        || reload_rx.is_some()
    {
        notify_user(
            view,
            overlay_open,
            "Session busy. Wait for the current operation to finish and retry.",
            SystemKind::Error,
        );
        return;
    }
    let submitted = handle.submit_mcp_reconnect(server.clone());
    *mcp_rx = Some(submitted.completion);
    notify_user(
        view,
        overlay_open,
        &format!("reconnecting {server}"),
        SystemKind::Info,
    );
}

pub(crate) struct SkillReloadContext<'a> {
    pub skills: &'a [SkillInfo],
    pub diagnostics: &'a [SkillDiagnostic],
    pub cwd: &'a Path,
    pub home: Option<&'a Path>,
    pub user_dir: Option<&'a Path>,
    pub skill_home: Option<&'a Path>,
}

pub(crate) fn finish_skills_reload(
    view: &mut dyn SessionView,
    context: SkillReloadContext<'_>,
    result: Result<(), String>,
) {
    let SkillReloadContext {
        skills,
        diagnostics,
        cwd,
        home,
        user_dir,
        skill_home,
    } = context;
    let overlay_open = view.overlay_open(OverlayKind::Skills);
    match result {
        Ok(()) => {
            if overlay_open {
                notify_user(view, true, "skills reloaded", SystemKind::Info);
                refresh_skills_overlay(view, skills, diagnostics, user_dir, skill_home);
            } else {
                notify_user(view, false, "skills reloaded", SystemKind::Info);
                if !view.hosts_overlays() {
                    for line in format_skills_status(skills, diagnostics, cwd, home) {
                        view.system(&line, SystemKind::Info);
                    }
                }
            }
        }
        Err(err) => notify_user(view, overlay_open, &err, SystemKind::Error),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn start_resources_reload(
    handle: &SessionHandle,
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &Option<crate::session_ui::runtime::RewindOperation>,
    route_receipt: &Option<RouteReceipt>,
    mcp_rx: &Option<oneshot::Receiver<Result<(), String>>>,
    skills_rx: &Option<oneshot::Receiver<Result<(), String>>>,
    skill_toggle_rx: &Option<oneshot::Receiver<Result<(), String>>>,
    reload_rx: &mut Option<oneshot::Receiver<Result<String, String>>>,
    view: &mut dyn SessionView,
) {
    if session_busy(queue, compact_rx, rewind_rx, route_receipt)
        || handle.extension_snapshot().in_flight.is_some()
        || mcp_rx.is_some()
        || skills_rx.is_some()
        || skill_toggle_rx.is_some()
        || reload_rx.is_some()
    {
        session_operation_error(
            view,
            "Session busy. Wait for the current operation to finish and retry.",
        );
        return;
    }
    let submitted = handle.submit_reload_resources();
    *reload_rx = Some(submitted.completion);
    ephemeral_info(view, "reloading resources", ToastKind::Info);
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn start_skills_reload(
    handle: &SessionHandle,
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &Option<crate::session_ui::runtime::RewindOperation>,
    route_receipt: &Option<RouteReceipt>,
    reload_rx: &Option<oneshot::Receiver<Result<String, String>>>,
    skills_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    view: &mut dyn SessionView,
) {
    let overlay_open = view.overlay_open(OverlayKind::Skills);
    if session_busy(queue, compact_rx, rewind_rx, route_receipt)
        || handle.extension_snapshot().in_flight.is_some()
        || skills_rx.is_some()
        || reload_rx.is_some()
    {
        notify_user(
            view,
            overlay_open,
            "Session busy. Wait for the current operation to finish and retry.",
            SystemKind::Error,
        );
        return;
    }
    let submitted = handle.submit_skills_reload();
    *skills_rx = Some(submitted.completion);
    notify_user(view, overlay_open, "reloading skills", SystemKind::Info);
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn try_invoke_skill(
    handle: &SessionHandle,
    queue: &mut PromptQueueView,
    echoed: &mut HashSet<String>,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &Option<crate::session_ui::runtime::RewindOperation>,
    route_receipt: &Option<RouteReceipt>,
    skills_cache: &[SkillInfo],
    view: &mut dyn SessionView,
    name: String,
    args: String,
    original_input: String,
    image_spans: Vec<protocol::ImageSpan>,
) {
    if rewind_rx.is_some() {
        session_operation_error(view, reject_rewind_message(true));
        return;
    }
    match preview_skill_invoke(skills_cache, &name) {
        Ok(()) => {
            let _ = view.overlay(OverlayCommand::Close(OverlayKind::Mcps));
            let _ = view.overlay(OverlayCommand::Close(OverlayKind::Skills));
            let canonical = skills::normalize_skill_name(&name);
            let invoke_name = if canonical.is_empty() {
                name
            } else {
                canonical
            };
            submit_skill_turn(
                handle,
                queue,
                echoed,
                compact_rx.is_some() || route_receipt.is_some(),
                view,
                invoke_name,
                args,
                original_input,
                image_spans,
            );
        }
        Err(err) => {
            let overlay_open = view.overlay_open(OverlayKind::Skills);
            report_skill_preview_error(view, overlay_open, &name, err);
        }
    }
}

pub(crate) struct SkillToggleContext<'a> {
    pub handle: &'a SessionHandle,
    pub queue: &'a PromptQueueView,
    pub compact_rx: &'a Option<oneshot::Receiver<Result<bool, String>>>,
    pub rewind_rx: &'a Option<crate::session_ui::runtime::RewindOperation>,
    pub route_receipt: &'a Option<RouteReceipt>,
    pub skills_rx: &'a Option<oneshot::Receiver<Result<(), String>>>,
    pub reload_rx: &'a Option<oneshot::Receiver<Result<String, String>>>,
    pub skill_toggle_rx: &'a mut Option<oneshot::Receiver<Result<(), String>>>,
    pub skills_cache: &'a mut [SkillInfo],
    pub config_path: Option<&'a Path>,
    pub user_dir: Option<&'a Path>,
    pub skill_home: Option<&'a Path>,
}

pub(crate) fn toggle_skill_enabled(
    context: SkillToggleContext<'_>,
    view: &mut dyn SessionView,
    name: String,
) {
    let SkillToggleContext {
        handle,
        queue,
        compact_rx,
        rewind_rx,
        route_receipt,
        skills_rx,
        reload_rx,
        skill_toggle_rx,
        skills_cache,
        config_path,
        user_dir,
        skill_home,
    } = context;
    let overlay_open = view.overlay_open(OverlayKind::Skills);
    if session_busy(queue, compact_rx, rewind_rx, route_receipt)
        || skills_rx.is_some()
        || reload_rx.is_some()
        || skill_toggle_rx.is_some()
    {
        notify_user(
            view,
            overlay_open,
            "Session busy. Wait for the current operation to finish and retry.",
            SystemKind::Error,
        );
        return;
    }
    let Some(path) = config_path else {
        notify_user(
            view,
            overlay_open,
            "no user config path. Set TANDRIO_HOME and restart Tandrio.",
            SystemKind::Error,
        );
        return;
    };
    let canonical = {
        let key = skills::normalize_skill_name(&name);
        if key.is_empty() {
            name.clone()
        } else {
            key
        }
    };
    let enabled = cached_skill(skills_cache, &canonical)
        .map(|skill| skill.enabled)
        .unwrap_or(true);
    if let Err(err) = write_skills_disabled(path, &canonical, !enabled) {
        notify_user(view, overlay_open, &err.to_string(), SystemKind::Error);
        return;
    }
    if let Some(skill) = cached_skill_mut(skills_cache, &canonical) {
        skill.enabled = !enabled;
    }
    view.set_skill_slash_entries(&skill_slash_entries(skills_cache));
    if overlay_open {
        refresh_skills_overlay(
            view,
            skills_cache,
            &handle.skills_diagnostics(),
            user_dir,
            skill_home,
        );
    }
    let submitted = handle.submit_set_skill_enabled(canonical.clone(), !enabled);
    *skill_toggle_rx = Some(submitted.completion);
}

#[cfg(test)]
mod changes_summary_tests {
    use super::format_turn_changes_summary;
    use tools::{ChangesAvailability, FileChangeSnapshot, FileChangeStatus, TurnDiffSnapshot};

    #[test]
    fn format_turn_changes_summary_folds_control_whitespace() {
        let snapshot = TurnDiffSnapshot {
            parent_session_id: "parent-1".into(),
            turn_id: Some("turn-1".into()),
            revision: 1,
            availability: ChangesAvailability::Ready,
            files: vec![
                FileChangeSnapshot {
                    path: "docs/\rnotes\t2.md".into(),
                    status: FileChangeStatus::Added,
                    additions: None,
                    deletions: None,
                },
                FileChangeSnapshot {
                    path: "src/\tfoo\nbar\r1.rs".into(),
                    status: FileChangeStatus::Modified,
                    additions: Some(3),
                    deletions: Some(1),
                },
            ],
        };

        let lines = format_turn_changes_summary(&snapshot);
        assert!(lines
            .iter()
            .all(|line| !line.contains('\n') && !line.contains('\r') && !line.contains('\t')));
        assert!(lines.contains(&"  Added     docs/ notes 2.md".to_string()));
        assert!(lines.contains(&"  Modified  src/ foo bar 1.rs  +3 \u{2212}1".to_string()));
    }
}
