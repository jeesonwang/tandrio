use std::path::Path;
use std::sync::atomic::Ordering;

use shell::{FollowUpRoute, SessionCommand, SessionEvent, SessionHandle};
use tokio::sync::oneshot;

use crate::config::{
    load_app_for_display, load_catalog_for_display, write_follow_up_behavior,
    write_startup_selection, write_top_level_string, write_top_level_u8, write_worktree_clone_deps,
    write_worktree_mode, ConfigDocument, ConfigWriteError, CredentialPolicy, FollowUpBehavior,
    ProcessEndpointInputs, ProviderCatalog, WorktreePreference, DEFAULT_MODEL,
};
use crate::input::{
    parse_input, parse_tui_changes_command, split_continuation, ParsedInput, SlashCommand,
    TuiChangesCommand, WorktreeSlashAction, SKILL_GONE,
};
use crate::settings_menu::{
    cycle, ensure_startup_choice, startup_selection, SettingId, SettingsSnapshot, StartupWrite,
};
use crate::tui::{permission_cycle_kind, permission_cycle_notice, SystemKind, ToastKind};
use crate::ui::{
    OverlayAck, OverlayCommand, OverlayKind, OverlayOpen, OverlayRefresh, SessionView,
    WorktreeChoiceKind,
};
use tools::PermissionDecision;

use super::overlay_build::{
    cached_skill, ephemeral_info, handle_copy_command, handle_effort_command, handle_queue_command,
    handle_rename_command, handle_small_model_command, handle_status_command_with_flags,
    is_removed_skill_slash, mcp_tools_map, model_notice, open_agents_overlay_or_text,
    open_changes_overlay_or_text, open_mcps_overlay, open_session_picker, open_skills_overlay,
    open_subagents_overlay_or_text, open_tasks_overlay, rewind_picks_from_items,
    session_operation_error, show_context_report, show_help, start_mcp_reconnect,
    start_model_switch, start_resources_reload, start_skills_reload, sync_skills_cache_and_view,
    try_invoke_skill, unknown_skill_parts, ModelTarget,
};
use super::runtime::{publish_model_footer, SessionRuntime, WorktreeOutput};
use super::session_ops::{
    cancellable_busy, delete_pending, dismiss_delete_overlay, handle_exit_with_warnings,
    has_active_background_tasks, reject_compact_message, reject_fork_message,
    reject_rewind_message, remember_exit_after_cancel, request_cancel, request_session_replace,
    session_busy, session_is_empty, start_fork_replace, start_rewind, NewWorktreeSpec,
    PostReplaceAction, SessionReplaceRequest,
};
use super::UiOperation;

pub(crate) fn send_prompt(handle: &SessionHandle, text: String, route: FollowUpRoute) -> String {
    send_prompt_with_images(handle, text, Vec::new(), route)
}

pub(crate) fn send_prompt_with_images(
    handle: &SessionHandle,
    text: String,
    image_spans: Vec<protocol::ImageSpan>,
    route: FollowUpRoute,
) -> String {
    let prompt_id = uuid::Uuid::now_v7().to_string();
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: prompt_id.clone(),
        text,
        image_spans,
        route,
        respond_to: tx,
    });
    tokio::spawn(async move {
        let _ = rx.await;
    });
    prompt_id
}

fn settings_snapshot(rt: &SessionRuntime) -> SettingsSnapshot {
    SettingsSnapshot {
        permission_bypass: rt.permission.bypass(),
        permission_accept_edits: rt.permission.accept_edits(),
        permission_auto: rt.permission.auto_approve(),
        workspace_trust: rt.root_workspace_trust(),
        follow_up: rt.follow_up,
        startup_model: rt.startup_model.clone(),
        startup_choices: rt.startup_choices.clone(),
        threshold: rt.status.auto_compact_threshold_percent,
        run_edit: rt.run_edit,
        show_timestamps: rt.show_timestamps,
        theme: rt.theme,
        worktree_mode: rt.worktree_mode,
        worktree_clone_deps: rt.worktree_clone_deps,
    }
}

fn toast_config(view: &mut dyn SessionView, setting: Option<SettingId>, text: &str) {
    if let Some(id) = setting.filter(|_| view.hosts_overlays()) {
        view.setting_toast(
            id,
            text,
            std::time::Duration::from_secs(4),
            ToastKind::Danger,
        );
    } else {
        session_operation_error(view, text);
    }
}

pub(crate) fn write_or_toast(
    path: Option<&Path>,
    view: &mut dyn SessionView,
    setting: Option<SettingId>,
    write: impl FnOnce(&Path) -> Result<(), ConfigWriteError>,
) -> bool {
    let Some(path) = path else {
        toast_config(
            view,
            setting,
            "config.toml: missing config path. Set TANDRIO_HOME and restart Tandrio.",
        );
        return false;
    };
    match write(path) {
        Ok(()) => true,
        Err(err) => {
            toast_config(view, setting, &format!("config.toml: {err}"));
            false
        }
    }
}

pub(crate) fn refresh_settings_if_open(rt: &SessionRuntime, view: &mut dyn SessionView) {
    if view.overlay_open(OverlayKind::Settings) {
        let _ = view.overlay(OverlayCommand::Refresh(OverlayRefresh::Settings {
            snapshot: settings_snapshot(rt),
        }));
    }
}

struct StartupSettingsSource {
    model: String,
    provider: Option<String>,
    catalog: Result<ProviderCatalog, String>,
}

fn read_startup_settings(
    path: &Path,
    inputs: &ProcessEndpointInputs,
    read: impl FnOnce(&Path) -> std::io::Result<String>,
) -> Result<StartupSettingsSource, ConfigWriteError> {
    let text = match read(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(StartupSettingsSource {
                model: DEFAULT_MODEL.to_owned(),
                provider: None,
                catalog: Err("config.toml is missing. Create it in TANDRIO_HOME or ~/.tandrio before selecting a startup model.".into()),
            });
        }
        Err(err) => {
            return Err(ConfigWriteError::Io(format!(
                "{err}. Check the read permissions on config.toml."
            )))
        }
    };
    let doc = ConfigDocument::parse_with_path(Some(&text), Some(path))
        .map_err(|_| ConfigWriteError::InvalidToml)?;
    let catalog = load_catalog_for_display(
        &doc,
        &inputs.cli(),
        &inputs.env(),
        CredentialPolicy::RequireCredentials,
        None,
    )
    .map_err(|err| err.to_string());
    // A stale file selection must stay editable even if it no longer resolves.
    let resolved = catalog
        .as_ref()
        .ok()
        .and_then(|catalog| doc.startup_model(catalog).ok());
    let (model, provider) = match resolved {
        Some(selected) => (selected.model.id, Some(selected.route_name)),
        None => (
            doc.top_level_text("model")
                .unwrap_or(DEFAULT_MODEL)
                .to_owned(),
            doc.top_level_text("provider").map(str::to_owned),
        ),
    };
    Ok(StartupSettingsSource {
        model,
        provider,
        catalog,
    })
}

