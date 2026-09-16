use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use mcp::McpServerInfo;
use protocol::{ConversationItem, SessionMetaItem};
use shell::{RewindReport, SessionHandle};
use skills::{SkillDiagnostic, SkillInfo};
use tokio::sync::oneshot;

use crate::config::{
    load_model_catalog, write_skills_disabled, ModelCatalogEntry, ModelCatalogLoad,
};
use crate::extensions_ui::{
    classify_skill_source, format_mcp_status, format_skills_status, mcp_tools_by_server,
};
use crate::permission_ui::InteractivePermission;
use crate::tui::{
    fmt_tokens, permission_label, shorten_cwd, skill_slash_entries, slash_commands, SystemKind,
};
use crate::ui::{
    CopyOverlay, HelpOverlay, McpsOverlay, McpsOverlayRow, ModelOverlay, PromptQueueView,
    QueuePane, RenameOverlay, RewindPick, SessionPickerEntry, SessionView, SkillsOverlay,
    SkillsOverlayItem, StatusOverlay,
};

use super::runtime::{McpsSkillsUi, StatusSnapshot};
use super::session_ops::{reject_rewind_message, session_busy};

pub(crate) fn rename_overlay_from(path: &Path, items: &[ConversationItem]) -> RenameOverlay {
    let buffer = chat::session_picker_title(path)
        .or_else(|| first_user_title_from_items(items))
        .unwrap_or_default();
    let cursor = buffer.len();
    RenameOverlay { buffer, cursor }
}

pub(crate) fn first_user_title_from_items(items: &[ConversationItem]) -> Option<String> {
    items.iter().find_map(|item| {
        if item.is_environment_context() {
            return None;
        }
        let ConversationItem::User(user) = item else {
            return None;
        };
        let normalized = user
            .content
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if !normalized.is_empty() {
            Some(
                normalized
                    .chars()
                    .take(chat::SESSION_PREVIEW_TITLE_CHARS)
                    .collect(),
            )
        } else if !user.images.is_empty() {
            Some("Untitled session".into())
        } else {
            None
        }
    })
}

