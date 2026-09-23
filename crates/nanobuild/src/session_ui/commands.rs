use shell::{FollowUpRoute, SessionCommand, SessionEvent, SessionHandle};
use tokio::sync::oneshot;

use crate::config::{write_follow_up_behavior, FollowUpBehavior};
use crate::input::{parse_input, split_continuation, ParsedInput, SlashCommand, SKILL_GONE};
use crate::tui::{permission_toggle_kind, permission_toggle_notice, SystemKind, ToastKind};
use crate::ui::{OverlayCommand, OverlayKind, OverlayOpen, SessionView};
use tools::PermissionDecision;

use super::overlay_build::{
    cached_skill, ephemeral_info, handle_copy_command, handle_model_command, handle_queue_command,
    handle_rename_command, handle_status_command, is_removed_skill_slash, mcp_tools_map,
    open_mcps_overlay, open_session_picker, open_skills_overlay, rewind_picks_from_items,
    show_help, start_mcp_reconnect, start_skills_reload, try_invoke_skill, unknown_skill_parts,
};
use super::runtime::SessionRuntime;
use super::session_ops::{
    cancellable_busy, dismiss_delete_overlay, handle_exit, reject_compact_message,
    reject_rewind_message, remember_exit_after_cancel, request_cancel, request_session_replace,
    session_busy, session_is_empty, start_rewind, SessionReplaceRequest,
};
use super::UiOperation;

pub(crate) fn send_prompt(handle: &SessionHandle, text: String, route: FollowUpRoute) -> String {
    let prompt_id = uuid::Uuid::now_v7().to_string();
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: prompt_id.clone(),
        text,
        route,
        respond_to: tx,
    });
    tokio::spawn(async move {
        let _ = rx.await;
    });
    prompt_id
}

impl SessionRuntime {
    pub(crate) fn route_for_submit(&self, force_steer: bool) -> FollowUpRoute {
        match &self.running_key {
            Some(key) if force_steer || self.follow_up == FollowUpBehavior::Steer => {
                FollowUpRoute::SteerCurrent {
                    expected_target: key.clone(),
                }
            }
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
            _ => {}
        }
    }

    pub(crate) async fn handle_line(
        &mut self,
        line: String,
        view: &mut dyn SessionView,
    ) -> Option<i32> {
        self.handle_line_with_route(line, view, false).await
    }