fn validate_startup_write(
    text: Option<&str>,
    path: &Path,
    inputs: &ProcessEndpointInputs,
    write: &StartupWrite,
) -> Result<(), ConfigWriteError> {
    let doc = ConfigDocument::parse_with_path(text, Some(path))
        .map_err(|_| ConfigWriteError::InvalidToml)?;
    let mut cli = inputs.cli();
    let mut env = inputs.env();
    let catalog =
        load_catalog_for_display(&doc, &cli, &env, CredentialPolicy::RequireCredentials, None)
            .map_err(|err| ConfigWriteError::Session(err.to_string()))?;
    // Check before editing. An implicit provider can synthesize an absent model
    // from the new top-level value, which would make a removed choice look valid.
    if !write.listed_in(&catalog) {
        return Err(ConfigWriteError::Session(
            "Model no longer available. Reopen /model and choose a configured model.".into(),
        ));
    }

    // Validate the next launch against the same locked snapshot. Keep endpoint
    // and credential overrides, but do not let a temporary model mask the file.
    let mut candidate = doc.source().clone().into_mut();
    candidate["model"] = toml_edit::value(write.model_id.as_str());
    if let Some(provider) = write.file_provider() {
        candidate["provider"] = toml_edit::value(provider);
    } else if write.clear_provider {
        candidate.remove("provider");
    }
    cli.model = None;
    env.model = None;
    let doc = ConfigDocument::parse_with_path(Some(&candidate.to_string()), Some(path))
        .map_err(|err| ConfigWriteError::Session(err.startup_diagnostic().format_single_line()))?;
    let launch = load_app_for_display(
        &cli,
        &env,
        &doc,
        path.parent(),
        CredentialPolicy::RequireCredentials,
    )
    .map_err(|err| ConfigWriteError::Session(err.to_string()))?;
    if launch.route_name != write.provider.as_deref().unwrap_or("default")
        || launch.model != write.model_id
    {
        return Err(ConfigWriteError::Session(
            "Model no longer available. Reopen /model and choose a configured model.".into(),
        ));
    }
    Ok(())
}

fn reload_startup_choices(rt: &mut SessionRuntime, view: &mut dyn SessionView) {
    if let Some(path) = rt.config_path.as_deref() {
        match read_startup_settings(path, &rt.route_memory.endpoint_inputs, |path| {
            std::fs::read_to_string(path)
        }) {
            Ok(StartupSettingsSource {
                model,
                provider,
                catalog,
            }) => {
                match catalog {
                    Ok(catalog) => {
                        for warning in &catalog.warnings {
                            if rt.shown_config_warnings.insert(warning.clone()) {
                                model_notice(view, &crate::config::catalog_warning(warning));
                            }
                        }
                        (rt.startup_model, rt.startup_choices) =
                            startup_selection(&model, provider.as_deref(), &catalog);
                        rt.startup_catalog_loaded = true;
                    }
                    Err(err) => {
                        model_notice(view, &err);
                        // Keep the last resolved catalog intact for a retry. The
                        // writer still validates the pair against the locked file.
                        if !rt.startup_catalog_loaded {
                            rt.startup_model = StartupWrite::from(model.as_str());
                            ensure_startup_choice(&mut rt.startup_choices, &rt.startup_model);
                        }
                    }
                }
            }
            Err(err) => model_notice(view, &format!("config.toml: {err}")),
        }
    }
}

pub(crate) fn show_settings(rt: &mut SessionRuntime, view: &mut dyn SessionView) {
    reload_startup_choices(rt, view);
    let snapshot = settings_snapshot(rt);
    if view.overlay(OverlayCommand::Open(OverlayOpen::Settings { snapshot }))
        == OverlayAck::Unhosted
    {
        view.system("settings require a TUI", SystemKind::Info);
    }
}

fn run_worktree_action(
    tandrio_dir: &Path,
    action: WorktreeSlashAction,
    interactive: bool,
    revision: Option<u64>,
) -> Result<WorktreeOutput, String> {
    use crate::worktree;
    match action {
        WorktreeSlashAction::List => {
            let entries = worktree::list_managed_worktrees(tandrio_dir)?;
            if entries.is_empty() {
                return Ok(WorktreeOutput::Empty);
            }
            if !interactive {
                return Ok(WorktreeOutput::Report(worktree::format_worktree_list(
                    &entries,
                )));
            }
            let rows = entries
                .into_iter()
                .map(|entry| {
                    let details = worktree::format_worktree_list(std::slice::from_ref(&entry));
                    use crate::ui::{WorktreeRow, WorktreeStatus};
                    let (status, locked) = match entry.status {
                        worktree::WorktreeVerifyStatus::Verified { dirty, locked, .. } => (
                            if dirty {
                                WorktreeStatus::Modified
                            } else {
                                WorktreeStatus::Clean
                            },
                            locked.is_some(),
                        ),
                        worktree::WorktreeVerifyStatus::Unverifiable { .. } => {
                            (WorktreeStatus::Unverifiable, false)
                        }
                    };
                    WorktreeRow {
                        name: entry.id,
                        status,
                        locked,
                        sessions: entry.owner_session_ids.len(),
                        details,
                    }
                })
                .collect();
            Ok(WorktreeOutput::List {
                revision,
                lines: rows,
            })
        }
        WorktreeSlashAction::Prune { dry_run } => {
            let report = worktree::prune_managed_worktrees(tandrio_dir, dry_run)?;
            if report.is_empty() {
                Ok(WorktreeOutput::Empty)
            } else {
                Ok(WorktreeOutput::Report(worktree::format_prune_report(
                    &report,
                )))
            }
        }
    }
}

impl SessionRuntime {
    pub(super) async fn probe_git_state(cwd: std::path::PathBuf) -> (bool, bool) {
        tokio::task::spawn_blocking(move || {
            let in_git = crate::worktree::is_git_repo(&cwd);
            let dirty = in_git && crate::worktree::is_git_dirty(&cwd);
            (in_git, dirty)
        })
        .await
        .unwrap_or((false, false))
    }

    pub(super) async fn check_fork_preconditions(&mut self, view: &mut dyn SessionView) -> bool {
        if self.active_ask.is_some() || !self.queued_asks.is_empty() {
            session_operation_error(view, "cannot fork while a permission prompt is pending. Wait for it to finish and try again.");
            return false;
        }
        if self.replace_phase.is_some() || delete_pending(&self.delete_rx, &self.after_cancel) {
            session_operation_error(
                view,
                "session operation in progress. Wait for it to finish and try again.",
            );
            return false;
        }
        if self.reload_rx.is_some() {
            session_operation_error(
                view,
                "cannot fork while reload is running. Wait for it to finish and try again.",
            );
            return false;
        }
        let tasks_busy = has_active_background_tasks(&self.handle);
        if session_busy(
            &self.queue,
            &self.compact_rx,
            &self.rewind_rx,
            &self.route_receipt,
        ) || tasks_busy
        {
            session_operation_error(
                view,
                reject_fork_message(
                    self.compact_rx.is_some(),
                    self.rewind_rx.is_some(),
                    self.route_receipt.is_some(),
                    tasks_busy,
                ),
            );
            return false;
        }
        if session_is_empty(&self.handle).await {
            session_operation_error(
                view,
                "cannot fork an empty session. Send a prompt before forking.",
            );
            return false;
        }
        true
    }

    pub(super) fn persist_worktree_preference(
        &mut self,
        pref: WorktreePreference,
        view: &mut dyn SessionView,
    ) -> bool {
        if write_or_toast(self.config_path.as_deref(), view, None, |path| {
            write_worktree_mode(path, pref)
        }) {
            self.worktree_mode = pref;
            refresh_settings_if_open(self, view);
            true
        } else {
            false
        }
    }

    pub(super) async fn start_new_session(
        &mut self,
        worktree: bool,
        source_dirty: bool,
        view: &mut dyn SessionView,
    ) {
        self.new_session_with_preference(worktree, source_dirty, None, false, view)
            .await;
    }

