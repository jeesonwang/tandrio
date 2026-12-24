use crate::config::FollowUpBehavior;
use crate::permission_ui::PermissionAsk;
use crate::tui::{cycle_permission_mode, SystemKind, ToastKind};
use crate::ui::{
    ComposerDraft, InputEvent, OverlayCommand, OverlayKind, OverlayOpen, OverlayRefresh,
    QueueEditThen, SessionView,
};
use shell::SessionCommand;

use super::commands::apply_setting_cycle_async;
use super::overlay_build::{
    ephemeral_info, handle_subagent_copy_command, open_changes_overlay_or_text,
    session_operation_error, start_mcp_reconnect, start_skills_reload, toggle_skill_enabled,
    SkillToggleContext,
};
use super::restore::RestoreCapture;
use super::runtime::{
    AfterCancel, RewindOperation, RouteReceipt, SessionRuntime, SubagentCancelResult,
    SubagentSubmitResult, ROUTE_INPUT_QUEUE_CAPACITY,
};
use super::session_ops::{
    cancel_active_permission_ask, cancel_all_question_asks, cancellable_busy, confirm_delete,
    ctrl_c_work_outstanding, delete_pending, dismiss_delete_overlay, drop_root_permission_asks,
    handle_ctrl_c, handle_exit_with_warnings, promote_question_ask, reject_rewind_message,
    remember_exit_after_cancel, request_cancel, request_session_replace, session_busy,
    session_is_empty, settle_idle_permissions, settle_idle_questions, shutdown_exit_with_warnings,
    start_fork_replace, start_rewind, SessionReplacePhase, SessionReplaceRequest,
};
use super::UiOperation;

fn create_user_skill(
    home: Option<&std::path::Path>,
    name: &str,
    instructions: &str,
) -> std::io::Result<()> {
    use std::io::{Error, Write};
    let home = home.ok_or_else(|| Error::other("No user skills directory configured"))?;
    if name.is_empty()
        || name.len() > skills::MAX_SKILL_NAME_LEN
        || skills::normalize_skill_name(name) != name
    {
        return Err(Error::other("Invalid skill name"));
    }
    let root = home.join("skills");
    let dir = root.join(name);
    let path = dir.join("SKILL.md");
    // Quote numeric and boolean names so YAML preserves them as strings.
    let body =
        format!("---\nname: '{name}'\ndisable-model-invocation: true\n---\n\n{instructions}\n");
    if body.len() > skills::MAX_SKILL_FILE_BYTES {
        return Err(Error::other("Skill file exceeds the 256 KiB limit"));
    }
    skills::parse_skill(&path, &body)
        .map_err(|_| Error::other("Enter a short instruction paragraph"))?;
    std::fs::create_dir_all(&root)?;
    // Never follow or replace an existing skill directory.
    std::fs::create_dir(&dir)?;
    let mut file = std::fs::File::create_new(&path).inspect_err(|_| {
        let _ = std::fs::remove_dir(&dir);
    })?;
    if let Err(err) = file.write_all(body.as_bytes()) {
        drop(file);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
        return Err(err);
    }
    Ok(())
}

fn restore_edit_stash(view: &mut dyn SessionView, stash: &Option<ComposerDraft>) {
    match stash {
        Some(draft) => view.set_input_draft(draft),
        None => view.clear_input(),
    }
}

fn report_background_bash_outcome(
    view: &mut dyn SessionView,
    result: Result<tools::BackgroundTransferOutcome, tools::TransferError>,
) {
    match result {
        Ok(outcome) if outcome.remaining_foreground == 0 => match outcome.task_ids.len() {
            0 => session_operation_error(
                view,
                "failed to background bash: no active spawned bash process to background",
            ),
            1 => ephemeral_info(
                view,
                &format!("backgrounded task {}", outcome.task_ids[0]),
                ToastKind::Info,
            ),
            count => ephemeral_info(
                view,
                &format!("{count} commands moved to background"),
                ToastKind::Info,
            ),
        },
        Ok(outcome) => {
            let moved = outcome.task_ids.len();
            let stayed = outcome.remaining_foreground;
            let reason = outcome
                .failure_reason
                .as_deref()
                .unwrap_or("background task limit reached");
            let msg = if moved == 0 {
                if stayed == 1 {
                    format!("failed to background bash: {reason}")
                } else {
                    format!(
                        "0 commands moved to background; {stayed} stayed in foreground ({reason})"
                    )
                }
            } else {
                let moved_noun = if moved == 1 { "command" } else { "commands" };
                format!(
                    "{moved} {moved_noun} moved to background; {stayed} stayed in foreground ({reason})"
                )
            };
            session_operation_error(view, &msg);
        }
        Err(err) => {
            session_operation_error(view, &format!("failed to background bash: {err}"));
        }
    }
}