    pub(crate) async fn handle_line_with_route(
        &mut self,
        line: String,
        view: &mut dyn SessionView,
        force_steer: bool,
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

        if self.active_ask.is_some() {
            dismiss_delete_overlay(&mut self.pending_delete, view);
            let grant = self.active_ask.as_ref().and_then(|ask| ask.grant.clone());
            let decision = match line.trim() {
                "y" | "Y" => PermissionDecision::Allow,
                "a" | "A" => {
                    if let Some(g) = grant {
                        self.permission.grant(g);
                    }
                    PermissionDecision::Allow
                }
                "w" | "W" => {
                    self.permission.set_bypass(true);
                    view.set_permission_mode(
                        self.permission.bypass(),
                        self.permission.accept_edits(),
                    );
                    PermissionDecision::Allow
                }
                "n" | "N" => PermissionDecision::Deny,
                _ => return None,
            };
            if let Some(ask) = self.active_ask.take() {
                let allowed = decision != PermissionDecision::Deny;
                let _ = ask.reply.send(decision);
                view.permission_resolved(allowed);
            }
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

        match parse_input(&text) {
            ParsedInput::Empty => {}
            ParsedInput::Prompt(text) => {
                if self.rewind_rx.is_some() {
                    view.system(reject_rewind_message(true), SystemKind::Error);
                    return None;
                }
                let busy = self.queue.busy();
                if !busy {
                    view.echo_user(&text);
                    view.begin_turn();
                }
                let prompt_id = send_prompt(&self.handle, text, self.route_for_submit(force_steer));
                if !busy {
                    self.echoed.insert(prompt_id.clone());
                }
                self.queue.mark_submitted(prompt_id.clone());
                self.queue.note_unconfirmed(prompt_id);
                view.set_queue(&self.queue);
            }
            ParsedInput::Slash(SlashCommand::Help) => {
                show_help(view, &self.handle.session_id());
            }
            ParsedInput::Slash(SlashCommand::AlwaysApprove) => {
                self.permission.set_bypass(!self.permission.bypass());
                view.set_permission_mode(self.permission.bypass(), self.permission.accept_edits());
                ephemeral_info(
                    view,
                    permission_toggle_notice(true, self.permission.bypass()),
                    permission_toggle_kind(true, self.permission.bypass()),
                );
            }
            ParsedInput::Slash(SlashCommand::AcceptEdits) => {
                self.permission
                    .set_accept_edits(!self.permission.accept_edits());
                view.set_permission_mode(self.permission.bypass(), self.permission.accept_edits());
                ephemeral_info(
                    view,
                    permission_toggle_notice(false, self.permission.accept_edits()),
                    permission_toggle_kind(false, self.permission.accept_edits()),
                );
            }
            ParsedInput::Slash(SlashCommand::Resume) => {
                open_session_picker(view, &self.handle.session_path());
            }
            ParsedInput::Slash(SlashCommand::Compact { focus }) => {
                if session_busy(&self.queue, &self.compact_rx, &self.rewind_rx) {
                    view.system(
                        reject_compact_message(self.compact_rx.is_some()),
                        SystemKind::Error,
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
            ParsedInput::Slash(SlashCommand::Rewind { target }) => {
                if session_busy(&self.queue, &self.compact_rx, &self.rewind_rx) {
                    view.system(
                        reject_rewind_message(self.rewind_rx.is_some()),
                        SystemKind::Error,
                    );
                    return None;
                }
                let target = match target {
                    None => None,
                    Some(raw) => match raw.parse::<u64>() {
                        Ok(value) => Some(value),
                        Err(_) => {
                            view.system("unknown command: /rewind", SystemKind::Info);
                            return None;
                        }
                    },
                };
                let items = self.handle.rewind_history().await.unwrap_or_default();
                let picks = rewind_picks_from_items(&items);
                if picks.is_empty() {
                    view.system("no rewind points recorded yet", SystemKind::Error);
                    return None;
                }
                match target {
                    None => {
                        let last = picks.last().expect("non-empty rewind picks").prompt_index;
                        self.pending_rewind = Some(last);
                        let _ = view.overlay(OverlayCommand::Open(OverlayOpen::RewindPicker {
                            points: picks,
                        }));
                    }
                    Some(target) => {
                        let Some(pick) = picks.iter().find(|pick| pick.prompt_index == target)
                        else {
                            view.system(
                                    "rewind target is not present in the remaining conversation; it may have been compacted",
                                    SystemKind::Error,
                                );
                            return None;
                        };
                        self.pending_rewind = Some(target);
                        let _ = view.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
                            target,
                            preview: pick.preview.clone(),
                        }));
                    }
                }
            }
            ParsedInput::Slash(SlashCommand::New | SlashCommand::Clear) => {
                if session_is_empty(&self.handle).await {
                    return None;
                }
                request_session_replace(
                    SessionReplaceRequest {
                        operation: UiOperation::ClearingSession,
                        resume_path: None,
                        abandon_path: None,
                    },
                    &self.handle,
                    &self.queue,
                    &self.compact_rx,
                    &self.rewind_rx,
                    &mut self.cancel_wait,
                    &mut self.replace_phase,
                    &self.factory,
                    view,
                );
            }
            ParsedInput::Slash(SlashCommand::Delete) => {
                if self.rewind_rx.is_some() {
                    view.system("cannot delete while rewind is running", SystemKind::Error);
                } else {
                    self.pending_delete = true;
                    let _ = view.overlay(OverlayCommand::Open(OverlayOpen::Delete));
                }
            }
            ParsedInput::Slash(SlashCommand::Exit) => {
                if self.rewind_rx.is_some() {
                    remember_exit_after_cancel(&mut self.after_cancel, 0);
                } else if cancellable_busy(&self.queue, &self.compact_rx) {
                    request_cancel(&self.handle, &mut self.cancel_wait);
                    if self.queue.busy() {
                        view.set_cancelling();
                    }
                    remember_exit_after_cancel(&mut self.after_cancel, 0);
                } else {
                    handle_exit(&self.handle, false).await;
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
                    &mut self.mcp_rx,
                    view,
                    server,
                );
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
            ParsedInput::Slash(SlashCommand::SkillsReload) => {
                start_skills_reload(
                    &self.handle,
                    &self.queue,
                    &self.compact_rx,
                    &self.rewind_rx,
                    &mut self.skills_rx,
                    view,
                );
            }
            ParsedInput::Slash(SlashCommand::SkillInvoke { name, args }) => {
                try_invoke_skill(
                    &self.handle,
                    &mut self.queue,
                    &mut self.echoed,
                    &self.rewind_rx,
                    &self.skills_cache,
                    view,
                    name,
                    args,
                    text,
                );
            }
            ParsedInput::Slash(SlashCommand::Copy) => {
                handle_copy_command(&self.handle, view).await;
            }
            ParsedInput::Slash(SlashCommand::Status) => {
                handle_status_command(
                    &self.handle,
                    &self.permission,
                    &self.status,
                    self.follow_up,
                    view,
                );
            }
            ParsedInput::Slash(SlashCommand::Model { id }) => {
                handle_model_command(
                    &self.handle,
                    id,
                    &self.queue,
                    &self.compact_rx,
                    &self.rewind_rx,
                    &self.skills_rx,
                    self.config_path.as_deref(),
                    &mut self.catalog,
                    &mut self.status,
                    view,
                )
                .await;
            }
            ParsedInput::Slash(SlashCommand::Rename { title, reset }) => {
                handle_rename_command(&self.handle, title, reset, view).await;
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
                        view.system(&err.to_string(), SystemKind::Error);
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
                view.system("settings require a TUI", SystemKind::Info);
            }
            ParsedInput::Slash(SlashCommand::InvalidUsage { command, usage }) => {
                view.system(
                    &format!("invalid usage for {command}; usage: {usage}"),
                    SystemKind::Error,
                );
            }
            ParsedInput::Slash(SlashCommand::Unknown(cmd)) => {
                if is_removed_skill_slash(&cmd) {
                    view.system(SKILL_GONE, SystemKind::Info);
                    return None;
                }
                if let Some((name, args)) = unknown_skill_parts(&cmd) {
                    if cached_skill(&self.skills_cache, &name).is_some() {
                        try_invoke_skill(
                            &self.handle,
                            &mut self.queue,
                            &mut self.echoed,
                            &self.rewind_rx,
                            &self.skills_cache,
                            view,
                            name,
                            args,
                            text,
                        );
                        return None;
                    }
                }
                view.system(&format!("unknown command: {cmd}"), SystemKind::Info);
            }
        }
        None
    }
}