    pub(super) async fn new_session_with_preference(
        &mut self,
        worktree: bool,
        source_dirty: bool,
        remember: Option<WorktreePreference>,
        confirmed: bool,
        view: &mut dyn SessionView,
    ) {
        let current_empty = session_is_empty(&self.handle).await;
        if !worktree && current_empty && self.route_receipt.is_none() {
            if self.status.effort_auto {
                let _ = self.handle.set_effort_auto(false).await;
                self.status.effort_auto = self.handle.effort_auto();
                publish_model_footer(view, &self.status, &self.catalog);
            }
            if let Some(pref) = remember {
                if self.persist_worktree_preference(pref, view) {
                    ephemeral_info(
                        view,
                        &format!(
                            "Already in a new session · {}",
                            super::session_ops::PREFERENCE_SAVED
                        ),
                        ToastKind::Info,
                    );
                }
            } else {
                ephemeral_info(view, "Already in a new session", ToastKind::Info);
            }
            return;
        }
        if !confirmed
            && (self
                .handle
                .subagent_control()
                .is_some_and(|c| c.has_open_agents())
                || has_active_background_tasks(&self.handle)
                || !self.handle.running_descendant_task_ids().is_empty())
        {
            let choice = crate::ui::NewSessionChoice {
                source_session_id: self.handle.session_id(),
                worktree,
                remember,
            };
            if view.overlay(OverlayCommand::Open(OverlayOpen::NewSessionConfirm(choice)))
                == OverlayAck::Unhosted
            {
                session_operation_error(
                    view,
                    "Starting a new session would stop active subagents or background tasks. Wait for them to finish or stop them first.",
                );
            }
            return;
        }
        self.cancel_resume_scan();
        let cwd = self.handle.cwd();
        // Moving into a new worktree leaves the current directory; drop the
        // current session if nothing was ever said in it, as `/resume` does.
        let abandon_path = (worktree && current_empty).then(|| self.handle.session_path());
        let (create_worktree, post_replace, target_cwd) = if worktree {
            (
                Some(NewWorktreeSpec {
                    source_cwd: cwd.clone(),
                    session_path: self.handle.session_path(),
                    clone_deps: self.worktree_clone_deps,
                }),
                PostReplaceAction::NewWorktree {
                    source_cwd: cwd,
                    source_dirty,
                },
                None,
            )
        } else {
            (None, PostReplaceAction::None, Some(cwd))
        };
        request_session_replace(
            SessionReplaceRequest {
                remember,
                operation: UiOperation::Clearing,
                cwd: target_cwd,
                resume_path: None,
                abandon_path,
                create_worktree,
                post_replace,
            },
            &self.handle,
            &self.queue,
            &self.compact_rx,
            &self.rewind_rx,
            &self.route_receipt,
            &mut self.cancel_wait,
            &mut self.replace_phase,
            &self.factory,
            view,
        );
    }

    pub(super) async fn change_permission_mode(
        &mut self,
        view: &mut dyn SessionView,
        requested: (bool, bool, bool),
    ) {
        self.permission
            .apply_flags(requested.0, requested.1, requested.2);
        let (effective, trust) = self.refresh_and_sync_effective_permission(view).await;
        let _ = view.overlay(OverlayCommand::Close(OverlayKind::Permissions));
        refresh_settings_if_open(self, view);
        if requested != effective {
            let mode = crate::tui::permission_label(requested.0, requested.1, requested.2);
            let active = crate::tui::permission_label(effective.0, effective.1, effective.2);
            let reason = match trust {
                shell::WorkspaceTrust::Unknown => "workspace trust unknown",
                _ => "untrusted workspace",
            };
            ephemeral_info(
                view,
                &format!("{mode} selected · {active} active ({reason})"),
                ToastKind::Permission,
            );
        } else if requested == effective
            && effective == (false, false, true)
            && matches!(
                self.status.small_model,
                shell::SmallModelRoute::Unconfigured
            )
        {
            ephemeral_info(
                view,
                "Permission: auto · using main model (/model --small <model>)",
                permission_cycle_kind(effective.0, effective.1, effective.2),
            );
        } else {
            ephemeral_info(
                view,
                permission_cycle_notice(effective.0, effective.1, effective.2),
                permission_cycle_kind(effective.0, effective.1, effective.2),
            );
        }
    }
}

pub(crate) async fn apply_setting_cycle_async(
    rt: &mut SessionRuntime,
    id: SettingId,
    view: &mut dyn SessionView,
) {
    if matches!(id, SettingId::Permission) {
        let next = cycle(&settings_snapshot(rt), id);
        rt.change_permission_mode(
            view,
            (
                next.permission_bypass,
                next.permission_accept_edits,
                next.permission_auto,
            ),
        )
        .await;
        return;
    }
    apply_setting_cycle(rt, id, view);
}

pub(crate) fn apply_setting_cycle(
    rt: &mut SessionRuntime,
    id: SettingId,
    view: &mut dyn SessionView,
) {
    let next = cycle(&settings_snapshot(rt), id);
    apply_setting(rt, id, next, view);
}

pub(super) async fn select_setting(
    rt: &mut SessionRuntime,
    choice: crate::settings_menu::SettingChoice,
    view: &mut dyn SessionView,
) {
    let mut next = settings_snapshot(rt);
    let id = choice.apply(&mut next);
    if id == SettingId::Threshold && !(1..=100).contains(&next.threshold) {
        toast_config(view, Some(id), "Threshold must be between 1 and 100");
        return;
    }
    if id == SettingId::StartupModel && !next.startup_choices.contains(&next.startup_model) {
        toast_config(
            view,
            Some(id),
            "Model no longer available. Reopen /model and choose a configured model.",
        );
        refresh_settings_if_open(rt, view);
        return;
    }
    if id == SettingId::Permission {
        rt.change_permission_mode(
            view,
            (
                next.permission_bypass,
                next.permission_accept_edits,
                next.permission_auto,
            ),
        )
        .await;
    } else {
        apply_setting(rt, id, next, view);
    }
}

fn apply_setting(
    rt: &mut SessionRuntime,
    id: SettingId,
    next: SettingsSnapshot,
    view: &mut dyn SessionView,
) {
    let applied = match id {
        SettingId::Permission => {
            rt.permission.apply_flags(
                next.permission_bypass,
                next.permission_accept_edits,
                next.permission_auto,
            );
            let eff = rt.sync_effective_permission_view(view);
            ephemeral_info(
                view,
                permission_cycle_notice(eff.0, eff.1, eff.2),
                permission_cycle_kind(eff.0, eff.1, eff.2),
            );
            true
        }
        SettingId::FollowUp => {
            if !write_or_toast(rt.config_path.as_deref(), view, Some(id), |path| {
                write_follow_up_behavior(path, next.follow_up)
            }) {
                false
            } else {
                rt.follow_up = next.follow_up;
                view.set_follow_up_behavior(next.follow_up);
                let message = match next.follow_up {
                    FollowUpBehavior::Steer => "steer on · inject follow-ups mid-turn",
                    FollowUpBehavior::Queue => "steer off · queue until turn ends",
                };
                if view.hosts_overlays() {
                    view.setting_toast(
                        id,
                        message,
                        std::time::Duration::from_secs(2),
                        ToastKind::Info,
                    );
                } else {
                    view.system(message, SystemKind::Info);
                }
                true
            }
        }
        SettingId::StartupModel => match rt.config_path.clone() {
            None => {
                toast_config(
                    view,
                    Some(id),
                    "config.toml: missing config path. Set TANDRIO_HOME and restart Tandrio.",
                );
                false
            }
            Some(path) => {
                let write = &next.startup_model;
                let saved = write_startup_selection(
                    &path,
                    write.file_provider(),
                    &write.model_id,
                    write.clear_provider,
                    |text| {
                        validate_startup_write(text, &path, &rt.route_memory.endpoint_inputs, write)
                    },
                );
                if let Err(err) = saved {
                    reload_startup_choices(rt, view);
                    refresh_settings_if_open(rt, view);
                    toast_config(view, Some(id), &format!("config.toml: {err}"));
                    false
                } else {
                    rt.startup_model.clone_from(write);
                    true
                }
            }
        },
        SettingId::Threshold => {
            if !write_or_toast(rt.config_path.as_deref(), view, Some(id), |path| {
                write_top_level_u8(path, "auto_compact_threshold_percent", next.threshold)
            }) {
                false
            } else {
                rt.status.auto_compact_threshold_percent = next.threshold;
                rt.live_auto_compact_threshold
                    .store(next.threshold, Ordering::SeqCst);
                view.set_auto_compact_threshold_percent(next.threshold);
                rt.handle.set_auto_compact_threshold(next.threshold);
                true
            }
        }
        SettingId::RunEdit => {
            if !write_or_toast(rt.config_path.as_deref(), view, Some(id), |path| {
                write_top_level_string(path, "run_edit_cards", next.run_edit.as_str())
            }) {
                false
            } else {
                rt.run_edit = next.run_edit;
                view.set_run_edit_cards(next.run_edit);
                true
            }
        }
        SettingId::Timestamps => {
            if !write_or_toast(rt.config_path.as_deref(), view, Some(id), |path| {
                write_top_level_string(path, "show_timestamps", next.show_timestamps.as_str())
            }) {
                false
            } else {
                rt.show_timestamps = next.show_timestamps;
                view.set_show_timestamps(next.show_timestamps);
                true
            }
        }
        SettingId::Theme => {
            if !write_or_toast(rt.config_path.as_deref(), view, Some(id), |path| {
                write_top_level_string(path, "theme", next.theme.as_str())
            }) {
                false
            } else {
                rt.theme = next.theme;
                view.set_theme(next.theme);
                true
            }
        }
        SettingId::WorktreeMode => {
            if !write_or_toast(rt.config_path.as_deref(), view, Some(id), |path| {
                write_worktree_mode(path, next.worktree_mode)
            }) {
                false
            } else {
                rt.worktree_mode = next.worktree_mode;
                true
            }
        }
        SettingId::WorktreeCloneDeps => {
            if !write_or_toast(rt.config_path.as_deref(), view, Some(id), |path| {
                write_worktree_clone_deps(path, next.worktree_clone_deps)
            }) {
                false
            } else {
                rt.worktree_clone_deps = next.worktree_clone_deps;
                true
            }
        }
    };
    if applied {
        if !matches!(id, SettingId::Permission | SettingId::FollowUp) && view.hosts_overlays() {
            view.setting_toast(
                id,
                "Saved to config",
                std::time::Duration::from_millis(1500),
                ToastKind::Info,
            );
        }
        refresh_settings_if_open(rt, view);
    }
}