fn abort_queued_edit(
    handle: &shell::SessionHandle,
    view: &mut dyn SessionView,
    aborted: bool,
    stash: &Option<ComposerDraft>,
) {
    if aborted {
        restore_edit_stash(view, stash);
        handle.queue_abort_edit(false);
    }
}

impl SessionRuntime {
    fn route_input_is_control(input: &InputEvent) -> bool {
        matches!(
            input,
            InputEvent::CtrlC { .. } | InputEvent::Eof | InputEvent::Error(_)
        ) || matches!(
            input,
            InputEvent::Line(line)
                if matches!(
                    crate::input::parse_input(line),
                    crate::input::ParsedInput::Slash(crate::input::SlashCommand::Exit)
                )
        )
    }

    fn same_adjacent_model_selection(left: &InputEvent, right: &InputEvent) -> bool {
        let (InputEvent::Line(left), InputEvent::Line(right)) = (left, right) else {
            return false;
        };
        match (
            crate::input::parse_input(left),
            crate::input::parse_input(right),
        ) {
            (
                crate::input::ParsedInput::Slash(crate::input::SlashCommand::Model { id: left }),
                crate::input::ParsedInput::Slash(crate::input::SlashCommand::Model { id: right }),
            ) => left == right,
            _ => false,
        }
    }

    fn same_model_selection_as_receipt(input: &InputEvent, receipt: &RouteReceipt) -> bool {
        let InputEvent::Line(line) = input else {
            return false;
        };
        matches!(
            crate::input::parse_input(line),
            crate::input::ParsedInput::Slash(crate::input::SlashCommand::Model { id: Some(id) })
                if id == receipt.resolved.model.id
        )
    }

    fn queue_route_input(&mut self, input: InputEvent, _view: &mut dyn SessionView) {
        if self
            .route_input_queue
            .back()
            .is_some_and(|last| Self::same_adjacent_model_selection(last, &input))
        {
            return;
        }
        assert!(
            self.route_input_queue.len() < ROUTE_INPUT_QUEUE_CAPACITY,
            "event loop must stop receiving route-buffered input at the FIFO capacity"
        );
        self.route_input_queue.push_back(input);
    }

    pub(super) fn reject_route_inputs(&mut self, view: &mut dyn SessionView, reason: &str) {
        // Distinguish consecutive errors so the notification history does not
        // coalesce several rejected submissions into a single entry.
        let count = self.route_input_queue.len();
        for (index, input) in self.route_input_queue.drain(..).enumerate() {
            if let InputEvent::SubagentSubmit {
                session_id,
                draft_generation,
                ..
            } = input
            {
                view.subagent_submit_settled(&session_id, draft_generation, Err(reason.to_owned()));
            }
            if count > 1 {
                session_operation_error(view, &format!("{reason} ({} of {count})", index + 1));
            } else {
                session_operation_error(view, reason);
            }
        }
    }

    fn cancel_route_input_replay(&mut self, view: &mut dyn SessionView) {
        if self.route_receipt.is_some() {
            self.reject_route_inputs(view, "Queued input cancelled during model switch");
            self.replaying_route_inputs = false;
            self.route_input_replay_cancelled = true;
        }
    }