pub(crate) fn model_overlay_from(catalog: &ModelCatalogLoad, current: &str) -> ModelOverlay {
    let selected = catalog
        .entries
        .iter()
        .position(|entry| entry.id == current)
        .unwrap_or(0);
    ModelOverlay {
        selected,
        current: current.to_string(),
        entries: catalog.entries.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn status_overlay_from(
    model: &str,
    bypass: bool,
    accept_edits: bool,
    used_tokens: Option<u64>,
    context_window: u64,
    auto_compact_threshold_percent: u8,
    session_id: &str,
    cwd: &Path,
    home: Option<&Path>,
    base_url: &str,
) -> StatusOverlay {
    let used = used_tokens
        .map(fmt_tokens)
        .unwrap_or_else(|| "—".to_string());
    StatusOverlay {
        selected: 0,
        lines: vec![
            ("model".into(), model.to_string()),
            (
                "permission".into(),
                permission_label(bypass, accept_edits).to_string(),
            ),
            (
                "tokens".into(),
                format!(
                    "{used} / {} (compact {auto_compact_threshold_percent}%)",
                    fmt_tokens(context_window)
                ),
            ),
            ("session".into(), session_id.to_string()),
            ("cwd".into(), shorten_cwd(cwd, home)),
            ("endpoint".into(), status_endpoint(base_url)),
        ],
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

pub(crate) fn copy_overlay_from_items(items: &[ConversationItem]) -> Option<CopyOverlay> {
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
        Some(CopyOverlay { selected: 0, items })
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
            ConversationItem::User(user) if item.is_environment_context() => None,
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
    let items = handle.items().await.unwrap_or_default();
    match copy_overlay_from_items(&items) {
        None => {
            if !view.set_copy_overlay(Some(CopyOverlay {
                selected: 0,
                items: Vec::new(),
            })) {
                view.system("no assistant reply to copy", SystemKind::Info);
            }
        }
        Some(overlay) => {
            let newest = overlay.items[0].clone();
            if !view.set_copy_overlay(Some(overlay)) {
                crate::tui::copy_text_best_effort(newest);
            }
        }
    }
}

pub(crate) fn handle_status_command(
    handle: &SessionHandle,
    permission: &InteractivePermission,
    snapshot: &StatusSnapshot,
    view: &mut dyn SessionView,
) {
    let overlay = status_overlay_from(
        &snapshot.model,
        permission.bypass(),
        permission.accept_edits(),
        snapshot.used_tokens,
        snapshot.context_window,
        snapshot.auto_compact_threshold_percent,
        &handle.session_id(),
        &handle.cwd(),
        dirs::home_dir().as_deref(),
        &snapshot.base_url,
    );
    if !view.set_status_overlay(Some(overlay.clone())) {
        for (label, value) in &overlay.lines {
            view.system(&format!("{label}  {value}"), SystemKind::Info);
        }
    }
}

pub(crate) fn current_only_catalog(current_model: &str) -> ModelCatalogLoad {
    ModelCatalogLoad {
        entries: vec![ModelCatalogEntry {
            id: current_model.to_string(),
            name: current_model.to_string(),
            context_window: None,
            max_completion_tokens: None,
        }],
        warnings: Vec::new(),
    }
}

pub(crate) fn model_notice(view: &mut dyn SessionView, text: &str) {
    if view.hosts_extension_overlays() {
        view.toast(text, Duration::from_secs(2));
    } else {
        view.system(text, SystemKind::Error);
    }
}

pub(crate) fn reload_model_catalog(
    path: Option<&Path>,
    current_model: &str,
    catalog: &mut ModelCatalogLoad,
    view: &mut dyn SessionView,
) {
    let loaded = match path {
        None => Ok(current_only_catalog(current_model)),
        Some(path) => load_model_catalog(path, current_model),
    };
    match loaded {
        Ok(loaded) => {
            for warning in &loaded.warnings {
                model_notice(view, warning);
            }
            *catalog = loaded;
        }
        Err(err) => {
            model_notice(view, &format!("config.toml: {err}"));
            if catalog.entries.is_empty() {
                *catalog = current_only_catalog(current_model);
            }
        }
    }
}

pub(crate) fn dump_model_catalog(view: &mut dyn SessionView, overlay: &ModelOverlay) {
    for entry in &overlay.entries {
        let line = if entry.id == overlay.current {
            format!("› {}", entry.id)
        } else {
            entry.id.clone()
        };
        view.system(&line, SystemKind::Info);
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_model_command(
    handle: &SessionHandle,
    id: Option<String>,
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &Option<oneshot::Receiver<RewindReport>>,
    skills_rx: &Option<oneshot::Receiver<Result<(), String>>>,
    config_path: Option<&Path>,
    catalog: &mut ModelCatalogLoad,
    status: &mut StatusSnapshot,
    view: &mut dyn SessionView,
) {
    match id {
        None => {
            reload_model_catalog(config_path, &status.model, catalog, view);
            let overlay = model_overlay_from(catalog, &status.model);
            if !view.set_model_overlay(Some(overlay.clone())) {
                dump_model_catalog(view, &overlay);
            }
        }
        Some(id) => {
            apply_model_id(
                handle, &id, queue, compact_rx, rewind_rx, skills_rx, catalog, status, view,
            )
            .await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_model_id(
    handle: &SessionHandle,
    id: &str,
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &Option<oneshot::Receiver<RewindReport>>,
    skills_rx: &Option<oneshot::Receiver<Result<(), String>>>,
    catalog: &ModelCatalogLoad,
    status: &mut StatusSnapshot,
    view: &mut dyn SessionView,
) {
    if id == status.model {
        let _ = view.set_model_overlay(None);
        return;
    }
    let Some(entry) = catalog.entries.iter().find(|entry| entry.id == id).cloned() else {
        model_notice(view, "unknown model");
        return;
    };
    if session_busy(queue, compact_rx, rewind_rx) || skills_rx.is_some() {
        model_notice(view, "busy");
        return;
    }
    match handle
        .set_model(
            entry.id.clone(),
            entry.context_window,
            entry.max_completion_tokens,
        )
        .await
    {
        Ok(()) => {
            status.model = entry.id.clone();
            view.set_model(&entry.id);
            if let Some(window) = entry.context_window {
                status.context_window = window;
                view.set_context_window(window);
            }
            let _ = view.set_model_overlay(None);
            if !view.hosts_extension_overlays() {
                view.system(&format!("model {}", entry.id), SystemKind::Info);
            }
        }
        Err(err) if err == "busy" => model_notice(view, "busy"),
        Err(err) => model_notice(view, &err),
    }
}

pub(crate) async fn handle_rename_command(
    handle: &SessionHandle,
    title: Option<String>,
    reset: bool,
    view: &mut dyn SessionView,
) {
    if reset {
        persist_session_meta(
            handle,
            SessionMetaItem {
                title: None,
                manual: false,
            },
            "title reset",
            view,
        )
        .await;
        let _ = view.set_rename_overlay(None);
        return;
    }
    let Some(title) = title.filter(|title| !title.is_empty()) else {
        let items = handle.items().await.unwrap_or_default();
        let overlay = rename_overlay_from(&handle.session_path(), &items);
        if !view.set_rename_overlay(Some(overlay.clone())) {
            view.system(&format!("title: {}", overlay.buffer), SystemKind::Info);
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
        },
        "renamed",
        view,
    )
    .await;
    let _ = view.set_rename_overlay(None);
}

pub(crate) fn handle_queue_command(queue: &PromptQueueView, view: &mut dyn SessionView) {
    if queue.queued.is_empty() {
        if view.hosts_extension_overlays() {
            view.toast("queue empty", Duration::from_secs(2));
        } else {
            view.system("queue empty", SystemKind::Info);
        }
        return;
    }
    if !view.set_queue_pane(Some(QueuePane { selected: 0 })) {
        for (index, item) in queue.queued.iter().enumerate() {
            view.system(
                &format!("{}. {}", index + 1, item.preview),
                SystemKind::Info,
            );
        }
    }
}

pub(crate) async fn persist_session_meta(
    handle: &SessionHandle,
    meta: SessionMetaItem,
    toast: &str,
    view: &mut dyn SessionView,
) {
    match handle.push_item(ConversationItem::SessionMeta(meta)).await {
        Ok(()) => view.toast(toast, Duration::from_secs(2)),
        Err(err) => view.system(&format!("rename failed: {err}"), SystemKind::Error),
    }
}

pub(crate) fn show_help(view: &mut dyn SessionView, session_id: &str) {
    if view.set_help_overlay(Some(HelpOverlay {
        session_id: session_id.to_string(),
        selected: 0,
    })) {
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
        view.toast("rewound", Duration::from_secs(2));
    } else if !report.message.is_empty() {
        view.system(&report.message, SystemKind::Error);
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
}

pub(crate) fn resume_picker_entries(current: &Path) -> Result<Vec<SessionPickerEntry>, String> {
    let dir = current
        .parent()
        .ok_or_else(|| "no session directory".to_string())?;
    let paths = chat::list_session_paths(dir).map_err(|err| err.to_string())?;
    let now = std::time::SystemTime::now();
    Ok(paths
        .into_iter()
        .filter(|path| path != current)
        .filter_map(|path| {
            let meta = chat::session_picker_meta(&path)?;
            let modified = std::fs::metadata(&path)
                .and_then(|meta| meta.modified())
                .unwrap_or(now);
            Some(SessionPickerEntry {
                id: chat::session_file_id(&path),
                created_at: meta.created_at,
                git_branch: meta.git_branch,
                path,
                title: meta.title,
                detail: chat::format_time_ago(modified, now),
                modified,
            })
        })
        .collect())
}

pub(crate) fn open_session_picker(view: &mut dyn SessionView, current: &Path) {
    match resume_picker_entries(current) {
        Ok(entries) if entries.is_empty() => {
            view.set_session_picker(None);
            view.system("no previous session to resume", SystemKind::Info);
        }
        Ok(entries) => view.set_session_picker(Some(&entries)),
        Err(err) => view.system(&err, SystemKind::Error),
    }
}

pub(crate) fn submit_skill_turn(
    handle: &SessionHandle,
    queue: &mut PromptQueueView,
    view: &mut dyn SessionView,
    name: String,
    args: String,
    original_input: String,
) {
    let submitted = handle.submit_skill(name.clone(), args, original_input.clone());
    view.echo_skill_user(&submitted.prompt_id, &name, &original_input);
    if !queue.busy() {
        view.begin_turn();
    }
    let prompt_id = submitted.prompt_id.clone();
    tokio::spawn(async move {
        let _ = submitted.completion.await;
    });
    queue.mark_submitted(prompt_id);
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
    if overlay_open {
        view.toast(text, Duration::from_secs(2));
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
    let message = if err == "unknown skill" {
        format!("unknown skill: {name}")
    } else {
        err.to_string()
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

pub(crate) fn clamp_selected(len: usize, selected: usize) -> usize {
    if len == 0 {
        0
    } else {
        selected.min(len - 1)
    }
}

pub(crate) fn build_mcps_overlay(
    servers: &[McpServerInfo],
    tools_by_server: &BTreeMap<String, Vec<String>>,
    selected_name: Option<&str>,
    expanded: BTreeSet<String>,
) -> McpsOverlay {
    let servers: Vec<McpsOverlayRow> = servers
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
        .collect();
    let selected = selected_name
        .and_then(|name| servers.iter().position(|row| row.name == name))
        .unwrap_or(0);
    let expanded = expanded
        .into_iter()
        .filter(|name| servers.iter().any(|row| &row.name == name))
        .collect();
    McpsOverlay {
        selected: clamp_selected(servers.len(), selected),
        expanded,
        servers,
    }
}

pub(crate) fn skills_item_key(item: &SkillsOverlayItem) -> String {
    match item {
        SkillsOverlayItem::Skill { skill, .. } => format!("s:{}", skill.name),
        SkillsOverlayItem::Diagnostic(diagnostic) => {
            format!("d:{}", diagnostic.path.display())
        }
    }
}

pub(crate) fn build_skills_overlay(
    skills: &[SkillInfo],
    diagnostics: &[SkillDiagnostic],
    selected_key: Option<&str>,
    user_dir: Option<&Path>,
    home: Option<&Path>,
) -> SkillsOverlay {
    let items: Vec<SkillsOverlayItem> = skills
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
        .collect();
    let selected = selected_key
        .and_then(|key| items.iter().position(|item| skills_item_key(item) == key))
        .unwrap_or(0);
    SkillsOverlay {
        selected: clamp_selected(items.len(), selected),
        items,
    }
}

pub(crate) fn open_mcps_overlay(
    view: &mut dyn SessionView,
    servers: &[McpServerInfo],
    tools_by_server: &BTreeMap<String, Vec<String>>,
    overlays: &mut McpsSkillsUi,
) {
    let overlay = build_mcps_overlay(servers, tools_by_server, None, BTreeSet::new());
    let hosted = view.set_mcps_overlay(Some(overlay.clone()));
    let _ = view.set_skills_overlay(None);
    overlays.skills = None;
    overlays.skills_open = false;
    if hosted {
        overlays.mcps = Some(overlay);
        overlays.mcps_open = true;
    } else {
        overlays.mcps = None;
        overlays.mcps_open = false;
        for line in format_mcp_status(servers) {
            view.system(&line, SystemKind::Info);
        }
    }
}

pub(crate) fn refresh_mcps_overlay(
    view: &mut dyn SessionView,
    servers: &[McpServerInfo],
    tools_by_server: &BTreeMap<String, Vec<String>>,
    overlays: &mut McpsSkillsUi,
) {
    overlays.sync_from_view(view);
    if !overlays.mcps_open {
        return;
    }
    let (selected_name, expanded) = overlays
        .mcps
        .as_ref()
        .map(|overlay| {
            (
                overlay
                    .servers
                    .get(overlay.selected)
                    .map(|row| row.name.clone()),
                overlay.expanded.clone(),
            )
        })
        .unwrap_or((None, BTreeSet::new()));
    let overlay = build_mcps_overlay(servers, tools_by_server, selected_name.as_deref(), expanded);
    let hosted = view.set_mcps_overlay(Some(overlay.clone()));
    overlays.mcps_open = hosted;
    overlays.mcps = hosted.then_some(overlay);
}

pub(crate) fn open_skills_overlay(
    view: &mut dyn SessionView,
    skills: &[SkillInfo],
    diagnostics: &[SkillDiagnostic],
    cwd: &Path,
    home: Option<&Path>,
    user_dir: Option<&Path>,
    skill_home: Option<&Path>,
    overlays: &mut McpsSkillsUi,
) {
    let overlay = build_skills_overlay(skills, diagnostics, None, user_dir, skill_home);
    let hosted = view.set_skills_overlay(Some(overlay.clone()));
    let _ = view.set_mcps_overlay(None);
    overlays.mcps = None;
    overlays.mcps_open = false;
    if hosted {
        overlays.skills = Some(overlay);
        overlays.skills_open = true;
    } else {
        overlays.skills = None;
        overlays.skills_open = false;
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
    overlays: &mut McpsSkillsUi,
) {
    overlays.sync_from_view(view);
    if !overlays.skills_open {
        return;
    }
    let selected_key = overlays
        .skills
        .as_ref()
        .and_then(|overlay| overlay.items.get(overlay.selected).map(skills_item_key));
    let overlay = build_skills_overlay(
        skills,
        diagnostics,
        selected_key.as_deref(),
        user_dir,
        skill_home,
    );
    let hosted = view.set_skills_overlay(Some(overlay.clone()));
    overlays.skills_open = hosted;
    overlays.skills = hosted.then_some(overlay);
}

pub(crate) fn start_mcp_reconnect(
    handle: &SessionHandle,
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &Option<oneshot::Receiver<RewindReport>>,
    mcp_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    overlays: &McpsSkillsUi,
    view: &mut dyn SessionView,
    server: String,
) {
    if session_busy(queue, compact_rx, rewind_rx)
        || handle.extension_snapshot().in_flight.is_some()
        || mcp_rx.is_some()
    {
        notify_user(view, overlays.mcps_open, "busy", SystemKind::Error);
        return;
    }
    let submitted = handle.submit_mcp_reconnect(server.clone());
    *mcp_rx = Some(submitted.completion);
    notify_user(
        view,
        overlays.mcps_open,
        &format!("reconnecting {server}"),
        SystemKind::Info,
    );
}

pub(crate) fn finish_skills_reload(
    view: &mut dyn SessionView,
    skills: &[SkillInfo],
    diagnostics: &[SkillDiagnostic],
    cwd: &Path,
    home: Option<&Path>,
    user_dir: Option<&Path>,
    skill_home: Option<&Path>,
    overlays: &mut McpsSkillsUi,
    result: Result<(), String>,
) {
    overlays.sync_from_view(view);
    match result {
        Ok(()) => {
            if overlays.skills_open {
                notify_user(view, true, "skills reloaded", SystemKind::Info);
                refresh_skills_overlay(view, skills, diagnostics, user_dir, skill_home, overlays);
            } else {
                notify_user(view, false, "skills reloaded", SystemKind::Info);
                if !view.hosts_extension_overlays() {
                    for line in format_skills_status(skills, diagnostics, cwd, home) {
                        view.system(&line, SystemKind::Info);
                    }
                }
            }
        }
        Err(err) => notify_user(view, overlays.skills_open, &err, SystemKind::Error),
    }
}

pub(crate) fn start_skills_reload(
    handle: &SessionHandle,
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &Option<oneshot::Receiver<RewindReport>>,
    skills_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    overlays: &McpsSkillsUi,
    view: &mut dyn SessionView,
) {
    if session_busy(queue, compact_rx, rewind_rx)
        || handle.extension_snapshot().in_flight.is_some()
        || skills_rx.is_some()
    {
        notify_user(view, overlays.skills_open, "busy", SystemKind::Error);
        return;
    }
    let submitted = handle.submit_skills_reload();
    *skills_rx = Some(submitted.completion);
    notify_user(
        view,
        overlays.skills_open,
        "reloading skills",
        SystemKind::Info,
    );
}

pub(crate) fn try_invoke_skill(
    handle: &SessionHandle,
    queue: &mut PromptQueueView,
    rewind_rx: &Option<oneshot::Receiver<RewindReport>>,
    skills_cache: &[SkillInfo],
    overlays: &mut McpsSkillsUi,
    view: &mut dyn SessionView,
    name: String,
    args: String,
    original_input: String,
) {
    if rewind_rx.is_some() {
        view.system(reject_rewind_message(true), SystemKind::Error);
        return;
    }
    match preview_skill_invoke(skills_cache, &name) {
        Ok(()) => {
            overlays.close(view);
            let canonical = skills::normalize_skill_name(&name);
            let invoke_name = if canonical.is_empty() {
                name
            } else {
                canonical
            };
            submit_skill_turn(handle, queue, view, invoke_name, args, original_input);
        }
        Err(err) => report_skill_preview_error(view, overlays.skills_open, &name, err),
    }
}

pub(crate) fn toggle_skill_enabled(
    handle: &SessionHandle,
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &Option<oneshot::Receiver<RewindReport>>,
    skills_rx: &Option<oneshot::Receiver<Result<(), String>>>,
    skill_toggle_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    skills_cache: &mut [SkillInfo],
    overlays: &mut McpsSkillsUi,
    config_path: Option<&Path>,
    user_dir: Option<&Path>,
    skill_home: Option<&Path>,
    view: &mut dyn SessionView,
    name: String,
) {
    if session_busy(queue, compact_rx, rewind_rx)
        || skills_rx.is_some()
        || skill_toggle_rx.is_some()
    {
        notify_user(view, overlays.skills_open, "busy", SystemKind::Error);
        return;
    }
    let Some(path) = config_path else {
        notify_user(
            view,
            overlays.skills_open,
            "no user config path",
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
        notify_user(
            view,
            overlays.skills_open,
            &err.to_string(),
            SystemKind::Error,
        );
        return;
    }
    if let Some(skill) = cached_skill_mut(skills_cache, &canonical) {
        skill.enabled = !enabled;
    }
    view.set_skill_slash_entries(&skill_slash_entries(skills_cache));
    if overlays.skills_open {
        refresh_skills_overlay(
            view,
            skills_cache,
            &handle.skills_diagnostics(),
            user_dir,
            skill_home,
            overlays,
        );
    }
    let submitted = handle.submit_set_skill_enabled(canonical.clone(), !enabled);
    *skill_toggle_rx = Some(submitted.completion);
}