impl SessionRuntime {
    pub(crate) fn route_for_submit(&self, behavior: FollowUpBehavior) -> FollowUpRoute {
        match &self.running_key {
            Some(key) if behavior == FollowUpBehavior::Steer => FollowUpRoute::SteerCurrent {
                expected_target: key.clone(),
            },
            _ => FollowUpRoute::Queue,
        }
    }

    pub(crate) fn apply_prompt_lifecycle(
        &mut self,
        event: &SessionEvent,
        view: &mut dyn SessionView,
    ) {
        if let SessionEvent::PromptQueueState { running_key, .. } = event {
            self.running_key = running_key.clone();
        }
        match event {
            SessionEvent::PromptStarted {
                prompt_id,
                text,
                skill_name,
            } => {
                self.queue.unconfirmed.retain(|id| id != prompt_id);
                if self.echoed.insert(prompt_id.clone()) {
                    view.begin_turn();
                    match skill_name {
                        Some(name) => view.echo_skill_user(prompt_id, name, text),
                        None => view.echo_user(text),
                    }
                }
            }
            SessionEvent::PromptSteered { prompt_id, text } => {
                self.queue.unconfirmed.retain(|id| id != prompt_id);
                if self.echoed.insert(prompt_id.clone()) {
                    view.echo_user(text);
                }
            }
            SessionEvent::BackgroundWakeStarted { turn_id, .. } => {
                self.queue.unconfirmed.retain(|id| id != turn_id);
                view.begin_turn();
            }
            _ => {}
        }
    }

    fn active_presented_ask(
        &self,
        prompt_id: uuid::Uuid,
        view: &dyn SessionView,
    ) -> Option<&crate::permission_ui::PermissionAsk> {
        let ask = self
            .active_ask
            .as_ref()
            .filter(|ask| ask.prompt_id == prompt_id && !ask.reply.is_closed())?;
        if self.permission.presented_prompt() != Some(prompt_id) || !view.permission_presented() {
            return None;
        }
        Some(ask)
    }

    fn resolve_active_permission_decision(
        &mut self,
        prompt_id: uuid::Uuid,
        decision: PermissionDecision,
        view: &mut dyn SessionView,
    ) {
        let Some(ask) = self.active_ask.take() else {
            return;
        };
        debug_assert_eq!(ask.prompt_id, prompt_id);
        self.set_guidance_editing_prompt(None);
        dismiss_delete_overlay(&mut self.pending_delete, view);
        let allowed = matches!(
            decision,
            PermissionDecision::Allow | PermissionDecision::AllowSession
        );
        if ask.is_once() {
            ask.respond_once(allowed);
        } else {
            let _ = ask.respond_standard(decision);
        }
        view.permission_resolved(allowed);
        super::session_ops::promote_permission_ask(self, view);
    }

    pub(crate) fn answer_permission_action(
        &mut self,
        prompt_id: uuid::Uuid,
        action: crate::ui::PermissionAction,
        view: &mut dyn SessionView,
    ) {
        let Some(ask) = self.active_presented_ask(prompt_id, view) else {
            return;
        };
        let reusable = ask.allows_reusable();
        let can_guide = ask.has_active_turn();
        match action {
            crate::ui::PermissionAction::AllowOnce => {
                self.resolve_active_permission_decision(prompt_id, PermissionDecision::Allow, view);
            }
            crate::ui::PermissionAction::AllowSession => {
                if !reusable {
                    return;
                }
                self.resolve_active_permission_decision(
                    prompt_id,
                    PermissionDecision::AllowSession,
                    view,
                );
            }
            crate::ui::PermissionAction::Deny => {
                self.resolve_active_permission_decision(prompt_id, PermissionDecision::Deny, view);
            }
            crate::ui::PermissionAction::EditGuidance => {
                if !can_guide {
                    return;
                }
                self.set_guidance_editing_prompt(Some(prompt_id));
                view.set_permission_guidance(prompt_id, true);
            }
            crate::ui::PermissionAction::CancelGuidance => {
                if self.guidance_editing_prompt == Some(prompt_id) {
                    self.set_guidance_editing_prompt(None);
                    view.set_permission_guidance(prompt_id, false);
                }
            }
            crate::ui::PermissionAction::SubmitGuidance(text) => {
                if !can_guide || text.trim().is_empty() {
                    return;
                }
                let Some(ask) = self.active_ask.take() else {
                    return;
                };
                self.set_guidance_editing_prompt(None);
                dismiss_delete_overlay(&mut self.pending_delete, view);
                let _ = ask.respond_with_guidance(text);
                view.permission_resolved(false);
                super::session_ops::promote_permission_ask(self, view);
            }
        }
    }

    pub(crate) fn answer_permission_line(
        &mut self,
        prompt_id: uuid::Uuid,
        line: &str,
        view: &mut dyn SessionView,
    ) {
        let Some(ask) = self.active_presented_ask(prompt_id, view) else {
            return;
        };
        if self.guidance_editing_prompt == Some(prompt_id) {
            if !line.trim().is_empty() {
                self.answer_permission_action(
                    prompt_id,
                    crate::ui::PermissionAction::SubmitGuidance(line.to_string()),
                    view,
                );
            }
            return;
        }
        let reusable = ask.allows_reusable();
        let can_guide = ask.has_active_turn();
        let action = match line.trim() {
            "y" | "Y" => crate::ui::PermissionAction::AllowOnce,
            "a" | "A" if reusable => crate::ui::PermissionAction::AllowSession,
            "n" | "N" => crate::ui::PermissionAction::Deny,
            "c" | "C" if can_guide => crate::ui::PermissionAction::EditGuidance,
            "1" => crate::ui::PermissionAction::AllowOnce,
            "2" if reusable => crate::ui::PermissionAction::AllowSession,
            "2" => crate::ui::PermissionAction::Deny,
            "3" if reusable => crate::ui::PermissionAction::Deny,
            "3" if can_guide => crate::ui::PermissionAction::EditGuidance,
            "4" if reusable && can_guide => crate::ui::PermissionAction::EditGuidance,
            _ => return,
        };
        self.answer_permission_action(prompt_id, action, view);
    }