    fn subagent_submit_blocked_reason(&self) -> Option<&'static str> {
        if self.replace_phase.is_some()
            || delete_pending(&self.delete_rx, &self.after_cancel)
            || self.rewind_rx.is_some()
            || self.compact_rx.is_some()
            || self.reload_rx.is_some()
            || self.route_receipt.is_some()
        {
            Some("session operation in progress. Wait for it to finish and try again.")
        } else {
            None
        }
    }

    pub(crate) async fn dispatch_input(
        &mut self,
        input: InputEvent,
        view: &mut dyn SessionView,
    ) -> Option<i32> {
        if self.route_receipt.is_some()
            && !self.replaying_route_inputs
            && !Self::route_input_is_control(&input)
        {
            if self.route_input_queue.is_empty()
                && self
                    .route_receipt
                    .as_ref()
                    .is_some_and(|receipt| Self::same_model_selection_as_receipt(&input, receipt))
            {
                return None;
            }
            self.queue_route_input(input, view);
            return None;
        }
        match input {
            InputEvent::PermissionLine { prompt_id, line } => {
                if self.replace_phase.is_none()
                    && !delete_pending(&self.delete_rx, &self.after_cancel)
                {
                    self.answer_permission_line(prompt_id, &line, view);
                }
                None
            }
            InputEvent::PermissionAction { prompt_id, action } => {
                if self.replace_phase.is_none()
                    && !delete_pending(&self.delete_rx, &self.after_cancel)
                {
                    self.answer_permission_action(prompt_id, action, view);
                }
                None
            }
            InputEvent::QuestionAction { prompt_id, action } => {
                if self.replace_phase.is_none()
                    && !delete_pending(&self.delete_rx, &self.after_cancel)
                    && self
                        .active_question
                        .as_ref()
                        .is_some_and(|ask| ask.prompt_id == prompt_id)
                {
                    if let Some(ask) = self.active_question.take() {
                        let reply = match action {
                            crate::ui::QuestionAction::Submit(answers) => {
                                tools::interaction::UserAnswer::Questions(answers)
                            }
                            crate::ui::QuestionAction::Cancel => {
                                tools::interaction::UserAnswer::Cancel
                            }
                        };
                        ask.respond(reply);
                        promote_question_ask(self, view);
                    }
                }
                None
            }
            InputEvent::Line(line) => {
                if self.replace_phase.is_some()
                    || delete_pending(&self.delete_rx, &self.after_cancel)
                {
                    session_operation_error(
                        view,
                        "session operation in progress. Wait for it to finish and try again.",
                    );
                    return None;
                }
                self.handle_line(line, view).await
            }
            InputEvent::ComposerSubmit(submission) => {
                if self.replace_phase.is_some()
                    || delete_pending(&self.delete_rx, &self.after_cancel)
                {
                    session_operation_error(
                        view,
                        "session operation in progress. Wait for it to finish and try again.",
                    );
                    return None;
                }
                self.handle_submission(submission, view, self.follow_up)
                    .await
            }
            InputEvent::SubagentSubmit {
                root_session_id,
                session_id,
                agent_path,
                expected_turn_id,
                draft_generation,
                submission,
            } => {
                if let Some(reason) = self.subagent_submit_blocked_reason() {
                    view.subagent_submit_settled(
                        &session_id,
                        draft_generation,
                        Err(reason.to_string()),
                    );
                    return None;
                }
                if root_session_id != self.handle.session_id() {
                    view.subagent_submit_settled(
                        &session_id,
                        draft_generation,
                        Err("root session changed".into()),
                    );
                    return None;
                }
                if let Err(err) =
                    protocol::validate_image_spans(&submission.text, &submission.image_spans)
                {
                    view.subagent_submit_settled(
                        &session_id,
                        draft_generation,
                        Err(err.to_string()),
                    );
                    return None;
                }
                if !self
                    .in_flight_subagent_submits
                    .insert((session_id.clone(), draft_generation))
                {
                    return None;
                }
                let subagents = self.handle.subagent_host();
                let tx = self.subagent_submit_tx.clone();
                tokio::spawn(async move {
                    let outcome = match subagents
                        .submit_subagent_user_message(
                            &root_session_id,
                            &session_id,
                            submission.text,
                            submission.image_spans,
                            expected_turn_id.as_deref(),
                        )
                        .await
                    {
                        Ok(res) => Ok(res),
                        Err(err) => Err(err.to_string()),
                    };
                    let _ = tx.send(SubagentSubmitResult {
                        root_session_id,
                        session_id,
                        agent_path,
                        draft_generation,
                        refresh_skills: false,
                        outcome,
                    });
                });
                None
            }
            InputEvent::SubagentSkillInvoke {
                root_session_id,
                session_id,
                agent_path,
                expected_turn_id,
                draft_generation,
                name,
                args,
                original_input,
                image_spans,
            } => {
                if let Some(reason) = self.subagent_submit_blocked_reason() {
                    view.subagent_submit_settled(
                        &session_id,
                        draft_generation,
                        Err(reason.to_string()),
                    );
                    return None;
                }
                if root_session_id != self.handle.session_id() {
                    view.subagent_submit_settled(
                        &session_id,
                        draft_generation,
                        Err("root session changed".into()),
                    );
                    return None;
                }
                if !self
                    .in_flight_subagent_submits
                    .insert((session_id.clone(), draft_generation))
                {
                    return None;
                }
                let subagents = self.handle.subagent_host();
                let tx = self.subagent_submit_tx.clone();
                tokio::spawn(async move {
                    let outcome = match subagents
                        .submit_subagent_skill_input(
                            &root_session_id,
                            &session_id,
                            tools::SubagentSkillInput {
                                name,
                                args,
                                original_input,
                                image_spans,
                            },
                            expected_turn_id.as_deref(),
                        )
                        .await
                    {
                        Ok(res) => Ok(res),
                        Err(err) => Err(err.to_string()),
                    };
                    let _ = tx.send(SubagentSubmitResult {
                        root_session_id,
                        session_id,
                        agent_path,
                        draft_generation,
                        refresh_skills: true,
                        outcome,
                    });
                });
                None
            }
            InputEvent::SubagentCancel {
                root_session_id,
                session_id,
                agent_path: _,
                expected_turn_id,
            } => {
                if root_session_id != self.handle.session_id() {
                    return None;
                }
                let key = (session_id.clone(), expected_turn_id.clone());
                if !self.in_flight_subagent_cancels.insert(key) {
                    return None;
                }
                let subagents = self.handle.subagent_host();
                let tx = self.subagent_cancel_tx.clone();
                tokio::spawn(async move {
                    let result = match expected_turn_id.as_deref() {
                        Some(turn_id) => {
                            subagents
                                .cancel_subagent_turn(&root_session_id, &session_id, Some(turn_id))
                                .await
                        }
                        None => {
                            subagents
                                .cancel_idle_followups(&root_session_id, &session_id)
                                .await
                        }
                    };
                    let outcome = match result {
                        Ok(outcome) => outcome,
                        Err(err) => shell::HostCancelOutcome::Failed(err.to_string()),
                    };
                    let _ = tx.send(SubagentCancelResult {
                        root_session_id,
                        session_id,
                        expected_turn_id,
                        outcome,
                    });
                });
                None
            }
            InputEvent::SubagentCopy {
                session_id,
                agent_path,
                last_only,
            } => {
                handle_subagent_copy_command(
                    &self.handle,
                    &session_id,
                    &agent_path,
                    last_only,
                    view,
                )
                .await;
                None
            }
            InputEvent::RewindConfirm { target } => {
                self.pending_rewind = None;
                let _ = view.overlay(OverlayCommand::Close(OverlayKind::Rewind));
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
                start_rewind(&self.handle, Some(target), &mut self.rewind_rx);
                None
            }
            InputEvent::RewindCancel => {
                self.pending_rewind = None;
                let _ = view.overlay(OverlayCommand::Close(OverlayKind::Rewind));
                None
            }
            InputEvent::DeleteConfirm => {
                self.pending_delete = false;
                self.cancel_resume_scan();
                let _ = view.overlay(OverlayCommand::Close(OverlayKind::Delete));
                let _ = view.overlay(OverlayCommand::Close(OverlayKind::Mcps));
                let _ = view.overlay(OverlayCommand::Close(OverlayKind::Skills));
                if self.rewind_rx.is_some() {
                    session_operation_error(view, "cannot delete while rewind is running. Wait for it to finish and try again.");
                    return None;
                }
                if self.reload_rx.is_some() {
                    session_operation_error(view, "cannot delete while reload is running. Wait for it to finish and try again.");
                    return None;
                }
                if self.delete_rx.is_some() {
                    session_operation_error(
                        view,
                        "delete already in progress. Wait for deletion to finish.",
                    );
                    return None;
                }
                if cancellable_busy(&self.queue, &self.compact_rx, &self.route_receipt) {
                    request_cancel(&self.handle, &mut self.cancel_wait);
                    self.after_cancel = AfterCancel::Delete;
                    if self.queue.busy() || self.route_receipt.is_some() {
                        view.set_cancelling();
                    }
                } else {
                    confirm_delete(&self.handle, &mut self.delete_rx, view).await;
                }
                None
            }
            InputEvent::DeleteCancel => {
                self.pending_delete = false;
                let _ = view.overlay(OverlayCommand::Close(OverlayKind::Delete));
                None
            }
            InputEvent::ForkCancel => {
                let _ = view.overlay(OverlayCommand::Close(OverlayKind::Fork));
                None
            }
            InputEvent::ForkConfirm {
                kind,
                worktree,
                remember,
                title,
            } => {
                let _ = view.overlay(OverlayCommand::Close(OverlayKind::Fork));
                match kind {
                    crate::ui::WorktreeChoiceKind::Fork => {
                        if !self.check_fork_preconditions(view).await {
                            return None;
                        }
                        let dirty = if worktree {
                            let (in_git, dirty) =
                                SessionRuntime::probe_git_state(self.handle.cwd()).await;
                            if !in_git {
                                session_operation_error(
                                    view,
                                    "cannot create worktree: not in a git repository. Open a Git repository or omit --worktree.",
                                );
                                return None;
                            }
                            dirty
                        } else {
                            false
                        };
                        start_fork_replace(
                            &self.handle,
                            worktree,
                            self.worktree_clone_deps,
                            dirty,
                            title,
                            &self.factory,
                            &mut self.replace_phase,
                            view,
                        );
                        if let Some(SessionReplacePhase::Creating { request, .. }) =
                            &mut self.replace_phase
                        {
                            request.remember = remember;
                        }
                    }
                    crate::ui::WorktreeChoiceKind::New => {
                        if self.replace_phase.is_some()
                            || delete_pending(&self.delete_rx, &self.after_cancel)
                        {
                            session_operation_error(view, "session operation in progress. Wait for it to finish and try again.");
                            return None;
                        }
                        if self.reload_rx.is_some() {
                            session_operation_error(
                                view,
                                "cannot start a new session while reload is running. Wait for it to finish and try again.",
                            );
                            return None;
                        }
                        let dirty = if worktree {
                            let (in_git, dirty) =
                                SessionRuntime::probe_git_state(self.handle.cwd()).await;
                            if !in_git {
                                session_operation_error(
                                    view,
                                    "cannot create worktree: not in a git repository. Open a Git repository or omit --worktree.",
                                );
                                return None;
                            }
                            dirty
                        } else {
                            false
                        };
                        self.new_session_with_preference(worktree, dirty, remember, view)
                            .await;
                    }
                }
                None
            }
            InputEvent::LoadResumePreview(request) => {
                self.start_resume_preview(request);
                None
            }
            InputEvent::DeleteListedSession(path) => {
                if self.replace_phase.is_some()
                    || delete_pending(&self.delete_rx, &self.after_cancel)
                {
                    session_operation_error(
                        view,
                        "session operation in progress. Wait for it to finish and try again.",
                    );
                    return None;
                }
                let current = self.handle.session_path();
                if path == current {
                    ephemeral_info(view, "already on this session", ToastKind::Info);
                    return None;
                }
                if path.parent() != current.parent() {
                    session_operation_error(view, "The session is outside this history list.");
                    return None;
                }
                match chat::delete_history_at_path(path.clone()).await {
                    Ok(deleted) => {
                        let notice = if deleted {
                            "session deleted"
                        } else {
                            "session already deleted"
                        };
                        ephemeral_info(view, notice, ToastKind::Info);
                        if deleted {
                            let deleted_cwd = self.handle.cwd();
                            if let Ok(outcome) = tokio::task::spawn_blocking(move || {
                                crate::worktree::cleanup_managed_worktree_for_deleted_session(
                                    &path,
                                    &deleted_cwd,
                                )
                            })
                            .await
                            {
                                if let Some(warning) =
                                    crate::worktree::format_managed_worktree_cleanup_warning(
                                        &outcome,
                                    )
                                {
                                    session_operation_error(view, &warning);
                                }
                            }
                        }
                        self.rescan_resume_picker(view);
                    }
                    Err(chat::ChatError::WriterActive) => {
                        session_operation_error(
                            view,
                            "Session is in use. Close it before deleting.",
                        );
                    }
                    Err(err) => {
                        session_operation_error(view, &format!("Cannot delete session: {err}"));
                    }
                }
                None
            }
            InputEvent::ResumeSession(path) => {
                self.cancel_resume_scan();
                let _ = view.overlay(OverlayCommand::Close(OverlayKind::Resume));
                if self.replace_phase.is_some()
                    || delete_pending(&self.delete_rx, &self.after_cancel)
                {
                    session_operation_error(
                        view,
                        "session operation in progress. Wait for it to finish and try again.",
                    );
                    return None;
                }
                if path == self.handle.session_path() {
                    ephemeral_info(view, "already on this session", ToastKind::Info);
                    return None;
                }
                if self.reload_rx.is_some() {
                    session_operation_error(view, "cannot switch session while reload is running. Wait for reload to finish and try again.");
                    return None;
                }
                let abandon_path = session_is_empty(&self.handle)
                    .await
                    .then(|| self.handle.session_path());
                request_session_replace(
                    SessionReplaceRequest {
                        remember: None,
                        operation: UiOperation::Loading,
                        cwd: Some(self.handle.cwd()),
                        resume_path: Some(path),
                        abandon_path,
                        create_worktree: None,
                        post_replace: super::session_ops::PostReplaceAction::None,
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
                None
            }
            InputEvent::AddMcpServer { name, url } => {
                if super::commands::write_or_toast(
                    self.config_path.as_deref(),
                    view,
                    None,
                    |path| crate::config::add_mcp_server(path, &name, &url),
                ) {
                    let _ = view.overlay(OverlayCommand::Close(OverlayKind::Mcps));
                    ephemeral_info(
                        view,
                        "Server saved · Restart Tandrio to connect",
                        ToastKind::Info,
                    );
                }
                None
            }
            InputEvent::CreateSkill { name, instructions } => {
                match create_user_skill(self.skill_user_dir.as_deref(), &name, &instructions) {
                    Ok(()) => {
                        let _ = view.overlay(OverlayCommand::Close(OverlayKind::Skills));
                        ephemeral_info(
                            view,
                            "Skill created · Run /skills reload to use it",
                            ToastKind::Info,
                        );
                    }
                    Err(err) => {
                        session_operation_error(view, &format!("Could not create skill: {err}"))
                    }
                }
                None
            }
            InputEvent::McpsReconnect { server } => {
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
                None
            }
            InputEvent::SkillsReload => {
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
                None
            }
            InputEvent::SkillsToggle { name } => {
                toggle_skill_enabled(
                    SkillToggleContext {
                        handle: &self.handle,
                        queue: &self.queue,
                        compact_rx: &self.compact_rx,
                        rewind_rx: &self.rewind_rx,
                        route_receipt: &self.route_receipt,
                        skills_rx: &self.skills_rx,
                        reload_rx: &self.reload_rx,
                        skill_toggle_rx: &mut self.skill_toggle_rx,
                        skills_cache: &mut self.skills_cache,
                        config_path: self.config_path.as_deref(),
                        user_dir: self.skill_user_dir.as_deref(),
                        skill_home: self.skill_home.as_deref(),
                    },
                    view,
                    name,
                );
                None
            }
            InputEvent::QueueRemove(prompt_id) => {
                self.handle.queue_remove(prompt_id);
                None
            }
            InputEvent::QueueReorder { prompt_id, delta } => {
                self.handle.queue_reorder(prompt_id, delta);
                None
            }
            InputEvent::QueueTake(prompt_id) => {
                let had_draft = !view.input_is_empty();
                if let Ok(Some(text)) = self.handle.queue_take(prompt_id).await {
                    view.set_input(&text);
                    if had_draft {
                        ephemeral_info(view, "replaced draft", ToastKind::Info);
                    }
                }
                None
            }
            InputEvent::QueueBeginEdit(prompt_id) => {
                self.handle.queue_begin_edit(prompt_id);
                None
            }
            InputEvent::QueueAbortEdit { drain } => {
                self.handle.queue_abort_edit(drain);
                None
            }
            InputEvent::QueueEdit {
                prompt_id,
                text,
                image_spans,
                then,
            } => {
                if protocol::validate_image_spans(&text, &image_spans).is_err() {
                    session_operation_error(view, "image attachment state invalid");
                    return None;
                }
                if then == QueueEditThen::Defer {
                    self.handle.send(SessionCommand::QueueEditDeferred {
                        prompt_id,
                        text,
                        image_spans,
                    });
                    return None;
                }
                // A stale steer must still leave the edit eligible for normal draining.
                self.handle
                    .queue_edit(prompt_id.clone(), text, image_spans, true);
                if then == QueueEditThen::Steer {
                    if let Some(expected_target) = self.running_key.clone() {
                        self.handle.send(SessionCommand::QueueSteer {
                            prompt_id,
                            expected_target,
                        });
                    }
                }
                None
            }
            InputEvent::QueueSendNow {
                prompt_id,
                running_id,
            } => {
                if let Some(target) = self
                    .running_key
                    .as_ref()
                    .filter(|key| key.prompt_id == running_id)
                {
                    self.handle.send(SessionCommand::QueueInterrupt {
                        prompt_id,
                        expected_target: target.clone(),
                    });
                }
                None
            }
            InputEvent::QueueSteer(prompt_id) => {
                if let Some(expected_target) = self.running_key.clone() {
                    self.handle.send(SessionCommand::QueueSteer {
                        prompt_id,
                        expected_target,
                    });
                }
                None
            }
            InputEvent::SteerSubmit | InputEvent::QueueSubmit => {
                if self.replace_phase.is_some()
                    || delete_pending(&self.delete_rx, &self.after_cancel)
                {
                    session_operation_error(
                        view,
                        "session operation in progress. Wait for it to finish and try again.",
                    );
                    return None;
                }
                if matches!(self.rewind_rx, Some(RewindOperation::Refreshing { .. })) {
                    ephemeral_info(
                        view,
                        "Wait for history to finish refreshing",
                        ToastKind::Info,
                    );
                    return None;
                }
                let submission = view.take_input_submission()?;
                if submission.image_spans.is_empty() && submission.text.trim().is_empty() {
                    return None;
                }
                let behavior = if matches!(input, InputEvent::QueueSubmit) {
                    FollowUpBehavior::Queue
                } else {
                    FollowUpBehavior::Steer
                };
                self.handle_submission(submission, view, behavior).await
            }
            InputEvent::CyclePermission => {
                let next = cycle_permission_mode(
                    self.permission.bypass(),
                    self.permission.accept_edits(),
                    self.permission.auto_approve(),
                );
                self.change_permission_mode(view, next).await;
                None
            }
            InputEvent::SelectSetting(choice) => {
                super::commands::select_setting(self, choice, view).await;
                None
            }
            InputEvent::CycleSetting(id) => {
                apply_setting_cycle_async(self, id, view).await;
                None
            }
            InputEvent::OpenChanges => {
                open_changes_overlay_or_text(&self.handle, view);
                None
            }
            InputEvent::OpenTasks => {
                self.task_refresh_error = None;
                match self.handle.list_tree_tasks().await {
                    Ok(tasks) => {
                        let _ = view.overlay(OverlayCommand::Open(OverlayOpen::Tasks { tasks }));
                    }
                    Err(err) => session_operation_error(
                        view,
                        &format!("failed to list background tasks: {err}. Retry /tasks after the current turn."),
                    ),
                }
                None
            }
            InputEvent::TasksSelectPage {
                owner_session_id,
                task_id,
                offset,
            } => {
                match self
                    .handle
                    .read_tree_task_log_page(
                        owner_session_id.as_deref(),
                        &task_id,
                        offset,
                        tools::MAX_LOG_PAGE_BYTES,
                    )
                    .await
                {
                    Ok(page) => {
                        let _ =
                            view.overlay(OverlayCommand::Refresh(OverlayRefresh::TaskLogPage {
                                owner_session_id,
                                page,
                            }));
                    }
                    Err(err) => {
                        if view.overlay_open(OverlayKind::Tasks) {
                            let _ = view.overlay(OverlayCommand::Refresh(
                                OverlayRefresh::TaskLogError {
                                    owner_session_id,
                                    task_id,
                                    offset,
                                    message: err.to_string(),
                                },
                            ));
                        } else {
                            session_operation_error(view, &format!("task log page error: {err}"));
                        }
                    }
                }
                None
            }
            InputEvent::TasksKill {
                owner_session_id,
                task_id,
            } => {
                match self
                    .handle
                    .kill_tree_task(owner_session_id.as_deref(), &task_id)
                    .await
                {
                    Ok(tools::KillOutcome::Unconfirmed) => {
                        session_operation_error(
                            view,
                            "task stop requested, but cleanup is not yet confirmed",
                        );
                    }
                    Ok(_outcome) => {
                        if let Ok(tasks) = self.handle.list_tree_tasks().await {
                            let _ = view
                                .overlay(OverlayCommand::Refresh(OverlayRefresh::Tasks { tasks }));
                        }
                    }
                    Err(err) => {
                        session_operation_error(view, &format!("kill task error: {err}"));
                    }
                }
                None
            }
            InputEvent::BackgroundActiveBash => {
                let result = self.handle.background_active_bash().await;
                report_background_bash_outcome(view, result);
                None
            }
            InputEvent::BackgroundSubagentBash {
                root_session_id,
                session_id,
            } => {
                if !root_session_id.is_empty() && root_session_id != self.handle.session_id() {
                    return None;
                }
                let result = self
                    .handle
                    .background_subagent_bash(&self.handle.session_id(), &session_id)
                    .await;
                report_background_bash_outcome(view, result);
                None
            }
            InputEvent::CtrlC {
                queue_edit_aborted,
                editing_prompt_id,
                edit_stash,
            } => {
                let s0 = view.input_draft();
                if self.pending_rewind.take().is_some() {
                    let _ = view.overlay(OverlayCommand::Close(OverlayKind::Rewind));
                    abort_queued_edit(&self.handle, view, queue_edit_aborted, &edit_stash);
                    return None;
                }
                if self.active_ask.is_some() || self.active_question.is_some() {
                    dismiss_delete_overlay(&mut self.pending_delete, view);
                } else if std::mem::take(&mut self.pending_delete) {
                    let _ = view.overlay(OverlayCommand::Close(OverlayKind::Delete));
                    abort_queued_edit(&self.handle, view, queue_edit_aborted, &edit_stash);
                    return None;
                }
                if matches!(self.after_cancel, AfterCancel::Delete) {
                    self.after_cancel = AfterCancel::None;
                    abort_queued_edit(&self.handle, view, queue_edit_aborted, &edit_stash);
                    return None;
                }
                if self.delete_rx.is_some() {
                    abort_queued_edit(&self.handle, view, queue_edit_aborted, &edit_stash);
                    return None;
                }
                if self.rewind_rx.is_some() {
                    session_operation_error(
                        view,
                        "rewind cannot be stopped. Wait for it to finish before continuing.",
                    );
                    abort_queued_edit(&self.handle, view, queue_edit_aborted, &edit_stash);
                    return None;
                }
                if matches!(
                    self.replace_phase,
                    Some(SessionReplacePhase::Creating { .. })
                ) {
                    abort_queued_edit(&self.handle, view, queue_edit_aborted, &edit_stash);
                    return None;
                }
                if let Some(wait) = self.cancel_wait.as_mut() {
                    if wait.exit_ack {
                        wait.restore = None;
                        // The first interrupt already sent Cancel. Start retiring
                        // immediately so the full exit budget is available for cleanup.
                        view.add_exit_warnings(
                            shutdown_exit_with_warnings(&self.handle, false).await,
                        );
                        return Some(1);
                    }
                    return None;
                }
                settle_idle_permissions(self, view);
                settle_idle_questions(self, view);
                let has_root_ask = self
                    .active_ask
                    .as_ref()
                    .is_some_and(PermissionAsk::is_root_ask)
                    || self.queued_asks.iter().any(PermissionAsk::is_root_ask)
                    || self.active_question.is_some()
                    || !self.queued_questions.is_empty();
                self.cancel_route_input_replay(view);
                if self.compact_rx.is_some() {
                    self.queue.clear_unconfirmed();
                    if queue_edit_aborted {
                        restore_edit_stash(view, &edit_stash);
                    }
                    drop_root_permission_asks(self, view);
                    cancel_all_question_asks(self, view);
                    handle_ctrl_c(&self.handle, &mut self.cancel_wait, true, true, false, None);
                    view.set_cancelling();
                    return None;
                }
                let connecting = self.handle.extension_snapshot().in_flight.is_some();
                let extension_busy = connecting
                    || self.mcp_rx.is_some()
                    || self.skills_rx.is_some()
                    || self.reload_rx.is_some();
                let root_outstanding = ctrl_c_work_outstanding(
                    &self.queue,
                    &self.compact_rx,
                    &self.route_receipt,
                    has_root_ask,
                    extension_busy,
                );
                if root_outstanding || !self.queue.queued.is_empty() || self.queue.has_unconfirmed()
                {
                    self.queue.clear_unconfirmed();
                    drop_root_permission_asks(self, view);
                    cancel_all_question_asks(self, view);
                    let capture = RestoreCapture {
                        s0,
                        editing_prompt_id,
                        edit_stash,
                    };
                    handle_ctrl_c(
                        &self.handle,
                        &mut self.cancel_wait,
                        root_outstanding,
                        true,
                        true,
                        Some(capture),
                    );
                    if root_outstanding {
                        view.set_cancelling();
                    }
                    return None;
                }
                if self.active_ask.is_some() || self.active_question.is_some() {
                    if queue_edit_aborted {
                        restore_edit_stash(view, &edit_stash);
                        self.handle.queue_abort_edit(false);
                    }
                    if self.active_ask.is_some() {
                        cancel_active_permission_ask(self, view);
                    }
                    cancel_all_question_asks(self, view);
                    return None;
                }
                if queue_edit_aborted {
                    restore_edit_stash(view, &edit_stash);
                    self.handle.queue_abort_edit(false);
                    return None;
                }
                if !view.input_is_empty() {
                    view.clear_input();
                }
                None
            }
            InputEvent::Eof => {
                self.cancel_resume_scan();
                if self.rewind_rx.is_some() {
                    remember_exit_after_cancel(&mut self.after_cancel, 0);
                    return None;
                }
                if delete_pending(&self.delete_rx, &self.after_cancel) {
                    return None;
                }
                let warnings = handle_exit_with_warnings(
                    &self.handle,
                    cancellable_busy(&self.queue, &self.compact_rx, &self.route_receipt),
                )
                .await;
                view.add_exit_warnings(warnings);
                Some(0)
            }
            InputEvent::Error(message) => {
                self.cancel_resume_scan();
                view.system(&message, SystemKind::Error);
                if self.rewind_rx.is_some() {
                    remember_exit_after_cancel(&mut self.after_cancel, 1);
                    return None;
                }
                if delete_pending(&self.delete_rx, &self.after_cancel) {
                    return None;
                }
                let warnings = handle_exit_with_warnings(
                    &self.handle,
                    cancellable_busy(&self.queue, &self.compact_rx, &self.route_receipt),
                )
                .await;
                view.add_exit_warnings(warnings);
                Some(1)
            }
        }
    }
}

#[cfg(test)]
mod setup_tests {
    use super::*;

    #[test]
    fn empty_setup_accepts_yaml_scalar_names_and_skips_unloadable_files() {
        let home = tempfile::tempdir().unwrap();
        for name in ["123", "true"] {
            create_user_skill(Some(home.path()), name, "Review the diff.").unwrap();
            let path = home.path().join("skills").join(name).join("SKILL.md");
            let contents = std::fs::read_to_string(&path).unwrap();
            assert_eq!(skills::parse_skill(&path, &contents).unwrap().name, name);
        }
        let oversized = "x".repeat(skills::MAX_SKILL_FILE_BYTES);
        assert!(create_user_skill(Some(home.path()), "large", &oversized).is_err());
        assert!(!home.path().join("skills/large").exists());
    }

    #[test]
    fn empty_setup_creates_only_new_user_skills() {
        let home = tempfile::tempdir().unwrap();
        assert!(create_user_skill(Some(home.path()), "../outside", "Do it").is_err());
        assert!(!home.path().join("skills").exists());
        create_user_skill(Some(home.path()), "review", "Review the diff.").unwrap();
        let path = home.path().join("skills/review/SKILL.md");
        let contents = std::fs::read_to_string(&path).unwrap();
        let skill = skills::parse_skill(&path, &contents).unwrap();
        assert_eq!(skill.name, "review");
        assert_eq!(skill.description, "Review the diff.");
        assert!(skill.disable_model_invocation);
        assert!(create_user_skill(Some(home.path()), "review", "Replace it").is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), contents);
    }
}