    pub(super) async fn close_completed_subagent(
        &mut self,
        root_session_id: &str,
        session_id: &str,
        view: &mut dyn SessionView,
    ) {
        if !view.hosts_overlays()
            || root_session_id != self.handle.session_id()
            || view.permission_view_session_id().as_deref() != Some(root_session_id)
            || self.replaying_route_inputs
            || self.route_receipt.is_some()
            || self.replace_phase.is_some()
            || delete_pending(&self.delete_rx, &self.after_cancel)
            || self.pending_rewind.is_some()
            || self.rewind_rx.is_some()
            || self.reload_rx.is_some()
            || self.active_ask.is_some()
            || self.active_question.is_some()
        {
            session_operation_error(
                view,
                "Close a completed subagent from the active root session",
            );
            return;
        }
        match self.handle.close_completed_subagent(session_id).await {
            Ok(report) if report.is_clean() => {
                view.system(&format!("Subagent closed · {session_id}"), SystemKind::Info);
            }
            Ok(_) => session_operation_error(
                view,
                &format!("Subagent cleanup unconfirmed · {session_id}"),
            ),
            Err(error) => session_operation_error(view, &format!("Cannot close subagent: {error}")),
        }
    }

    pub(super) async fn apply_model_selection(
        &mut self,
        id: Option<ModelTarget>,
        view: &mut dyn SessionView,
    ) {
        if let Some(pending) = start_model_switch(
            &self.handle,
            id,
            &self.route_receipt,
            &self.queue,
            &self.compact_rx,
            &self.rewind_rx,
            &self.skills_rx,
            &self.reload_rx,
            self.config_path.as_deref(),
            &mut self.catalog,
            &mut self.shown_config_warnings,
            &mut self.route_memory,
            &mut self.status,
            &mut self.route_request_sequence,
            view,
        )
        .await
        {
            self.route_input_replay_cancelled = false;
            self.route_receipt = Some(pending);
        }
    }

    pub(super) async fn apply_small_model_selection(
        &mut self,
        id: Option<ModelTarget>,
        view: &mut dyn SessionView,
    ) {
        handle_small_model_command(
            &self.handle,
            id,
            &self.route_receipt,
            &self.queue,
            &self.compact_rx,
            &self.rewind_rx,
            &self.skills_rx,
            &self.reload_rx,
            self.config_path.as_deref(),
            &mut self.catalog,
            &mut self.shown_config_warnings,
            &mut self.route_memory,
            &mut self.status,
            view,
        )
        .await;
    }

    pub(crate) async fn handle_line(
        &mut self,
        line: String,
        view: &mut dyn SessionView,
    ) -> Option<i32> {
        self.handle_line_with_route(line, view, self.follow_up)
            .await
    }

    pub(crate) async fn handle_line_with_route(
        &mut self,
        line: String,
        view: &mut dyn SessionView,
        behavior: FollowUpBehavior,
    ) -> Option<i32> {
        if let Some(target) = self.pending_rewind {
            match line.trim() {
                "y" | "Y" => {
                    self.pending_rewind = None;
                    let _ = view.overlay(OverlayCommand::Close(OverlayKind::Rewind));
                    start_rewind(&self.handle, Some(target), &mut self.rewind_rx);
                }
                "n" | "N" => {
                    self.pending_rewind = None;
                    let _ = view.overlay(OverlayCommand::Close(OverlayKind::Rewind));
                }
                _ => {}
            }
            return None;
        }

        // Queued composer and untagged line events cannot answer a permission prompt.
        if self.active_ask.is_some() {
            return None;
        }

        if shell::slash_commands::parse_interactive_subagent_close(&line).is_some() {
            session_operation_error(
                view,
                "Use /subagents close <session_id> with Enter in the root composer",
            );
            return None;
        }

        if let Some(part) = split_continuation(&line) {
            self.pending_line = Some(match self.pending_line.take() {
                Some(buf) => format!("{buf}\n{part}"),
                None => part,
            });
            return None;
        }

        let text = match self.pending_line.take() {
            Some(buf) => format!("{buf}\n{line}"),
            None => line,
        };

        if text.trim_end() == "/rewind retry" {
            if self.rewind_rx.is_some()
                || self.queue.busy()
                || self.compact_rx.is_some()
                || self.route_receipt.is_some()
                || self.reload_rx.is_some()
            {
                session_operation_error(
                    view,
                    "Wait for the current operation before refreshing history",
                );
            } else if !self.stale_history {
                ephemeral_info(view, "History is up to date", ToastKind::Info);
            } else {
                view.set_history_notice(Some(crate::ui::HistoryNotice::Refreshing));
                self.rewind_rx = Some(super::runtime::RewindOperation::refresh(
                    &self.handle,
                    None,
                    false,
                ));
            }
            return None;
        }

        if let Some(cmd) = parse_tui_changes_command(&text) {
            match cmd {
                TuiChangesCommand::Open => open_changes_overlay_or_text(&self.handle, view),
                TuiChangesCommand::InvalidUsage => {
                    session_operation_error(view, "invalid usage for /changes; usage: /changes");
                }
            }
            return None;
        }

        match parse_input(&text) {
            ParsedInput::Empty => {}
            ParsedInput::Prompt(text) => {
                if self.rewind_rx.is_some() {
                    session_operation_error(view, reject_rewind_message(true));
                    return None;
                }
                let busy = self.queue.busy()
                    || self.compact_rx.is_some()
                    || self.reload_rx.is_some()
                    || self.route_receipt.is_some();
                if !busy {
                    view.echo_user(&text);
                    view.begin_turn();
                }
                let prompt_id = send_prompt(&self.handle, text, self.route_for_submit(behavior));
                if !busy {
                    self.echoed.insert(prompt_id.clone());
                    self.queue.mark_submitted(prompt_id.clone());
                }
                self.queue.note_unconfirmed(prompt_id);
                view.set_queue(&self.queue);
            }
            ParsedInput::Slash(SlashCommand::Help) => {
                show_help(view, &self.handle.session_id());
            }
            ParsedInput::Slash(SlashCommand::Permissions { mode }) => match mode {
                None => {
                    let (eff, trust) = self.refresh_and_sync_effective_permission(view).await;
                    let current = shell::PermissionMode::from_flags(eff.0, eff.1, eff.2);
                    let configured = self.configured_permission();
                    if matches!(
                        view.overlay(OverlayCommand::Open(OverlayOpen::Permissions {
                            trust,
                            configured
                        })),
                        OverlayAck::Unhosted
                    ) {
                        for (choice_mode, token, detail) in crate::tui::PERMISSION_CHOICES {
                            let prefix = if choice_mode == current {
                                "› "
                            } else if choice_mode == configured {
                                "· "
                            } else {
                                "  "
                            };
                            let detail = if choice_mode.effective_for_trust(trust) != choice_mode {
                                "Limited by workspace trust"
                            } else {
                                detail
                            };
                            view.system(&format!("{prefix}{token} — {detail}"), SystemKind::Info);
                        }
                    }
                }
                Some(target) => {
                    self.change_permission_mode(view, target.flags()).await;
                }
            },
            ParsedInput::Slash(SlashCommand::Resume) => {
                open_session_picker(self, view);
            }
            ParsedInput::Slash(SlashCommand::Fork { worktree, title }) => {
                if !self.check_fork_preconditions(view).await {
                    return None;
                }
                let skip_probe = matches!(worktree, Some(false))
                    || (worktree.is_none() && self.worktree_mode == WorktreePreference::Never);
                if skip_probe {
                    // Staying in place never needs Git state; avoid a blocking
                    // `git status` on large repositories.
                    self.cancel_resume_scan();
                    start_fork_replace(
                        &self.handle,
                        false,
                        self.worktree_clone_deps,
                        false,
                        title,
                        &self.factory,
                        &mut self.replace_phase,
                        view,
                    );
                    return None;
                }
                let (in_git, dirty) = Self::probe_git_state(self.handle.cwd()).await;
                match worktree {
                    Some(true) if !in_git => {
                        session_operation_error(
                            view,
                            "cannot create worktree: not in a git repository. Open a Git repository or omit --worktree.",
                        );
                    }
                    Some(wt) => {
                        self.cancel_resume_scan();
                        start_fork_replace(
                            &self.handle,
                            wt,
                            self.worktree_clone_deps,
                            wt && dirty,
                            title,
                            &self.factory,
                            &mut self.replace_phase,
                            view,
                        );
                    }
                    None if !in_git => {
                        self.cancel_resume_scan();
                        start_fork_replace(
                            &self.handle,
                            false,
                            self.worktree_clone_deps,
                            false,
                            title,
                            &self.factory,
                            &mut self.replace_phase,
                            view,
                        );
                    }
                    None => match self.worktree_mode {
                        WorktreePreference::Always => {
                            self.cancel_resume_scan();
                            start_fork_replace(
                                &self.handle,
                                true,
                                self.worktree_clone_deps,
                                dirty,
                                title,
                                &self.factory,
                                &mut self.replace_phase,
                                view,
                            );
                        }
                        WorktreePreference::Never => {
                            self.cancel_resume_scan();
                            start_fork_replace(
                                &self.handle,
                                false,
                                self.worktree_clone_deps,
                                false,
                                title,
                                &self.factory,
                                &mut self.replace_phase,
                                view,
                            );
                        }
                        WorktreePreference::Ask => {
                            if view.overlay(OverlayCommand::Open(OverlayOpen::Fork {
                                kind: WorktreeChoiceKind::Fork,
                                title: title.clone(),
                                dirty,
                            })) == OverlayAck::Unhosted
                            {
                                self.cancel_resume_scan();
                                start_fork_replace(
                                    &self.handle,
                                    false,
                                    self.worktree_clone_deps,
                                    false,
                                    title,
                                    &self.factory,
                                    &mut self.replace_phase,
                                    view,
                                );
                            }
                        }
                    },
                }
            }
            ParsedInput::Slash(SlashCommand::Compact { focus }) => {
                if self.reload_rx.is_some() {
                    session_operation_error(view, "cannot compact while reload is running. Wait for it to finish and try again.");
                    return None;
                }
                if self.route_receipt.is_some() {
                    session_operation_error(
                        view,
                        "cannot compact while model switch is in progress. Wait for it to finish and try again.",
                    );
                    return None;
                }
                if session_busy(
                    &self.queue,
                    &self.compact_rx,
                    &self.rewind_rx,
                    &self.route_receipt,
                ) {
                    session_operation_error(
                        view,
                        reject_compact_message(self.compact_rx.is_some()),
                    );
                    return None;
                }
                let (tx, rx) = oneshot::channel();
                self.handle.send(SessionCommand::Compact {
                    focus,
                    respond_to: tx,
                });
                self.compact_rx = Some(rx);
            }
            ParsedInput::Slash(SlashCommand::Rewind) => {
                if self.reload_rx.is_some() {
                    session_operation_error(view, "cannot rewind while reload is running. Wait for it to finish and try again.");
                    return None;
                }
                if self.route_receipt.is_some() {
                    session_operation_error(
                        view,
                        "cannot rewind while model switch is in progress. Wait for it to finish and try again.",
                    );
                    return None;
                }
                if session_busy(
                    &self.queue,
                    &self.compact_rx,
                    &self.rewind_rx,
                    &self.route_receipt,
                ) {
                    session_operation_error(view, reject_rewind_message(self.rewind_rx.is_some()));
                    return None;
                }
                let items = match self.handle.rewind_history().await {
                    Ok(items) => items,
                    Err(err) => {
                        session_operation_error(
                            view,
                            &format!("rewind history is unavailable: {err}. Reopen the session and retry /rewind."),
                        );
                        return None;
                    }
                };
                let picks = rewind_picks_from_items(&items);
                if picks.is_empty() {
                    ephemeral_info(view, "no rewind points recorded yet", ToastKind::Info);
                    return None;
                }
                let last = picks.last().expect("non-empty rewind picks").prompt_index;
                self.pending_rewind = Some(last);
                let preview = match self.handle.rewind_preview().await {
                    Ok(preview) => preview,
                    Err(err) => {
                        self.pending_rewind = None;
                        session_operation_error(
                            view,
                            &format!("rewind history is unavailable: {err}. Reopen the session and retry /rewind."),
                        );
                        return None;
                    }
                };
                view.set_rewind_preview(preview);
                let _ = view.overlay(OverlayCommand::Open(OverlayOpen::RewindPicker {
                    points: picks,
                }));
            }
            ParsedInput::Slash(SlashCommand::New { worktree }) => {
                if self.replace_phase.is_some()
                    || delete_pending(&self.delete_rx, &self.after_cancel)
                {
                    session_operation_error(
                        view,
                        "session operation in progress. Wait for it to finish and try again.",
                    );
                    return None;
                }
                if self.reload_rx.is_some() {
                    session_operation_error(
                        view,
                        "cannot start a new session while reload is running. Wait for it to finish and try again.",
                    );
                    return None;
                }
                let skip_probe = matches!(worktree, Some(false))
                    || (worktree.is_none() && self.worktree_mode == WorktreePreference::Never);
                if skip_probe {
                    // Staying in place never needs Git state; avoid a blocking
                    // `git status` on large repositories.
                    self.start_new_session(false, false, view).await;
                    return None;
                }
                let (in_git, dirty) = Self::probe_git_state(self.handle.cwd()).await;
                match worktree {
                    Some(true) if !in_git => {
                        session_operation_error(
                            view,
                            "cannot create worktree: not in a git repository. Open a Git repository or omit --worktree.",
                        );
                    }
                    Some(true) => {
                        self.start_new_session(true, dirty, view).await;
                    }
                    Some(false) => {
                        self.start_new_session(false, false, view).await;
                    }
                    None if !in_git => {
                        self.start_new_session(false, false, view).await;
                    }
                    None => match self.worktree_mode {
                        WorktreePreference::Always => {
                            self.start_new_session(true, dirty, view).await;
                        }
                        WorktreePreference::Never => {
                            self.start_new_session(false, false, view).await;
                        }
                        WorktreePreference::Ask => {
                            if view.overlay(OverlayCommand::Open(OverlayOpen::Fork {
                                kind: WorktreeChoiceKind::New,
                                title: None,
                                dirty,
                            })) == OverlayAck::Unhosted
                            {
                                self.start_new_session(false, false, view).await;
                            }
                        }
                    },
                }
            }
            ParsedInput::Slash(SlashCommand::Clear) => {
                if self.reload_rx.is_some() {
                    session_operation_error(view, "cannot clear while reload is running. Wait for it to finish and try again.");
                    return None;
                }
                self.start_new_session(false, false, view).await;
            }
            ParsedInput::Slash(SlashCommand::Worktree(action)) => {
                if self.worktree_rx.is_some() {
                    session_operation_error(view, "worktree command already in progress. Wait for it to finish and try again.");
                    return None;
                }
                let tandrio_dir = match super::session_ops::tandrio_dir_for_session_path(
                    &self.handle.session_path(),
                ) {
                    Ok(dir) => dir,
                    Err(err) => {
                        session_operation_error(view, &err);
                        return None;
                    }
                };
                let revision = view.worktree_revision();
                let interactive = view.hosts_overlays();
                if let Some(saved) = self.deferred_worktrees.take() {
                    if matches!(action, WorktreeSlashAction::List)
                        && revision.is_some()
                        && interactive
                        && saved.at.elapsed() < std::time::Duration::from_secs(30)
                    {
                        view.overlay(OverlayCommand::Open(OverlayOpen::Worktrees {
                            lines: saved.lines,
                        }));
                        return None;
                    }
                }
                let (tx, rx) = oneshot::channel();
                tokio::task::spawn_blocking(move || {
                    let _ = tx.send(run_worktree_action(
                        &tandrio_dir,
                        action,
                        interactive,
                        revision,
                    ));
                });
                self.worktree_rx = Some(rx);
            }
            ParsedInput::Slash(SlashCommand::Delete) => {
                if self.rewind_rx.is_some() {
                    session_operation_error(view, "cannot delete while rewind is running. Wait for it to finish and try again.");
                } else if self.reload_rx.is_some() {
                    session_operation_error(view, "cannot delete while reload is running. Wait for it to finish and try again.");
                } else {
                    self.pending_delete = true;
                    let _ = view.overlay(OverlayCommand::Open(OverlayOpen::Delete));
                }
            }
            ParsedInput::Slash(SlashCommand::Exit) => {
                self.cancel_resume_scan();
                if self.rewind_rx.is_some() {
                    remember_exit_after_cancel(&mut self.after_cancel, 0);
                } else if cancellable_busy(&self.queue, &self.compact_rx, &self.route_receipt) {
                    request_cancel(
                        &self.handle,
                        &mut self.cancel_wait,
                        super::session_ops::CancelPurpose::Shutdown,
                    );
                    if self.queue.busy() || self.route_receipt.is_some() {
                        view.set_cancelling();
                    }
                    remember_exit_after_cancel(&mut self.after_cancel, 0);
                } else {
                    let warnings = handle_exit_with_warnings(&self.handle, false).await;
                    view.add_exit_warnings(warnings);
                    return Some(0);
                }
            }
            ParsedInput::Slash(SlashCommand::McpList) => {
                open_mcps_overlay(view, &self.mcp_cache, &mcp_tools_map(&self.handle));
            }
            ParsedInput::Slash(SlashCommand::McpReconnect(server)) => {
                start_mcp_reconnect(
                    &self.handle,
                    &self.queue,
                    &self.compact_rx,
                    &self.rewind_rx,
                    &self.route_receipt,
                    &self.reload_rx,
                    &mut self.mcp_rx,
                    view,
                    server,
                );
            }
            ParsedInput::Slash(SlashCommand::Subagents) => {
                open_subagents_overlay_or_text(&self.handle, view).await;
            }
            ParsedInput::Slash(SlashCommand::Agents) => {
                open_agents_overlay_or_text(&self.handle, view);
            }
            ParsedInput::Slash(SlashCommand::SkillsList) => {
                open_skills_overlay(
                    view,
                    &self.skills_cache,
                    &self.handle.skills_diagnostics(),
                    &self.handle.cwd(),
                    dirs::home_dir().as_deref(),
                    self.skill_user_dir.as_deref(),
                    self.skill_home.as_deref(),
                );
            }
            ParsedInput::Slash(SlashCommand::Reload) => {
                start_resources_reload(
                    &self.handle,
                    &self.queue,
                    &self.compact_rx,
                    &self.rewind_rx,
                    &self.route_receipt,
                    &self.mcp_rx,
                    &self.skills_rx,
                    &self.skill_toggle_rx,
                    &mut self.reload_rx,
                    view,
                );
            }
            ParsedInput::Slash(SlashCommand::SkillsReload) => {
                start_skills_reload(
                    &self.handle,
                    &self.queue,
                    &self.compact_rx,
                    &self.rewind_rx,
                    &self.route_receipt,
                    &self.reload_rx,
                    &mut self.skills_rx,
                    view,
                );
            }
            ParsedInput::Slash(SlashCommand::SkillInvoke { name, args }) => {
                if self.reload_rx.is_some() {
                    session_operation_error(
                        view,
                        "reload is already running. Wait for it to finish and try again.",
                    );
                    return None;
                }
                if self
                    .ensure_fresh_skill_for_dirty(view, &name)
                    .await
                    .is_err()
                {
                    return None;
                }
                try_invoke_skill(
                    &self.handle,
                    &mut self.queue,
                    &mut self.echoed,
                    &self.compact_rx,
                    &self.rewind_rx,
                    &self.route_receipt,
                    &self.skills_cache,
                    view,
                    name,
                    args,
                    text,
                    Vec::new(),
                );
            }
            ParsedInput::Slash(SlashCommand::Copy) => {
                handle_copy_command(&self.handle, view).await;
            }
            ParsedInput::Slash(SlashCommand::Status) => {
                let (_, trust) = self.refresh_and_sync_effective_permission(view).await;
                handle_status_command_with_flags(
                    &self.handle,
                    self.configured_permission(),
                    trust,
                    &self.status,
                    self.follow_up,
                    view,
                );
            }
            ParsedInput::Slash(SlashCommand::Context) => {
                show_context_report(self.handle.context_snapshot().await, view);
            }
            ParsedInput::Slash(SlashCommand::Model { id }) => {
                self.apply_model_selection(id.map(ModelTarget::Command), view)
                    .await;
            }
            ParsedInput::Slash(SlashCommand::SmallModel { id }) => {
                self.apply_small_model_selection(id.map(ModelTarget::Command), view)
                    .await;
            }
            ParsedInput::Slash(SlashCommand::Effort { level }) => {
                if self.route_receipt.is_some() {
                    model_notice(
                        view,
                        "Model switch already in progress. Wait for it to finish and try again.",
                    );
                    return None;
                }
                if handle_effort_command(
                    &self.handle,
                    level,
                    &mut self.status,
                    &mut self.catalog,
                    &mut self.route_memory,
                    self.config_path.as_deref(),
                    view,
                )
                .await
                {
                    self.sync_status_from_committed().await;
                    publish_model_footer(view, &self.status, &self.catalog);
                    view.set_context_window(self.status.context_window);
                }
            }
            ParsedInput::Slash(SlashCommand::Rename { title, reset }) => {
                handle_rename_command(&self.handle, title, reset, &self.status.small_model, view)
                    .await;
            }
            ParsedInput::Slash(SlashCommand::Queue) => {
                handle_queue_command(&self.queue, view);
            }
            ParsedInput::Slash(SlashCommand::Steer) => {
                let next = match self.follow_up {
                    FollowUpBehavior::Queue => FollowUpBehavior::Steer,
                    FollowUpBehavior::Steer => FollowUpBehavior::Queue,
                };
                if let Some(path) = self.config_path.as_deref() {
                    if let Err(err) = write_follow_up_behavior(path, next) {
                        session_operation_error(view, &err.to_string());
                        return None;
                    }
                }
                self.follow_up = next;
                view.set_follow_up_behavior(next);
                ephemeral_info(
                    view,
                    match next {
                        FollowUpBehavior::Steer => "steer on · inject follow-ups mid-turn",
                        FollowUpBehavior::Queue => "steer off · queue until turn ends",
                    },
                    ToastKind::Info,
                );
            }
            ParsedInput::Slash(SlashCommand::Settings) => {
                self.refresh_and_sync_effective_permission(view).await;
                show_settings(self, view);
            }
            ParsedInput::Slash(SlashCommand::Tasks) => {
                self.task_refresh_error = None;
                open_tasks_overlay(&self.handle, view).await;
            }
            ParsedInput::Slash(SlashCommand::InvalidUsage { command, usage }) => {
                session_operation_error(
                    view,
                    &format!("invalid usage for {command}; usage: {usage}"),
                );
            }
            ParsedInput::Slash(SlashCommand::Unknown(cmd)) => {
                if is_removed_skill_slash(&cmd) {
                    ephemeral_info(view, SKILL_GONE, ToastKind::Info);
                    return None;
                }
                if let Some((name, args)) = unknown_skill_parts(&cmd) {
                    if self
                        .ensure_fresh_skill_for_dirty(view, &name)
                        .await
                        .is_err()
                    {
                        return None;
                    }
                    if cached_skill(&self.skills_cache, &name).is_some() {
                        if self.reload_rx.is_some() {
                            session_operation_error(
                                view,
                                "reload is already running. Wait for it to finish and try again.",
                            );
                            return None;
                        }
                        try_invoke_skill(
                            &self.handle,
                            &mut self.queue,
                            &mut self.echoed,
                            &self.compact_rx,
                            &self.rewind_rx,
                            &self.route_receipt,
                            &self.skills_cache,
                            view,
                            name,
                            args,
                            text,
                            Vec::new(),
                        );
                        return None;
                    }
                }
                ephemeral_info(
                    view,
                    &format!("unknown command: {cmd}. Run /help to see available commands."),
                    ToastKind::Info,
                );
            }
        }
        None
    }

    async fn ensure_fresh_skill_for_dirty(
        &mut self,
        view: &mut dyn SessionView,
        _name: &str,
    ) -> Result<(), ()> {
        if self.rewind_rx.is_none() && self.handle.skills_dirty() {
            match self
                .handle
                .preview_fresh_skills(&tokio_util::sync::CancellationToken::new())
                .await
            {
                Ok(fresh) => {
                    sync_skills_cache_and_view(
                        view,
                        &self.handle,
                        &mut self.skills_cache,
                        Some(fresh),
                        self.skill_user_dir.as_deref(),
                        self.skill_home.as_deref(),
                    );
                }
                Err(err) => {
                    session_operation_error(view, &err);
                    return Err(());
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn handle_submission(
        &mut self,
        submission: crate::ui::Submission,
        view: &mut dyn SessionView,
        behavior: FollowUpBehavior,
    ) -> Option<i32> {
        if !submission.image_spans.is_empty()
            && shell::slash_commands::parse_interactive_subagent_close(&submission.command_text)
                .is_some()
        {
            session_operation_error(
                view,
                "Use /subagents close <session_id> with Enter in the root composer",
            );
            return None;
        }
        if submission.image_spans.is_empty()
            || self.pending_rewind.is_some()
            || self.active_ask.is_some()
        {
            return self
                .handle_line_with_route(submission.text, view, behavior)
                .await;
        }
        if protocol::validate_image_spans(&submission.text, &submission.image_spans).is_err() {
            return None;
        }
        let crate::ui::Submission {
            text,
            image_spans,
            command_text,
        } = submission;
        if parse_tui_changes_command(&command_text).is_some() {
            ephemeral_info(view, "This command does not accept images", ToastKind::Info);
            return None;
        }
        match parse_input(&command_text) {
            ParsedInput::Slash(SlashCommand::SkillInvoke { name, args }) => {
                if self.reload_rx.is_some() {
                    session_operation_error(
                        view,
                        "reload is already running. Wait for it to finish and try again.",
                    );
                    return None;
                }
                if self
                    .ensure_fresh_skill_for_dirty(view, &name)
                    .await
                    .is_err()
                {
                    return None;
                }
                try_invoke_skill(
                    &self.handle,
                    &mut self.queue,
                    &mut self.echoed,
                    &self.compact_rx,
                    &self.rewind_rx,
                    &self.route_receipt,
                    &self.skills_cache,
                    view,
                    name,
                    args,
                    text,
                    image_spans,
                );
            }
            ParsedInput::Slash(SlashCommand::Unknown(cmd)) => {
                if !is_removed_skill_slash(&cmd) {
                    if let Some((name, args)) = unknown_skill_parts(&cmd) {
                        if self
                            .ensure_fresh_skill_for_dirty(view, &name)
                            .await
                            .is_err()
                        {
                            return None;
                        }
                        if cached_skill(&self.skills_cache, &name).is_some() {
                            if self.reload_rx.is_some() {
                                session_operation_error(view, "reload is already running. Wait for it to finish and try again.");
                                return None;
                            }
                            try_invoke_skill(
                                &self.handle,
                                &mut self.queue,
                                &mut self.echoed,
                                &self.compact_rx,
                                &self.rewind_rx,
                                &self.route_receipt,
                                &self.skills_cache,
                                view,
                                name,
                                args,
                                text,
                                image_spans,
                            );
                            return None;
                        }
                    }
                }
                self.send_image_prompt(text, image_spans, view, behavior);
            }
            ParsedInput::Slash(_) | ParsedInput::Empty | ParsedInput::Prompt(_) => {
                self.send_image_prompt(text, image_spans, view, behavior);
            }
        }
        None
    }

    fn send_image_prompt(
        &mut self,
        text: String,
        image_spans: Vec<protocol::ImageSpan>,
        view: &mut dyn SessionView,
        behavior: FollowUpBehavior,
    ) {
        if self.rewind_rx.is_some() {
            session_operation_error(view, reject_rewind_message(true));
            return;
        }
        let busy = self.queue.busy()
            || self.compact_rx.is_some()
            || self.reload_rx.is_some()
            || self.route_receipt.is_some();
        if !busy {
            view.echo_user(&text);
            view.begin_turn();
        }
        let prompt_id = send_prompt_with_images(
            &self.handle,
            text,
            image_spans,
            self.route_for_submit(behavior),
        );
        if !busy {
            self.echoed.insert(prompt_id.clone());
            self.queue.mark_submitted(prompt_id.clone());
        }
        self.queue.note_unconfirmed(prompt_id);
        view.set_queue(&self.queue);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_syntax_failure_keeps_invalid_toml_classification() {
        let result = read_startup_settings(
            Path::new("config.toml"),
            &ProcessEndpointInputs::default(),
            |_| Ok("[[[".into()),
        );
        assert!(matches!(result, Err(ConfigWriteError::InvalidToml)));
    }

    #[test]
    fn settings_reload_names_the_rejected_provider() {
        let inputs = ProcessEndpointInputs::default();
        let path = Path::new("/example/config.toml");
        let source = read_startup_settings(path, &inputs, |_| {
            Ok("[[providers]]\nid='relay'\nbase_url='https://example.invalid'\n".into())
        })
        .unwrap();
        let message = source.catalog.unwrap_err();
        assert!(
            message.contains("provider 'relay'")
                && message.contains("api_key_env")
                && !message.contains("TANDRIO_API_KEY"),
            "{message}"
        );
    }

    #[test]
    fn settings_selection_uses_one_config_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let first = r#"
provider = "first"
model = "first-model"

[[providers]]
id = "first"
auth = "none"
base_url = "https://first.invalid/v1"
models = [{ id = "first-model" }]
"#;
        std::fs::write(&path, first).unwrap();
        let source = read_startup_settings(&path, &ProcessEndpointInputs::default(), |path| {
            let snapshot = std::fs::read_to_string(path)?;
            crate::write_config_atomic(path, &first.replace("first", "second"), false)?;
            Ok(snapshot)
        })
        .unwrap();
        let catalog = source.catalog.unwrap();
        assert_eq!(source.model, "first-model");
        assert_eq!(source.provider.as_deref(), Some("first"));
        assert_eq!(catalog.providers.len(), 1);
        assert_eq!(catalog.providers[0].route_name, "first");
        let (selected, writes) =
            startup_selection(&source.model, source.provider.as_deref(), &catalog);
        assert_eq!(selected.label(), "first-model [first]");
        assert_eq!(writes, [selected]);
        assert_eq!(writes[0].provider.as_deref(), Some("first"));
        assert_eq!(writes[0].model_id, "first-model");
    }
}
