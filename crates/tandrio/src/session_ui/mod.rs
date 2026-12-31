use std::path::PathBuf;
use std::sync::atomic::AtomicU8;
use std::sync::Arc;
use std::time::Instant;

use sampler::SamplerConfig;
use shell::{AgentHost, SessionWiring};
use tokio::sync::mpsc;

use crate::config::{
    FollowUpBehavior, ProviderCatalog, RunEditCards, ShowTimestamps, ThemePreference,
    WorktreeConfig,
};
use crate::permission_ui::{InteractivePermission, PermissionAsk};
use crate::tui::{NullView, SessionView, TuiView};

#[cfg(test)]
use crate::config::{ModelCapabilities, ProviderDefinition};
#[cfg(test)]
use crate::extensions_ui::SkillModalGroup;
#[cfg(test)]
use crate::tui::{SystemKind, ToastKind};
#[cfg(test)]
use mcp::{McpServerInfo, McpServerStatus};
#[cfg(test)]
use protocol::ConversationItem;
#[cfg(test)]
use shell::{RewindReport, SessionCommand, SessionEvent, SessionHandle, SmallModelRoute};
#[cfg(test)]
use skills::SkillInfo;
#[cfg(test)]
use std::collections::{BTreeMap, HashSet};
#[cfg(test)]
use std::path::Path;
#[cfg(test)]
use std::time::{Duration, SystemTime};
#[cfg(test)]
use tokio::sync::oneshot;

mod commands;
mod event_loop;
mod input;
mod overlay_build;
mod rail_tasks;
mod restore;
mod runtime;
mod session_ops;
mod startup_trust;

#[cfg(test)]
pub(crate) use rail_tasks::{RailTaskReceipt, RailTaskRefresh};
#[cfg(test)]
pub(crate) use restore::RestoreCapture;

pub(crate) use crate::ui::UiOperation;
pub use crate::ui::{
    input_event_channel, ComposerDraft, InputEvent, InputEventReceiver, InputEventSender,
    PromptQueueView, SessionPickerEntry, Submission,
};
#[cfg(test)]
pub(crate) use crate::ui::{RewindPick, SkillsOverlayItem};
pub use shell::{QueuedKind, QueuedPromptView};

#[cfg(test)]
pub(crate) use commands::{apply_setting_cycle, show_settings};
pub use event_loop::run_session_loop;
#[cfg(test)]
pub(crate) use event_loop::run_session_loop_with_factory;
use event_loop::spawn_crossterm_events;
pub(crate) use event_loop::{run_session_loop_with_max_turns, run_session_loop_with_question_rx};
#[cfg(test)]
pub(crate) use event_loop::{
    terminal_event_channel, CapturedTerminalEvent, TerminalEventCapture, TerminalEventReceiver,
    TerminalEventSender,
};
#[cfg(test)]
use overlay_build::reload_model_catalog_with_origins;
#[cfg(test)]
pub(crate) use overlay_build::{
    cached_skill, copy_overlay_from_items, entry_from_scan_meta, finish_skills_reload,
    handle_effort_command, handle_model_command, handle_rename_command, handle_small_model_command,
    model_overlay_from, open_mcps_overlay, open_session_picker, open_skills_overlay,
    preview_skill_invoke, refresh_mcps_overlay, refresh_skills_overlay, reload_model_catalog,
    rename_overlay_from, resolve_parent_session_name, resume_picker_entries,
    rewind_picks_from_items, rewind_preview, show_rewind_report, skills_overlay_items,
    small_model_status_label, status_overlay_from, toggle_skill_enabled, try_invoke_skill,
    SkillReloadContext, SkillToggleContext,
};
pub(crate) use overlay_build::{is_removed_skill_slash, unknown_skill_parts};
pub(crate) use runtime::RouteMemory;
#[cfg(test)]
pub(crate) use runtime::ROUTE_INPUT_QUEUE_CAPACITY;
#[cfg(test)]
pub(crate) use runtime::{
    AfterCancel, CancelWait, ResumeScanTestHooks, ResumeScanWorker, RewindOperation,
    SessionRuntime, StatusSnapshot,
};
#[cfg(test)]
pub(crate) use session_ops::{
    advance_cancelling_to_creating, apply_replaced_session_to_view, apply_restore_rows,
    bind_view_session_images, confirm_delete, current_agent_should_drop_permissions,
    drop_agent_permission_asks, handle_exit_with_warnings, install_prepared_session,
    permission_should_drop, queue_permission_ask, reject_compact_message, session_busy,
    settle_idle_permissions, start_session_replace, PostReplaceAction, PreparedSession,
    ReplaceBusy, SessionFactory, SessionReplacePhase, SessionReplaceRequest,
    UninstalledHandleGuard,
};
pub use session_ops::{handle_clear, handle_exit};
pub(crate) use session_ops::{host_session_factory, tandrio_dir_for_session_path};

pub(crate) trait TerminalEvents {
    #[cfg(test)]
    fn handle_terminal(&mut self, event: crossterm::event::Event) -> Option<InputEvent> {
        self.handle_terminal_at(event, Instant::now())
    }

    fn handle_terminal_at(
        &mut self,
        _event: crossterm::event::Event,
        _captured_at: Instant,
    ) -> Option<InputEvent> {
        None
    }

    fn edit_before_approval(&mut self, _event: &crossterm::event::Event, _active: uuid::Uuid) {}

    fn can_interrupt_transition(
        &self,
        _id: uuid::Uuid,
        _event: &crossterm::event::Event,
        _at: Instant,
    ) -> bool {
        false
    }

    fn clear_stale_left_release(&mut self) {}

    fn permission_shortcut_blocked(&mut self, _prompt_id: uuid::Uuid) {}

    fn permission_shortcut_held(&mut self, _prompt_id: uuid::Uuid) {}
}

impl TerminalEvents for NullView {}

impl TerminalEvents for TuiView {
    fn handle_terminal_at(
        &mut self,
        event: crossterm::event::Event,
        captured_at: Instant,
    ) -> Option<InputEvent> {
        let out = self.handle_crossterm_at(event, captured_at);
        self.draw_if_dirty();
        out
    }

    fn edit_before_approval(&mut self, event: &crossterm::event::Event, active: uuid::Uuid) {
        if self
            .permission
            .as_ref()
            .is_some_and(|s| s.prompt_id == Some(active))
        {
            self.edit_behind_permission(event);
            self.draw_if_dirty();
        }
    }

    fn permission_shortcut_blocked(&mut self, prompt_id: uuid::Uuid) {
        self.show_permission_shortcut_hint(prompt_id);
    }

    fn permission_shortcut_held(&mut self, prompt_id: uuid::Uuid) {
        self.show_permission_hold_hint(prompt_id);
    }

    fn can_interrupt_transition(
        &self,
        id: uuid::Uuid,
        event: &crossterm::event::Event,
        at: Instant,
    ) -> bool {
        self.permission.as_ref().and_then(|card| card.prompt_id) == Some(id)
            && self.fresh_transition_cancel(event, at)
    }

    fn clear_stale_left_release(&mut self) {
        self.cancel_pointer_capture();
    }
}

pub struct SessionUiOptions {
    pub resume_path: Option<PathBuf>,
    pub first_prompt: Option<String>,
    pub max_turns: Option<u32>,
    pub wiring: SessionWiring,
    pub config_path: Option<PathBuf>,
    pub follow_up_behavior: FollowUpBehavior,
    pub theme: ThemePreference,
    pub run_edit_cards: RunEditCards,
    pub show_timestamps: ShowTimestamps,
    pub provider_catalog: Option<ProviderCatalog>,
    pub endpoint_override_notice: Option<&'static str>,
    pub endpoint_inputs: crate::config::ProcessEndpointInputs,
    pub writable_roots: Vec<PathBuf>,
    pub worktree: WorktreeConfig,
    pub startup_notices: Vec<String>,
    pub startup_worktree_rollback: Option<(PathBuf, PathBuf)>,
}

pub async fn run_session_ui_with_options(
    cwd: PathBuf,
    sampler: SamplerConfig,
    permission: Arc<InteractivePermission>,
    asks_rx: mpsc::UnboundedReceiver<PermissionAsk>,
    options: SessionUiOptions,
) -> i32 {
    run_session_ui_with_input_options(cwd, sampler, permission, asks_rx, options, None).await
}

/// With an injected input channel, capture permission answers with
/// [`InteractivePermission::capture_line`] before sending them.
#[allow(clippy::too_many_arguments)]
pub async fn run_session_ui_with_input(
    cwd: PathBuf,
    sampler: SamplerConfig,
    permission: Arc<InteractivePermission>,
    asks_rx: mpsc::UnboundedReceiver<PermissionAsk>,
    resume_path: Option<PathBuf>,
    first_prompt: Option<String>,
    input_rx: Option<InputEventReceiver>,
    wiring: SessionWiring,
) -> i32 {
    run_session_ui_with_input_options(
        cwd,
        sampler,
        permission,
        asks_rx,
        SessionUiOptions {
            resume_path,
            first_prompt,
            max_turns: None,
            wiring,
            config_path: None,
            follow_up_behavior: FollowUpBehavior::default(),
            theme: ThemePreference::Oscura,
            run_edit_cards: RunEditCards::Expanded,
            show_timestamps: ShowTimestamps::On,
            provider_catalog: None,
            endpoint_override_notice: None,
            endpoint_inputs: crate::config::ProcessEndpointInputs::default(),
            writable_roots: Vec::new(),
            worktree: WorktreeConfig::default(),
            startup_notices: Vec::new(),
            startup_worktree_rollback: None,
        },
        input_rx,
    )
    .await
}

async fn rollback_startup_worktree(rollback: Option<(PathBuf, PathBuf)>) -> Result<(), String> {
    let Some((source_root, wt_root)) = rollback else {
        return Ok(());
    };
    tokio::task::spawn_blocking(move || {
        if !wt_root.exists() {
            return Ok(());
        }
        crate::worktree::remove_worktree(&source_root, &wt_root)
    })
    .await
    .map_err(|join_err| join_err.to_string())?
}

async fn rollback_startup_worktree_and_print(rollback: Option<(PathBuf, PathBuf)>, err: &str) {
    match rollback_startup_worktree(rollback).await {
        Ok(()) => eprintln!("{err}"),
        Err(cleanup_err) => {
            eprintln!("{err} (worktree cleanup unconfirmed: {cleanup_err})")
        }
    }
}

/// Only the root UI owns this notice. Empty history is also valid on resume.
fn skill_warnings(
    handle: &shell::SessionHandle,
    home: Option<&std::path::Path>,
    new_root: bool,
) -> Vec<String> {
    if !new_root {
        return Vec::new();
    }
    let catalog = handle.extensions().skills();
    crate::extensions_ui::skill_startup_warnings(catalog.startup_diagnostics(), &handle.cwd(), home)
}

/// Runs the terminal UI or an injected input channel. For injected input,
/// [`InteractivePermission::capture_line`] binds answers to the presented prompt.
/// On terminals without key release events, press Tab after a shortcut is
/// blocked to re-enable it on the current permission card.
pub async fn run_session_ui_with_input_options(
    cwd: PathBuf,
    sampler: SamplerConfig,
    permission: Arc<InteractivePermission>,
    asks_rx: mpsc::UnboundedReceiver<PermissionAsk>,
    options: SessionUiOptions,
    input_rx: Option<InputEventReceiver>,
) -> i32 {
    let SessionUiOptions {
        resume_path,
        first_prompt,
        max_turns,
        wiring,
        config_path,
        follow_up_behavior,
        theme,
        run_edit_cards,
        show_timestamps,
        provider_catalog,
        endpoint_override_notice,
        endpoint_inputs,
        writable_roots,
        worktree,
        mut startup_notices,
        startup_worktree_rollback,
    } = options;
    let mut wiring = wiring;
    let question_rx = if input_rx.is_none() && !wiring.has_interaction() {
        let (interactive_question, rx) = crate::question_ui::InteractiveQuestion::pair();
        wiring = wiring.with_interaction(interactive_question);
        Some(rx)
    } else {
        None
    };
    let startup_trust = if input_rx.is_none() && config_path.is_some() {
        startup_trust::StartupTrust::install(&mut wiring)
    } else {
        None
    };
    let mut route_memory = RouteMemory::install(&mut wiring, &sampler);
    route_memory.endpoint_inputs = endpoint_inputs;
    let new_root = resume_path.is_none();
    let handle = match AgentHost::new_session_with_max_turns(
        cwd,
        sampler.clone(),
        permission.scoped_for_session(),
        resume_path,
        max_turns,
        wiring.clone(),
    )
    .await
    {
        Ok(handle) => handle,
        Err(err) => {
            rollback_startup_worktree_and_print(startup_worktree_rollback, &err.to_string()).await;
            return 2;
        }
    };
    let events = match handle.subscribe() {
        Ok(events) => events,
        Err(err) => {
            if startup_worktree_rollback.is_some() {
                let _ = session_ops::handle_exit_with_warnings(&handle, false).await;
            }
            rollback_startup_worktree_and_print(startup_worktree_rollback, &format!("{err:?}"))
                .await;
            return 2;
        }
    };
    let items = handle.items().await.unwrap_or_default();
    // Footer branch is probed on the frame clock; do not block alt-screen on git.
    let live_auto_compact_threshold =
        Arc::new(AtomicU8::new(sampler.auto_compact_threshold_percent));
    let factory = host_session_factory(
        handle.cwd(),
        route_memory.clone(),
        permission.clone(),
        max_turns,
        wiring.clone(),
        live_auto_compact_threshold.clone(),
        writable_roots,
    );
    if let Some(input_rx) = input_rx {
        let mut view = NullView::default();
        view.set_theme(theme);
        view.set_run_edit_cards(run_edit_cards);
        view.set_show_timestamps(show_timestamps);
        view.replace_items(&items);
        view.reset_usage();
        run_session_loop_with_max_turns(
            handle,
            events,
            permission,
            asks_rx,
            Some(input_rx),
            None,
            first_prompt,
            sampler,
            None,
            factory,
            config_path,
            follow_up_behavior,
            wiring.extensions().skill_user_dir.clone(),
            wiring.extensions().skill_home.clone(),
            live_auto_compact_threshold,
            theme,
            run_edit_cards,
            show_timestamps,
            route_memory.clone(),
            provider_catalog.clone(),
            endpoint_override_notice,
            worktree,
            startup_notices,
            &mut view,
        )
        .await
    } else {
        let cwd = handle.cwd();
        // Keep the same listener from before raw mode through the last frame.
        let mut term_signals = crate::termination::TerminationSignals::new();
        let mut view = match TuiView::enter() {
            Ok(view) => view,
            Err(err) => {
                if startup_worktree_rollback.is_some() {
                    let _ = session_ops::handle_exit_with_warnings(&handle, false).await;
                }
                rollback_startup_worktree_and_print(startup_worktree_rollback, &err.to_string())
                    .await;
                return 2;
            }
        };
        view.config_path = config_path.clone();
        view.skill_user_dir = wiring.extensions().skill_user_dir.clone();
        view.set_header(None, &cwd);
        view.set_theme(theme);
        view.set_run_edit_cards(run_edit_cards);
        view.set_show_timestamps(show_timestamps);
        view.replace_items(&items);
        view.reset_usage();
        let mut term_rx = spawn_crossterm_events(permission.clone());
        if let (Some(path), Some(trust)) = (config_path.as_deref(), startup_trust) {
            let result = tokio::select! {
                biased;
                code = term_signals.recv() => {
                    permission.set_presented_prompt(None);
                    Err(code)
                }
                result = event_loop::confirm_workspace_trust(
                    &handle, &trust, path, &permission, &mut term_rx, &mut view,
                ) => result,
            };
            if let Err(code) = result {
                drop(view);
                handle_exit(&handle, false).await;
                return code;
            }
        }
        startup_notices.extend(skill_warnings(
            &handle,
            wiring.extensions().skill_home.as_deref(),
            new_root,
        ));
        let (code, path) = run_session_loop_with_question_rx(
            handle,
            events,
            permission,
            asks_rx,
            question_rx,
            None,
            Some(term_rx),
            first_prompt,
            sampler,
            None,
            factory,
            config_path.clone(),
            follow_up_behavior,
            wiring.extensions().skill_user_dir.clone(),
            wiring.extensions().skill_home.clone(),
            live_auto_compact_threshold,
            theme,
            run_edit_cards,
            show_timestamps,
            route_memory,
            provider_catalog,
            endpoint_override_notice,
            worktree,
            startup_notices,
            term_signals,
            &mut view,
        )
        .await;
        drop(view);
        if code == 0 {
            if let Some(id) = exit_resume_id(path, config_path).await {
                use std::io::Write;
                let _ = writeln!(
                    std::io::stdout(),
                    "\x1b[2mResume this session with: tandrio --resume {id}\x1b[0m"
                );
            }
        }
        code
    }
}

async fn exit_resume_id(path: PathBuf, config_path: Option<PathBuf>) -> Option<String> {
    let root = config_path?.parent()?.to_owned();
    bounded_resume_probe(move |mut cancelled| {
        // --resume resolves against the launching shell, even after a worktree switch.
        let cwd = std::env::current_dir().ok()?;
        let dir = root.join("sessions").join(chat::cwd_hash(&cwd).ok()?);
        chat::resume_hint_id(&dir, &path, &mut cancelled)
    })
    .await
}

async fn bounded_resume_probe(
    probe: impl FnOnce(&dyn Fn() -> bool) -> Option<String> + Send + 'static,
) -> Option<String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    // A blocked filesystem call on Tokio's blocking pool would delay runtime
    // shutdown even after timeout. A detached worker can never print late.
    std::thread::Builder::new()
        .spawn(move || {
            let result = probe(&|| tx.is_closed());
            let _ = tx.send(result);
        })
        .ok()?;
    tokio::time::timeout(std::time::Duration::from_millis(100), rx)
        .await
        .ok()?
        .ok()?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        load_config, session_policy_from_app_config, ApiBackend, AuthScheme, Cli, EnvSnapshot,
    };
    use clap::Parser;
    use protocol::{ProviderScope, ThinkingLevel};
    use sampler::derive_provider_scope;
    use shell::session_event_channel;
    use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
    use tokio::time::timeout;
    use tools::{AtomicPermission, PolicyVerdict, ToolAccess};

    #[tokio::test]
    async fn exit_resume_id_does_not_wait_for_a_stalled_probe() {
        let (release, wait) = std::sync::mpsc::channel();
        let (done, stopped) = oneshot::channel();
        let result = timeout(
            Duration::from_secs(2),
            bounded_resume_probe(move |cancelled| {
                let _ = wait.recv_timeout(Duration::from_secs(5));
                let _ = done.send(cancelled());
                Some("too late".into())
            }),
        )
        .await
        .unwrap();
        assert_eq!(result, None);
        release.send(()).unwrap();
        assert!(stopped.await.unwrap());
    }

    #[tokio::test]
    async fn exit_resume_id_requires_persisted_user_turn_in_launch_directory() {
        let home = tempfile::tempdir().unwrap();
        let cwd = std::env::current_dir().unwrap();
        let config = Some(home.path().join(".tandrio/config.toml"));
        let dir = chat::sessions_dir(home.path(), &cwd).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let (id, path) = chat::create_session_file(&dir).unwrap();
        let chat = chat::ChatStateHandle::spawn(path.clone(), "system".into())
            .await
            .unwrap();
        chat.shutdown_history().await.unwrap();
        assert_eq!(exit_resume_id(path.clone(), config.clone()).await, None);
        let chat = chat::ChatStateHandle::spawn(path.clone(), "system".into())
            .await
            .unwrap();
        chat.push_user_message("resume me".into()).await.unwrap();
        chat.shutdown_history().await.unwrap();
        assert_eq!(exit_resume_id(path.clone(), config.clone()).await, Some(id));
        let elsewhere = chat::sessions_dir(home.path(), home.path()).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let moved = elsewhere.join(path.file_name().unwrap());
        std::fs::rename(&path, &moved).unwrap();
        assert_eq!(exit_resume_id(path, config.clone()).await, None);
        assert_eq!(exit_resume_id(moved, config).await, None);
    }

    fn dummy_session_handle() -> (SessionHandle, mpsc::UnboundedReceiver<SessionCommand>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (_event_tx, event_rx) = session_event_channel();
        (
            SessionHandle::from_parts(
                cmd_tx,
                event_rx,
                "test".into(),
                PathBuf::from("/tmp"),
                PathBuf::from("/tmp/test.jsonl"),
                Arc::new(AtomicPermission::deny_by_default()),
            ),
            cmd_rx,
        )
    }

    fn session_accepting_route_changes() -> SessionHandle {
        let (handle, mut cmd_rx) = dummy_session_handle();
        tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                if let SessionCommand::SetRoute { respond_to, .. } = cmd {
                    let _ = respond_to.send(Ok(shell::RouteChange::Changed));
                }
            }
        });
        handle
    }

    fn counting_hanging_factory(calls: Arc<AtomicUsize>) -> SessionFactory {
        Arc::new(move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { std::future::pending().await })
        })
    }

    /// `/exit` during SessionReplacePhase is toasted and ignored; retry until idle.
    async fn exit_ui_after_session_replace(
        input_tx: InputEventSender,
        ui: tokio::task::JoinHandle<i32>,
    ) -> i32 {
        timeout(Duration::from_secs(15), async move {
            let mut ui = ui;
            loop {
                tokio::select! {
                    biased;
                    res = &mut ui => return res.expect("ui task"),
                    _ = tokio::time::sleep(Duration::from_millis(20)) => {
                        let _ = input_tx.send(InputEvent::Line("/exit".into()));
                    }
                }
            }
        })
        .await
        .expect("session UI should finish after replacement")
    }

    fn sample_replace_request() -> SessionReplaceRequest {
        SessionReplaceRequest {
            remember: None,
            operation: UiOperation::Clearing,
            cwd: None,
            resume_path: None,
            abandon_path: None,
            create_worktree: None,
            post_replace: PostReplaceAction::None,
        }
    }

    #[test]
    fn session_replace_idle_enters_creating() {
        let calls = Arc::new(AtomicUsize::new(0));
        let factory = counting_hanging_factory(calls.clone());
        let phase = start_session_replace(
            sample_replace_request(),
            ReplaceBusy {
                queue: false,
                compact: false,
                rewind: false,
                model_switch: false,
            },
            &factory,
        );
        assert!(
            matches!(phase, SessionReplacePhase::Creating { .. }),
            "idle /clear|/resume must start Creating immediately"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn session_replace_turn_enters_cancelling() {
        let calls = Arc::new(AtomicUsize::new(0));
        let factory = counting_hanging_factory(calls.clone());
        let phase = start_session_replace(
            sample_replace_request(),
            ReplaceBusy {
                queue: true,
                compact: false,
                rewind: false,
                model_switch: false,
            },
            &factory,
        );
        assert!(matches!(phase, SessionReplacePhase::Cancelling(_)));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "busy turn must not create a session before cancel ack"
        );
    }

    #[test]
    fn session_replace_queue_enters_cancelling() {
        let calls = Arc::new(AtomicUsize::new(0));
        let factory = counting_hanging_factory(calls.clone());
        let phase = start_session_replace(
            sample_replace_request(),
            ReplaceBusy {
                queue: true,
                compact: false,
                rewind: false,
                model_switch: false,
            },
            &factory,
        );
        assert!(matches!(phase, SessionReplacePhase::Cancelling(_)));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn session_replace_compact_enters_cancelling() {
        let calls = Arc::new(AtomicUsize::new(0));
        let factory = counting_hanging_factory(calls.clone());
        let phase = start_session_replace(
            sample_replace_request(),
            ReplaceBusy {
                queue: false,
                compact: true,
                rewind: false,
                model_switch: false,
            },
            &factory,
        );
        assert!(matches!(phase, SessionReplacePhase::Cancelling(_)));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn session_replace_rewind_enters_waiting_for_operation() {
        let calls = Arc::new(AtomicUsize::new(0));
        let factory = counting_hanging_factory(calls.clone());
        let phase = start_session_replace(
            sample_replace_request(),
            ReplaceBusy {
                queue: false,
                compact: false,
                rewind: true,
                model_switch: false,
            },
            &factory,
        );
        assert!(matches!(phase, SessionReplacePhase::WaitingForOperation(_)));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "rewind must not create a session or send work to the factory"
        );
    }

    #[test]
    fn session_replace_duplicate_cancel_ack_does_not_create_twice() {
        let calls = Arc::new(AtomicUsize::new(0));
        let factory = counting_hanging_factory(calls.clone());
        let mut phase = Some(SessionReplacePhase::Cancelling(sample_replace_request()));
        assert!(advance_cancelling_to_creating(&mut phase, &factory));
        assert!(matches!(phase, Some(SessionReplacePhase::Creating { .. })));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!advance_cancelling_to_creating(&mut phase, &factory));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn session_replace_duplicate_turn_ended_does_not_create_twice() {
        let calls = Arc::new(AtomicUsize::new(0));
        let factory = counting_hanging_factory(calls.clone());
        let mut phase = Some(SessionReplacePhase::Cancelling(sample_replace_request()));
        assert!(advance_cancelling_to_creating(&mut phase, &factory));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            !advance_cancelling_to_creating(&mut phase, &factory),
            "matching TurnEnded after cancel ack must not start a second factory call"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn apply_replaced_session_to_view_clears_permission_overlay() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

        let mut v = TuiView::headless_for_test(80, 24);
        v.set_permission_ask(Some(("bash", "echo")));
        apply_replaced_session_to_view(&mut v, &PromptQueueView::default(), &[]);
        let y = Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(
            v.handle_crossterm(y).is_none(),
            "y after session replace must type into the box, not act as Allow"
        );
        assert!(!v.input_is_empty());
    }

    #[test]
    fn apply_replaced_session_to_view_clears_help_and_picker() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

        let mut v = TuiView::headless_for_test(80, 24);
        assert_eq!(
            v.overlay(crate::ui::OverlayCommand::Open(
                crate::ui::OverlayOpen::Help {
                    session_id: "sess-1".into(),
                }
            )),
            crate::ui::OverlayAck::Hosted
        );
        apply_replaced_session_to_view(&mut v, &PromptQueueView::default(), &[]);
        let a = Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert!(v.handle_crossterm(a.clone()).is_none());
        assert!(
            !v.input_is_empty(),
            "help must close on session replace so typing goes to the input"
        );

        v.clear_input();
        let _ = v.overlay(crate::ui::OverlayCommand::Open(
            crate::ui::OverlayOpen::Resume {
                generation: 1,
                scanning: false,
                entries: vec![SessionPickerEntry {
                    last_turn: None,
                    path: PathBuf::from("/tmp/a.jsonl"),
                    title: "A".into(),
                    detail: "now".into(),
                    modified: SystemTime::UNIX_EPOCH,
                    id: None,
                    created_at: None,
                    git_branch: None,
                    creation_source: None,
                }],
            },
        ));
        apply_replaced_session_to_view(&mut v, &PromptQueueView::default(), &[]);
        assert!(v.handle_crossterm(a).is_none());
        assert!(
            !v.input_is_empty(),
            "picker must close on session replace so typing goes to the input"
        );
    }

    #[test]
    fn apply_replaced_session_clears_todos_and_rewind_replace_keeps_them() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::TodosUpdated {
            items: vec![tools::TodoItem {
                id: "a".into(),
                content: "read".into(),
                status: tools::TodoStatus::Pending,
            }],
            prompt_text: "- [pending] a: read\n".into(),
            generation: 1,
        });
        v.replace_items(&[]);
        assert_eq!(v.todos.len(), 1);
        apply_replaced_session_to_view(
            &mut v,
            &PromptQueueView::default(),
            &[
                ConversationItem::assistant(
                    "",
                    vec![protocol::ToolCall {
                        id: "c1".into(),
                        name: "todo_write".into(),
                        arguments: "{}".into(),
                    }],
                ),
                ConversationItem::tool_result("c1", "UNIQUE_TODO_RESULT"),
            ],
        );
        assert!(v.todos.is_empty(), "history must not refill the pane");
    }

    fn overlay_esc() -> crossterm::event::Event {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
    }

    fn sample_mcp_server(status: McpServerStatus, tool_count: usize) -> McpServerInfo {
        McpServerInfo {
            name: "docs".into(),
            status,
            tool_count,
            last_error: None,
        }
    }

    fn sample_skill() -> SkillInfo {
        SkillInfo {
            name: "review".into(),
            description: "Review the diff.".into(),
            path: PathBuf::from("/repo/.tandrio/skills/review/SKILL.md"),
            base_directory: PathBuf::from("/repo/.tandrio/skills/review"),
            model_base_directory: ".tandrio/skills/review".into(),
            source: "/repo/.tandrio/skills".into(),
            model_source: ".tandrio/skills".into(),
            hash: "h".into(),
            enabled: true,
            user_invocable: true,
            disable_model_invocation: false,
            argument_hint: None,
        }
    }

    #[test]
    fn build_skills_overlay_tags_user_dir_as_user_group() {
        let mut skill = sample_skill();
        skill.source = "/Users/me/.tandrio/skills".into();
        let overlay = skills_overlay_items(
            &[skill],
            &[],
            Some(Path::new("/Users/me/.tandrio")),
            Some(Path::new("/Users/me")),
        );
        match &overlay[0] {
            SkillsOverlayItem::Skill { group, .. } => {
                assert_eq!(*group, SkillModalGroup::User)
            }
            _ => panic!("expected skill"),
        }
    }

    #[test]
    fn preview_and_unknown_slash_normalize_skill_query() {
        let mut skill = sample_skill();
        skill.name = "presentations".into();
        let skills = vec![skill];
        assert_eq!(preview_skill_invoke(&skills, "Presentations"), Ok(()));
        let (name, args) = unknown_skill_parts("/Presentations extra").unwrap();
        assert_eq!(name, "Presentations");
        assert_eq!(args, "extra");
        assert!(
            cached_skill(&skills, &name).is_some(),
            "/Presentations must hit presentations in the cache"
        );
        assert!(cached_skill(&skills, "!!!").is_none());
    }

    #[test]
    fn refresh_mcps_overlay_after_esc_does_not_reopen() {
        use crate::ui::OverlayKind;

        let mut view = TuiView::headless_for_test(80, 24);
        let servers = vec![sample_mcp_server(McpServerStatus::Connecting, 0)];
        let tools = BTreeMap::new();
        open_mcps_overlay(&mut view, &servers, &tools);
        assert!(view.overlay_open(OverlayKind::Mcps));

        let updated = vec![sample_mcp_server(McpServerStatus::Ready, 2)];
        refresh_mcps_overlay(&mut view, &updated, &tools);
        assert!(view.overlay_open(OverlayKind::Mcps));

        assert!(view.handle_crossterm(overlay_esc()).is_none());
        assert!(!view.overlay_open(OverlayKind::Mcps));
        refresh_mcps_overlay(&mut view, &updated, &tools);
        assert!(!view.overlay_open(OverlayKind::Mcps));
    }

    #[test]
    fn refresh_skills_overlay_after_esc_does_not_reopen() {
        use crate::ui::OverlayKind;

        let mut view = TuiView::headless_for_test(80, 24);
        let skills = vec![sample_skill()];
        open_skills_overlay(
            &mut view,
            &skills,
            &[],
            Path::new("/repo"),
            None,
            None,
            None,
        );
        assert!(view.overlay_open(OverlayKind::Skills));

        assert!(view.handle_crossterm(overlay_esc()).is_none());
        assert!(!view.overlay_open(OverlayKind::Skills));
        refresh_skills_overlay(&mut view, &skills, &[], None, None);
        assert!(!view.overlay_open(OverlayKind::Skills));
    }

    #[tokio::test]
    async fn skills_overlay_try_invoke_closes_only_on_preview_success() {
        use crate::ui::OverlayKind;

        let mut view = TuiView::headless_for_test(80, 24);
        let mut disabled = sample_skill();
        disabled.enabled = false;
        open_skills_overlay(
            &mut view,
            &[disabled.clone()],
            &[],
            Path::new("/repo"),
            None,
            None,
            None,
        );
        assert!(view.overlay_open(OverlayKind::Skills));

        let (handle, _cmd_rx) = dummy_session_handle();
        let mut queue = PromptQueueView::default();
        let mut echoed = HashSet::new();
        let rewind_rx = None;
        try_invoke_skill(
            &handle,
            &mut queue,
            &mut echoed,
            &None,
            &rewind_rx,
            &None,
            &[disabled],
            &mut view,
            "review".into(),
            String::new(),
            "/skills review".into(),
            Vec::new(),
        );
        assert!(
            view.overlay_open(OverlayKind::Skills),
            "preview failure must keep the overlay open"
        );

        let ready = sample_skill();
        open_skills_overlay(
            &mut view,
            std::slice::from_ref(&ready),
            &[],
            Path::new("/repo"),
            None,
            None,
            None,
        );
        try_invoke_skill(
            &handle,
            &mut queue,
            &mut echoed,
            &None,
            &rewind_rx,
            &None,
            &[ready],
            &mut view,
            "review".into(),
            String::new(),
            "/skills review".into(),
            Vec::new(),
        );
        assert!(
            !view.overlay_open(OverlayKind::Skills),
            "preview success must close the overlay"
        );
        assert!(!view.overlay_open(OverlayKind::Mcps));
    }

    #[test]
    fn finish_skills_reload_does_not_open_closed_tui_overlay() {
        use crate::ui::OverlayKind;

        let mut view = TuiView::headless_for_test(80, 24);
        let skills = vec![sample_skill()];
        finish_skills_reload(
            &mut view,
            SkillReloadContext {
                skills: &skills,
                diagnostics: &[],
                cwd: Path::new("/repo"),
                home: None,
                user_dir: None,
                skill_home: None,
            },
            Ok(()),
        );
        assert!(
            !view.overlay_open(OverlayKind::Skills),
            "typed /skills reload must not open the TUI picker"
        );
    }

    #[test]
    fn finish_skills_reload_does_not_steal_mcps_overlay() {
        let mut view = TuiView::headless_for_test(80, 24);
        let skills = vec![sample_skill()];
        let servers = vec![sample_mcp_server(McpServerStatus::Ready, 1)];
        let tools = BTreeMap::new();
        open_skills_overlay(
            &mut view,
            &skills,
            &[],
            Path::new("/repo"),
            None,
            None,
            None,
        );
        assert!(view.handle_crossterm(overlay_esc()).is_none());
        open_mcps_overlay(&mut view, &servers, &tools);
        assert!(view.overlay_open(crate::ui::OverlayKind::Mcps));
        assert!(!view.overlay_open(crate::ui::OverlayKind::Skills));

        finish_skills_reload(
            &mut view,
            SkillReloadContext {
                skills: &skills,
                diagnostics: &[],
                cwd: Path::new("/repo"),
                home: None,
                user_dir: None,
                skill_home: None,
            },
            Ok(()),
        );
        assert!(
            view.overlay_open(crate::ui::OverlayKind::Mcps),
            "reload completion must not replace an open MCP overlay"
        );
        assert!(!view.overlay_open(crate::ui::OverlayKind::Skills));
    }

    #[test]
    fn finish_skills_reload_keeps_open_skills_overlay() {
        let mut view = TuiView::headless_for_test(80, 24);
        let skills = vec![sample_skill()];
        open_skills_overlay(
            &mut view,
            &skills,
            &[],
            Path::new("/repo"),
            None,
            None,
            None,
        );
        finish_skills_reload(
            &mut view,
            SkillReloadContext {
                skills: &skills,
                diagnostics: &[],
                cwd: Path::new("/repo"),
                home: None,
                user_dir: None,
                skill_home: None,
            },
            Ok(()),
        );
        assert!(view.overlay_open(crate::ui::OverlayKind::Skills));
    }

    #[tokio::test]
    async fn toggle_skill_enabled_optimistic_cache_blocks_invoke() {
        use crate::ui::OverlayKind;

        let mut view = TuiView::headless_for_test(80, 24);
        let mut skills = vec![sample_skill()];
        open_skills_overlay(
            &mut view,
            &skills,
            &[],
            Path::new("/repo"),
            None,
            None,
            None,
        );
        let (handle, _cmd_rx) = dummy_session_handle();
        let queue = PromptQueueView::default();
        let compact_rx = None;
        let rewind_rx = None;
        let skills_rx = None;
        let mut skill_toggle_rx = None;
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");

        toggle_skill_enabled(
            SkillToggleContext {
                handle: &handle,
                queue: &queue,
                compact_rx: &compact_rx,
                rewind_rx: &rewind_rx,
                route_receipt: &None,
                skills_rx: &skills_rx,
                reload_rx: &None,
                skill_toggle_rx: &mut skill_toggle_rx,
                skills_cache: &mut skills,
                config_path: Some(config_path.as_path()),
                user_dir: None,
                skill_home: None,
            },
            &mut view,
            "review".into(),
        );

        assert!(
            !skills[0].enabled,
            "disk write must flip the live catalog before the actor returns"
        );
        assert!(skill_toggle_rx.is_some());
        assert!(
            view.overlay_open(OverlayKind::Skills),
            "open overlay must stay up after the optimistic toggle"
        );

        let mut queue = PromptQueueView::default();
        let mut echoed = HashSet::new();
        try_invoke_skill(
            &handle,
            &mut queue,
            &mut echoed,
            &None,
            &rewind_rx,
            &None,
            &skills,
            &mut view,
            "review".into(),
            String::new(),
            "/skills review".into(),
            Vec::new(),
        );
        assert!(
            view.overlay_open(crate::ui::OverlayKind::Skills),
            "Enter after Space must see the disabled skill and keep the overlay"
        );
    }

    #[test]
    fn toggle_skill_enabled_in_flight_is_busy() {
        let mut view = TuiView::headless_for_test(80, 24);
        let mut skills = vec![sample_skill()];
        open_skills_overlay(
            &mut view,
            &skills,
            &[],
            Path::new("/repo"),
            None,
            None,
            None,
        );
        let (handle, _cmd_rx) = dummy_session_handle();
        let queue = PromptQueueView::default();
        let compact_rx = None;
        let rewind_rx = None;
        let skills_rx = None;
        let (tx, rx) = oneshot::channel();
        let mut skill_toggle_rx = Some(rx);
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");

        toggle_skill_enabled(
            SkillToggleContext {
                handle: &handle,
                queue: &queue,
                compact_rx: &compact_rx,
                rewind_rx: &rewind_rx,
                route_receipt: &None,
                skills_rx: &skills_rx,
                reload_rx: &None,
                skill_toggle_rx: &mut skill_toggle_rx,
                skills_cache: &mut skills,
                config_path: Some(config_path.as_path()),
                user_dir: None,
                skill_home: None,
            },
            &mut view,
            "review".into(),
        );

        assert!(
            tx.send(Ok(())).is_ok(),
            "second Space must not drop the in-flight toggle oneshot"
        );
        assert!(
            !config_path.exists(),
            "busy toggle must not write the config"
        );
        assert!(
            skills[0].enabled,
            "busy toggle must not change the live catalog"
        );
    }

    struct ModelProbe {
        inner: NullView,
        toasts: Vec<String>,
        systems: Vec<String>,
        overlay: Option<(String, Option<String>, Vec<crate::ui::ModelPickerEntry>)>,
        model: Option<String>,
        footer: Option<(String, String, usize, Option<String>)>,
        context_window: Option<u64>,
        hosted: bool,
    }

    impl ModelProbe {
        fn hosted() -> Self {
            Self {
                inner: NullView::default(),
                toasts: Vec::new(),
                systems: Vec::new(),
                overlay: None,
                model: None,
                footer: None,
                context_window: None,
                hosted: true,
            }
        }

        fn null() -> Self {
            Self {
                hosted: false,
                ..Self::hosted()
            }
        }
    }

    impl TerminalEvents for ModelProbe {}

    impl SessionView for ModelProbe {
        fn echo_user(&mut self, text: &str) {
            self.inner.echo_user(text);
        }
        fn begin_turn(&mut self) {
            self.inner.begin_turn();
        }
        fn apply_event(&mut self, event: &SessionEvent) {
            self.inner.apply_event(event);
        }
        fn system(&mut self, text: &str, kind: SystemKind) {
            self.systems.push(text.to_string());
            self.inner.system(text, kind);
        }
        fn set_permission_ask(&mut self, ask: Option<(&str, &str)>) {
            self.inner.set_permission_ask(ask);
        }
        fn set_permission_preview(&mut self, name: &str, preview: &tools::PermissionPreview) {
            self.inner.set_permission_preview(name, preview);
        }
        fn set_permission_card(&mut self, card: Option<&crate::ui::PermissionCardSnapshot>) {
            self.inner.set_permission_card(card);
        }
        fn set_permission_guidance(&mut self, prompt_id: uuid::Uuid, active: bool) {
            self.inner.set_permission_guidance(prompt_id, active);
        }
        fn permission_resolved(&mut self, allowed: bool) {
            self.inner.permission_resolved(allowed);
        }
        fn set_permission_mode(&mut self, bypass: bool, accept_edits: bool, auto_approve: bool) {
            self.inner
                .set_permission_mode(bypass, accept_edits, auto_approve);
        }
        fn bind_permission_session(
            &mut self,
            session_id: &str,
            workspace: Option<&protocol::WorkspaceIdentity>,
        ) {
            self.inner.bind_permission_session(session_id, workspace);
        }
        fn permission_view_session_id(&self) -> Option<String> {
            self.inner.permission_view_session_id()
        }
        fn set_cancelling(&mut self) {
            self.inner.set_cancelling();
        }
        fn clear_cancelling(&mut self) {
            self.inner.clear_cancelling();
        }
        fn set_queue(&mut self, queue: &PromptQueueView) {
            self.inner.set_queue(queue);
        }
        fn set_model(&mut self, model: &str) {
            self.model = Some(model.to_string());
            self.inner.set_model(model);
        }
        fn set_model_footer(
            &mut self,
            model_id: &str,
            provider: &str,
            provider_count: usize,
            thinking: Option<&str>,
        ) {
            self.footer = Some((
                model_id.to_string(),
                provider.to_string(),
                provider_count,
                thinking.map(str::to_string),
            ));
            self.set_model(model_id);
        }
        fn set_header(&mut self, branch: Option<&str>, cwd: &Path) {
            self.inner.set_header(branch, cwd);
        }
        fn set_context_window(&mut self, window: Option<u64>) {
            self.context_window = window;
            self.inner.set_context_window(window);
        }
        fn replace_items(&mut self, items: &[ConversationItem]) {
            self.inner.replace_items(items);
        }
        fn reset_usage(&mut self) {
            self.inner.reset_usage();
        }
        fn tick(&mut self, now: Instant) {
            self.inner.tick(now);
        }
        fn input_is_empty(&self) -> bool {
            self.inner.input_is_empty()
        }
        fn clear_input(&mut self) {
            self.inner.clear_input();
        }
        fn set_input(&mut self, text: &str) {
            self.inner.set_input(text);
        }
        fn set_ui_operation(&mut self, operation: Option<UiOperation>) {
            self.inner.set_ui_operation(operation);
        }
        fn set_session_replace_pending(&mut self, pending: bool) {
            self.inner.set_session_replace_pending(pending);
        }
        fn toast(&mut self, text: &str, duration: Duration, kind: ToastKind) {
            self.toasts.push(text.to_string());
            self.inner.toast(text, duration, kind);
        }
        fn overlay(&mut self, cmd: crate::ui::OverlayCommand) -> crate::ui::OverlayAck {
            match cmd {
                crate::ui::OverlayCommand::Open(crate::ui::OverlayOpen::Model {
                    current,
                    small,
                    entries,
                })
                | crate::ui::OverlayCommand::Refresh(crate::ui::OverlayRefresh::Model {
                    current,
                    small,
                    entries,
                }) => {
                    self.overlay = Some((current, small, entries));
                }
                crate::ui::OverlayCommand::Close(crate::ui::OverlayKind::Model)
                | crate::ui::OverlayCommand::CloseAll => {
                    self.overlay = None;
                }
                _ => {}
            }
            if self.hosted {
                crate::ui::OverlayAck::Hosted
            } else {
                crate::ui::OverlayAck::Unhosted
            }
        }
        fn hosts_overlays(&self) -> bool {
            self.hosted
        }
    }

    fn bare_model(
        id: &str,
        name: &str,
        context_window: Option<u64>,
        max_completion_tokens: Option<u32>,
    ) -> ModelCapabilities {
        ModelCapabilities {
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            id: id.to_string(),
            name: name.to_string(),
            headers: Vec::new(),
            context_window,
            max_completion_tokens,
            parallel_tool_calls: None,
            accepts_images: true,
            reasoning: false,
            startup_thinking: None,
            thinking_map: BTreeMap::new(),
        }
    }

    fn provider_catalog(models: Vec<ModelCapabilities>) -> ProviderCatalog {
        ProviderCatalog {
            prompt_cache_enabled: true,
            providers: vec![ProviderDefinition {
                prompt_cache_overrides: Default::default(),
                route_name: "default".into(),
                api: ApiBackend::ChatCompletions,
                base_url: "https://api.openai.com/v1".into(),
                auth: AuthScheme::None,
                api_key: None,
                headers: Vec::new(),
                query_params: Vec::new(),
                model_discovery: false,
                models_url: None,
                models_inherit_request_config: false,
                include_stream_options: true,
                models,
            }],
            warnings: Vec::new(),
            default_thinking_level: protocol::ThinkingLevel::Medium,
            implicit_context_window: None,
            implicit_max_completion_tokens: None,
        }
    }

    fn catalog_model_ids(catalog: &ProviderCatalog) -> Vec<&str> {
        catalog
            .providers
            .iter()
            .flat_map(|provider| provider.models.iter().map(|model| model.id.as_str()))
            .collect()
    }

    fn fallback_catalog(current: &str) -> ProviderCatalog {
        provider_catalog(vec![bare_model(current, current, None, None)])
    }

    fn bare_route_memory() -> RouteMemory {
        let wiring = SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "gpt-5",
        ));
        RouteMemory::from_wiring(&wiring, &unused_sampler_config())
    }

    fn windowed_route(
        model_id: &str,
        context_window: u64,
        max_completion_tokens: u32,
    ) -> shell::RouteSnapshot {
        let catalog = provider_catalog(vec![bare_model(model_id, model_id, None, None)]);
        let provider = &catalog.providers[0];
        let mut route = crate::route_snapshot_for_model(&catalog, provider, &provider.models[0]);
        route.endpoint.context_window = context_window;
        route.endpoint.max_completion_tokens = max_completion_tokens;
        route.endpoint.context_window_overridden = true;
        route.endpoint.max_completion_tokens_overridden = true;
        route
    }

    fn write_home_config(home: &Path, contents: &str) -> PathBuf {
        let path = crate::config::config_path(home);
        std::fs::create_dir_all(path.parent().expect("config dir")).expect("mkdir");
        std::fs::write(&path, contents).expect("write config");
        path
    }

    fn sample_status(model: &str) -> StatusSnapshot {
        StatusSnapshot {
            model: model.to_string(),
            route_name: "default".into(),
            model_id: model.to_string(),
            reasoning: false,
            thinking: None,
            effort_auto: false,
            thinking_map: BTreeMap::new(),
            accepts_images: true,
            max_completion_tokens: 8_192,
            used_tokens: None,
            cache_usage: Default::default(),
            prompt_cache_enabled: true,
            context_window: Some(256_000),
            auto_compact_threshold_percent: 85,
            base_url: "https://api.example.com/v1".into(),
            small_model: shell::SmallModelRoute::Unconfigured,
        }
    }

    #[test]
    fn model_catalog_reload_sees_new_toml_without_restart() {
        let home = tempfile::tempdir().unwrap();
        let path = write_home_config(
            home.path(),
            r#"
api_key = "test-key"
model = "gpt-5"
"#,
        );
        let mut catalog = fallback_catalog("gpt-5");
        let mut view = ModelProbe::hosted();
        reload_model_catalog(
            Some(path.as_path()),
            "gpt-5",
            &mut catalog,
            &crate::config::ProcessEndpointInputs::default(),
            &mut view,
        );
        assert_eq!(catalog_model_ids(&catalog), ["gpt-5"]);
        assert!(view.toasts.is_empty(), "{:?}", view.toasts);

        std::fs::write(
            &path,
            r#"
api_key = "test-key"
[[models]]
id = "gpt-5"
name = "GPT-5"

[[models]]
id = "gpt-5-mini"
name = "GPT-5 Mini"
"#,
        )
        .unwrap();
        reload_model_catalog(
            Some(path.as_path()),
            "gpt-5",
            &mut catalog,
            &crate::config::ProcessEndpointInputs::default(),
            &mut view,
        );
        assert_eq!(catalog_model_ids(&catalog), ["gpt-5", "gpt-5-mini"]);
        assert!(
            view.toasts.is_empty(),
            "successful reload without duplicates must not toast: {:?}",
            view.toasts
        );
    }

    #[tokio::test]
    async fn startup_model_reselects_omitted_session_id() {
        let (handle, mut cmd_rx) = dummy_session_handle();
        let mut catalog = provider_catalog(vec![bare_model("listed", "listed", None, None)]);
        let mut status = sample_status("not-listed");
        let mut memory = bare_route_memory();
        let mut view = ModelProbe::hosted();
        view.overlay = Some(("listed".into(), None, Vec::new()));
        let queue = PromptQueueView::default();
        handle_model_command(
            &handle,
            Some("not-listed".into()),
            &queue,
            &None,
            &None,
            &None,
            &None,
            None,
            &mut catalog,
            &mut memory,
            &mut status,
            &mut view,
        )
        .await;
        assert!(
            view.toasts.is_empty(),
            "current omitted id must not toast unknown: {:?}",
            view.toasts
        );
        assert!(view.overlay.is_none(), "reselect closes the card");
        assert_eq!(status.model_id, "not-listed");
        assert!(cmd_rx.try_recv().is_err(), "reselect must not switch");

        view.overlay = Some(("listed".into(), None, Vec::new()));
        handle_model_command(
            &handle,
            Some("default/not-listed".into()),
            &queue,
            &None,
            &None,
            &None,
            &None,
            None,
            &mut catalog,
            &mut memory,
            &mut status,
            &mut view,
        )
        .await;
        assert!(view.toasts.is_empty(), "{:?}", view.toasts);
        assert!(view.overlay.is_none());
        assert!(cmd_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn model_unknown_id_toasts_unknown_model() {
        let (handle, _cmd_rx) = dummy_session_handle();
        let mut catalog = fallback_catalog("gpt-5");
        let mut status = sample_status("gpt-5");
        let mut memory = bare_route_memory();
        let mut view = ModelProbe::hosted();
        let queue = PromptQueueView::default();
        handle_model_command(
            &handle,
            Some("nope".into()),
            &queue,
            &None,
            &None,
            &None,
            &None,
            None,
            &mut catalog,
            &mut memory,
            &mut status,
            &mut view,
        )
        .await;
        assert_eq!(
            view.toasts,
            vec!["unknown model. Use /model to select a configured model.".to_string()]
        );
        assert_eq!(status.model, "gpt-5");
        assert!(view.model.is_none());
    }

    #[tokio::test]
    async fn model_busy_toasts_busy() {
        let (handle, _cmd_rx) = dummy_session_handle();
        let mut catalog = provider_catalog(vec![
            bare_model("gpt-5", "gpt-5", None, None),
            bare_model("gpt-5-mini", "gpt-5-mini", None, None),
        ]);
        let mut status = sample_status("gpt-5");
        let mut memory = bare_route_memory();
        let mut view = ModelProbe::hosted();
        let queue = PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: Some("turn-1".into()),
            queued: vec![],
        };
        handle_model_command(
            &handle,
            Some("gpt-5-mini".into()),
            &queue,
            &None,
            &None,
            &None,
            &None,
            None,
            &mut catalog,
            &mut memory,
            &mut status,
            &mut view,
        )
        .await;
        assert_eq!(
            view.toasts,
            vec!["Session busy. Wait for the current operation to finish and retry.".to_string()]
        );
        assert_eq!(status.model, "gpt-5");
        assert!(view.model.is_none());
    }

    #[test]
    fn model_missing_catalog_is_current_only_no_toast() {
        let home = tempfile::tempdir().unwrap();
        let path = crate::config::config_path(home.path());
        let mut catalog = fallback_catalog("gpt-5");
        let mut view = ModelProbe::hosted();
        reload_model_catalog(
            Some(path.as_path()),
            "gpt-5",
            &mut catalog,
            &crate::config::ProcessEndpointInputs::default(),
            &mut view,
        );
        assert_eq!(catalog_model_ids(&catalog), ["gpt-5"]);
        assert!(view.toasts.is_empty(), "{:?}", view.toasts);
    }

    #[test]
    fn skill_preview_errors_include_recovery_in_the_hosted_view() {
        for (error, action) in [
            ("unknown skill", "Run /skills"),
            ("skill is disabled", "Enable it in /skills"),
            (
                "skill is not user-invocable",
                "Choose a user-invocable skill",
            ),
        ] {
            let mut view = ModelProbe::hosted();
            super::overlay_build::report_skill_preview_error(&mut view, true, "review", error);
            assert!(view.toasts[0].contains(error) && view.toasts[0].contains(action));
        }
    }

    #[test]
    fn model_bad_toml_keeps_last_catalog_and_toasts() {
        let home = tempfile::tempdir().unwrap();
        let path = write_home_config(
            home.path(),
            r#"
api_key = "test-key"
[[models]]
id = "gpt-5"
[[models]]
id = "gpt-5-mini"
"#,
        );
        let mut catalog = fallback_catalog("placeholder");
        let mut view = ModelProbe::hosted();
        reload_model_catalog(
            Some(path.as_path()),
            "gpt-5",
            &mut catalog,
            &crate::config::ProcessEndpointInputs::default(),
            &mut view,
        );
        assert!(view.toasts.is_empty(), "{:?}", view.toasts);
        assert_eq!(catalog_model_ids(&catalog).len(), 2);
        std::fs::write(&path, "[[[ not toml").unwrap();
        let mut view = ModelProbe::hosted();
        reload_model_catalog(
            Some(path.as_path()),
            "gpt-5",
            &mut catalog,
            &crate::config::ProcessEndpointInputs::default(),
            &mut view,
        );
        assert_eq!(
            catalog_model_ids(&catalog).len(),
            2,
            "bad toml must keep last good catalog"
        );
        assert_eq!(view.toasts.len(), 1);
        assert!(
            view.toasts[0].contains("config.toml:1:") && view.toasts[0].contains("invalid TOML")
        );
        std::fs::write(
            &path,
            "[[providers]]\nid='relay'\nbase_url='https://example.invalid'\n",
        )
        .unwrap();
        view.toasts.clear();
        reload_model_catalog(
            Some(&path),
            "gpt-5",
            &mut catalog,
            &crate::config::ProcessEndpointInputs::default(),
            &mut view,
        );
        assert_eq!(catalog_model_ids(&catalog).len(), 2);
        assert_eq!(view.toasts.len(), 1);
        let message = &view.toasts[0];
        assert!(
            message
                .starts_with("config.toml:1:1: missing API key for provider 'relay'. Set api_key")
                && message.contains("api_key_env")
                && !message.contains("TANDRIO_API_KEY"),
            "{message}"
        );
    }

    #[test]
    fn model_duplicate_warning_toasts_once() {
        let home = tempfile::tempdir().unwrap();
        let path = write_home_config(
            home.path(),
            r#"
api_key = "test-key"
[[models]]
id = "gpt-5"
[[models]]
id = "gpt-5"
name = "GPT-5 last"
"#,
        );
        let mut catalog = fallback_catalog("gpt-5");
        let mut view = ModelProbe::hosted();
        reload_model_catalog(
            Some(path.as_path()),
            "gpt-5",
            &mut catalog,
            &crate::config::ProcessEndpointInputs::default(),
            &mut view,
        );
        assert_eq!(catalog_model_ids(&catalog), ["gpt-5"]);
        assert_eq!(catalog.providers[0].models[0].name, "GPT-5 last");
        assert_eq!(
            view.toasts,
            vec!["duplicate model id: default/gpt-5. Give each model a unique id within its provider.".to_string()]
        );
    }

    #[test]
    fn model_and_settings_deduplicate_repeated_config_warnings_in_session() {
        let home = tempfile::tempdir().unwrap();
        let path = write_home_config(
            home.path(),
            r#"
api_key = "test-key"
extra_headers = { "x-old" = "1" }
[[models]]
id = "gpt-5"
"#,
        );
        let mut catalog = fallback_catalog("gpt-5");
        let mut shown = HashSet::new();
        let mut view = ModelProbe::hosted();
        let inputs = crate::config::ProcessEndpointInputs::default();

        assert!(reload_model_catalog_with_origins(
            Some(path.as_path()),
            "gpt-5",
            &mut catalog,
            &inputs,
            None,
            &mut shown,
            &mut view,
        )
        .is_some());
        assert_eq!(
            view.toasts,
            vec!["provider default: extra_headers is deprecated; use headers".to_string()]
        );

        // Second reload in the same session suppresses the already-shown warning.
        assert!(reload_model_catalog_with_origins(
            Some(path.as_path()),
            "gpt-5",
            &mut catalog,
            &inputs,
            None,
            &mut shown,
            &mut view,
        )
        .is_some());
        assert_eq!(view.toasts.len(), 1, "{:?}", view.toasts);
    }

    #[test]
    fn reload_without_config_preserves_active_endpoint_command_cwd() {
        let mut catalog = fallback_catalog("gpt-5");
        let mut route = windowed_route("gpt-5", 128_000, 4_096);
        let expected_cwd = PathBuf::from("/tmp/session-cwd");
        route.endpoint.command_cwd = Some(expected_cwd.clone());
        let mut shown = HashSet::new();
        let mut view = ModelProbe::hosted();
        let inputs = crate::config::ProcessEndpointInputs::default();

        let reloaded = reload_model_catalog_with_origins(
            None,
            "gpt-5",
            &mut catalog,
            &inputs,
            Some(&route),
            &mut shown,
            &mut view,
        )
        .expect("reload without config succeeds");
        let preserved = reloaded
            .preserved_endpoint
            .expect("active endpoint preserved when reloading without config");
        assert_eq!(preserved.command_cwd, Some(expected_cwd));
    }

    #[test]
    fn model_picker_uses_bare_id_and_brackets_a_named_provider() {
        let mut catalog = provider_catalog(vec![bare_model(
            "instruct_model",
            "Qwen3.6 35B A3B",
            None,
            None,
        )]);
        catalog.providers[0].route_name = "xisoft".into();
        let (current, small, entries) = model_overlay_from(
            &catalog,
            "xisoft",
            "instruct_model",
            &SmallModelRoute::Unconfigured,
        );
        assert_eq!(current, "xisoft/instruct_model");
        assert_eq!(small, None);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].token, "xisoft/instruct_model");
        assert_eq!(entries[0].model_id, "instruct_model");
        assert_eq!(entries[0].provider, "xisoft");
        assert_eq!(entries[0].name, "Qwen3.6 35B A3B");

        let implicit = provider_catalog(vec![bare_model("gpt-5", "GPT-5", None, None)]);
        let (current, small, entries) = model_overlay_from(
            &implicit,
            "default",
            "gpt-5",
            &SmallModelRoute::Unconfigured,
        );
        assert_eq!(current, "gpt-5");
        assert_eq!(small, None);
        assert_eq!(entries[0].model_id, "gpt-5");
        assert!(entries[0].provider.is_empty());
        assert_eq!(entries[0].name, "GPT-5");
    }

    #[test]
    fn model_picker_never_transfers_roles_from_a_removed_provider() {
        // The remaining provider has both the bare ID and a literal qualified lookalike.
        let catalog = provider_catalog(vec![
            bare_model("foo", "foo", None, None),
            bare_model("b/foo", "b/foo", None, None),
        ]);
        let mut removed = catalog.providers[0].clone();
        removed.route_name = "b".into();
        let snapshot = crate::route_snapshot_for_model(&catalog, &removed, &removed.models[0]);
        for role in [
            SmallModelRoute::Available(snapshot),
            SmallModelRoute::UnavailableInConnection {
                provider: "b".into(),
                model: "foo".into(),
            },
        ] {
            let (current, small, entries) = model_overlay_from(&catalog, "default", "foo", &role);
            assert_eq!(entries[0].token, current);
            assert_eq!(small.as_deref(), Some("b/foo"));
            assert!(entries.iter().all(|row| Some(&row.token) != small.as_ref()));
        }
        let (current, _, entries) =
            model_overlay_from(&catalog, "b", "foo", &SmallModelRoute::Unconfigured);
        assert_eq!(current, "b/foo");
        assert!(entries.iter().all(|row| row.token != current));
    }

    #[tokio::test]
    async fn model_footer_publishes_bare_id_and_provider_count() {
        let handle = session_accepting_route_changes();
        let mut catalog = provider_catalog(vec![bare_model(
            "instruct_model",
            "Qwen3.6 35B A3B",
            None,
            None,
        )]);
        catalog.providers[0].route_name = "xisoft".into();
        let mut status = sample_status("other");
        let mut memory = bare_route_memory();
        let mut view = ModelProbe::null();
        let queue = PromptQueueView::default();
        handle_model_command(
            &handle,
            Some("instruct_model".into()),
            &queue,
            &None,
            &None,
            &None,
            &None,
            None,
            &mut catalog,
            &mut memory,
            &mut status,
            &mut view,
        )
        .await;
        assert_eq!(status.model, "instruct_model");
        assert!(
            view.systems
                .iter()
                .any(|line| line == "model: instruct_model"),
            "{:?}",
            view.systems
        );
        assert_eq!(
            view.footer.as_ref().map(|(id, provider, count, thinking)| (
                id.as_str(),
                provider.as_str(),
                *count,
                thinking.as_deref(),
            )),
            Some(("instruct_model", "xisoft", 1, None))
        );

        status.reasoning = true;
        status.thinking = Some(ThinkingLevel::High);
        super::runtime::publish_model_footer(&mut view, &status, &catalog);
        assert_eq!(
            view.footer
                .as_ref()
                .and_then(|(_, _, _, level)| level.as_deref()),
            Some("high")
        );

        let mut other = catalog.providers[0].clone();
        other.route_name = "other".into();
        other.models[0].id = "other-model".into();
        catalog.providers.push(other);
        handle_model_command(
            &handle,
            Some("other-model".into()),
            &queue,
            &None,
            &None,
            &None,
            &None,
            None,
            &mut catalog,
            &mut memory,
            &mut status,
            &mut view,
        )
        .await;
        assert_eq!(status.model, "(other) other-model");
        assert!(
            view.systems
                .iter()
                .any(|line| line == "model: (other) other-model"),
            "{:?}",
            view.systems
        );
        assert_eq!(
            view.footer.as_ref().map(|(id, provider, count, thinking)| (
                id.as_str(),
                provider.as_str(),
                *count,
                thinking.as_deref(),
            )),
            Some(("other-model", "other", 2, None))
        );
    }

    #[tokio::test]
    async fn model_switch_updates_status_snapshot_and_footer() {
        let (handle, mut cmd_rx) = dummy_session_handle();
        tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                if let SessionCommand::SetRoute {
                    route_name,
                    model_id,
                    respond_to,
                } = cmd
                {
                    assert_eq!(route_name, "default");
                    assert_eq!(model_id, "gpt-5-mini");
                    let _ = respond_to.send(Ok(shell::RouteChange::Changed));
                }
            }
        });
        let mut catalog = provider_catalog(vec![
            bare_model("gpt-5", "GPT-5", Some(256_000), Some(8192)),
            bare_model("gpt-5-mini", "GPT-5 Mini", Some(128_000), Some(4096)),
        ]);
        let mut status = sample_status("gpt-5");
        let mut memory = bare_route_memory();
        let mut view = ModelProbe::hosted();
        view.overlay = Some(model_overlay_from(
            &catalog,
            "default",
            "gpt-5",
            &SmallModelRoute::Unconfigured,
        ));
        let queue = PromptQueueView::default();
        handle_model_command(
            &handle,
            Some("gpt-5-mini".into()),
            &queue,
            &None,
            &None,
            &None,
            &None,
            None,
            &mut catalog,
            &mut memory,
            &mut status,
            &mut view,
        )
        .await;
        assert_eq!(status.model, "gpt-5-mini");
        assert_eq!(status.context_window, Some(128_000));
        assert_eq!(view.model.as_deref(), Some("gpt-5-mini"));
        assert_eq!(view.context_window, Some(128_000));
        assert!(view.overlay.is_none(), "successful switch closes the card");
        assert_eq!(view.toasts, ["model: gpt-5-mini"]);
    }

    #[tokio::test]
    async fn status_overlay_windows_follow_applied_route_snapshot() {
        let handle = session_accepting_route_changes();
        let mut catalog = provider_catalog(vec![
            bare_model("gpt-5", "gpt-5", Some(50_000), Some(1000)),
            bare_model("gpt-5-mini", "gpt-5-mini", Some(40_000), Some(900)),
        ]);
        let current = windowed_route("gpt-5", 111_000, 2222);
        let other = windowed_route("gpt-5-mini", 77_000, 3333);
        let mut memory = bare_route_memory();
        memory.set_routes(vec![current, other], protocol::ThinkingLevel::Medium);
        let mut status = sample_status("gpt-5");
        status.context_window = Some(1);
        status.max_completion_tokens = 1;
        let mut view = ModelProbe::hosted();
        let queue = PromptQueueView::default();
        handle_model_command(
            &handle,
            Some("gpt-5".into()),
            &queue,
            &None,
            &None,
            &None,
            &None,
            None,
            &mut catalog,
            &mut memory,
            &mut status,
            &mut view,
        )
        .await;
        assert_eq!(status.context_window, Some(111_000));
        assert_eq!(status.max_completion_tokens, 2222);
        assert_eq!(view.context_window, Some(111_000));
        assert_eq!(status.model, "gpt-5");

        handle_model_command(
            &handle,
            Some("gpt-5-mini".into()),
            &queue,
            &None,
            &None,
            &None,
            &None,
            None,
            &mut catalog,
            &mut memory,
            &mut status,
            &mut view,
        )
        .await;
        assert_eq!(status.context_window, Some(77_000));
        assert_eq!(status.max_completion_tokens, 3333);
        assert_eq!(view.context_window, Some(77_000));
        assert_ne!(status.context_window, Some(40_000));
    }

    #[tokio::test]
    async fn status_overlay_same_model_endpoint_change_clamps_thinking() {
        let handle = session_accepting_route_changes();
        let mut current = windowed_route("gpt-5", 111_000, 2222);
        current.reasoning = true;
        current
            .thinking_map
            .insert(ThinkingLevel::Low, "low-wire".into());
        let mut memory = bare_route_memory();
        memory.set_routes(vec![current], ThinkingLevel::Medium);
        let mut status = sample_status("gpt-5");
        status.reasoning = true;
        status.thinking = Some(ThinkingLevel::Medium);
        status
            .thinking_map
            .insert(ThinkingLevel::Medium, "med-wire".into());
        let mut catalog = provider_catalog(vec![bare_model("gpt-5", "gpt-5", None, None)]);
        let mut view = ModelProbe::hosted();
        let queue = PromptQueueView::default();
        handle_model_command(
            &handle,
            Some("gpt-5".into()),
            &queue,
            &None,
            &None,
            &None,
            &None,
            None,
            &mut catalog,
            &mut memory,
            &mut status,
            &mut view,
        )
        .await;
        assert_eq!(status.thinking, Some(ThinkingLevel::Low));
        assert!(status.thinking_map.contains_key(&ThinkingLevel::Low));
        assert!(!status.thinking_map.contains_key(&ThinkingLevel::Medium));
        assert!(view.toasts.is_empty(), "{:?}", view.toasts);

        let mut off = windowed_route("gpt-5", 111_000, 2222);
        off.endpoint.base_url = "https://other.example/v1".into();
        off.reasoning = false;
        memory.set_routes(vec![off], ThinkingLevel::Medium);
        handle_model_command(
            &handle,
            Some("gpt-5".into()),
            &queue,
            &None,
            &None,
            &None,
            &None,
            None,
            &mut catalog,
            &mut memory,
            &mut status,
            &mut view,
        )
        .await;
        assert_eq!(status.thinking, None);
        assert!(!status.reasoning);

        let mut map_only = windowed_route("gpt-5", 111_000, 2222);
        map_only.endpoint.base_url = "https://other.example/v1".into();
        map_only.reasoning = true;
        map_only
            .thinking_map
            .insert(ThinkingLevel::Low, "low-wire".into());
        *memory
            .live
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = map_only.clone();
        map_only.thinking_map.clear();
        map_only
            .thinking_map
            .insert(ThinkingLevel::High, "high-wire".into());
        memory.set_routes(vec![map_only], ThinkingLevel::Medium);
        status.reasoning = true;
        status.thinking = Some(ThinkingLevel::Low);
        status.thinking_map.clear();
        status
            .thinking_map
            .insert(ThinkingLevel::Low, "low-wire".into());
        handle_model_command(
            &handle,
            Some("gpt-5".into()),
            &queue,
            &None,
            &None,
            &None,
            &None,
            None,
            &mut catalog,
            &mut memory,
            &mut status,
            &mut view,
        )
        .await;
        assert_eq!(status.thinking, Some(ThinkingLevel::Low));
        assert_eq!(
            status
                .thinking_map
                .get(&ThinkingLevel::Low)
                .map(String::as_str),
            Some("low-wire")
        );
        assert!(!status.thinking_map.contains_key(&ThinkingLevel::High));
    }

    #[tokio::test]
    async fn status_overlay_reload_keeps_startup_model_windows() {
        let home = tempfile::tempdir().unwrap();
        let path = write_home_config(
            home.path(),
            r#"
api_key = "test-key"
[[models]]
id = "gpt-5"
[[models]]
id = "gpt-5-mini"
context_window = 9000
"#,
        );
        let (handle, mut cmd_rx) = dummy_session_handle();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = seen.clone();
        tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                if let SessionCommand::ReplaceRoutes {
                    routes, respond_to, ..
                } = cmd
                {
                    *captured.lock().expect("routes") = routes;
                    let _ = respond_to.send(Ok(()));
                }
            }
        });
        let mut memory = bare_route_memory();
        memory.startup = windowed_route("gpt-5", 111_000, 2222);
        memory.endpoint_inputs.cli_context_window = Some(111_000);
        let mut catalog = fallback_catalog("gpt-5");
        let mut status = sample_status("gpt-5");
        let mut view = ModelProbe::hosted();
        let queue = PromptQueueView::default();
        handle_model_command(
            &handle,
            None,
            &queue,
            &None,
            &None,
            &None,
            &None,
            Some(path.as_path()),
            &mut catalog,
            &mut memory,
            &mut status,
            &mut view,
        )
        .await;
        let routes = seen.lock().expect("routes").clone();
        let gpt5 = routes
            .iter()
            .find(|route| route.model_id == "gpt-5")
            .expect("startup model");
        let gpt5_mini = routes
            .iter()
            .find(|route| route.model_id == "gpt-5-mini")
            .expect("other model");
        assert_eq!(gpt5.endpoint.context_window, 111_000);
        assert!(gpt5.endpoint.context_window_overridden);
        assert_eq!(gpt5.endpoint.max_completion_tokens, 8_192);
        assert!(!gpt5.endpoint.max_completion_tokens_overridden);
        assert_eq!(gpt5_mini.endpoint.context_window, 9_000);
        assert!(gpt5_mini.endpoint.context_window_overridden);
        assert_eq!(gpt5_mini.endpoint.max_completion_tokens, 8_192);
        assert!(!gpt5_mini.endpoint.max_completion_tokens_overridden);
        assert_eq!(memory.routes().len(), routes.len());
    }

    #[tokio::test]
    async fn model_reload_keeps_process_base_url_on_default_models() {
        let home = tempfile::tempdir().unwrap();
        let path = write_home_config(
            home.path(),
            r#"
api_key = "file-key"
base_url = "https://file.example/v1"
[[models]]
id = "gpt-5"
[[models]]
id = "gpt-5-mini"

[[providers]]
id = "openai"
base_url = "https://named.example/v1"
api_key = "named-key"

[[providers.models]]
id = "gpt-5"
"#,
        );
        let (handle, mut cmd_rx) = dummy_session_handle();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = seen.clone();
        tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                if let SessionCommand::ReplaceRoutes {
                    routes, respond_to, ..
                } = cmd
                {
                    *captured.lock().expect("routes") = routes;
                    let _ = respond_to.send(Ok(()));
                }
            }
        });
        let mut memory = bare_route_memory();
        memory.startup = windowed_route("gpt-5", 111_000, 2222);
        memory.endpoint_inputs.base_url = Some("https://override.example/v1".into());
        let mut catalog = fallback_catalog("gpt-5");
        let mut status = sample_status("gpt-5");
        let mut view = ModelProbe::hosted();
        let queue = PromptQueueView::default();
        handle_model_command(
            &handle,
            None,
            &queue,
            &None,
            &None,
            &None,
            &None,
            Some(path.as_path()),
            &mut catalog,
            &mut memory,
            &mut status,
            &mut view,
        )
        .await;
        let routes = seen.lock().expect("routes").clone();
        let url_of = |route_name: &str, model_id: &str| {
            routes
                .iter()
                .find(|route| route.route_name == route_name && route.model_id == model_id)
                .unwrap_or_else(|| panic!("missing {route_name}/{model_id}"))
                .endpoint
                .base_url
                .clone()
        };
        assert_eq!(url_of("default", "gpt-5"), "https://override.example/v1");
        assert_eq!(
            url_of("default", "gpt-5-mini"),
            "https://override.example/v1"
        );
        assert_eq!(url_of("openai", "gpt-5"), "https://named.example/v1");
        let startup = routes
            .iter()
            .find(|route| route.route_name == "default" && route.model_id == "gpt-5")
            .expect("startup model");
        assert_eq!(startup.endpoint.context_window, 256_000);
        assert!(!startup.endpoint.context_window_overridden);
        assert_eq!(startup.endpoint.max_completion_tokens, 8_192);
        assert!(!startup.endpoint.max_completion_tokens_overridden);
    }

    #[test]
    fn pc_review_missing_file_keeps_process_endpoint() {
        for (host, via_env) in [("api.x.ai", true), ("gateway.example", false)] {
            let mut inputs = crate::config::ProcessEndpointInputs {
                env_api_key: Some("process-key".into()),
                ..Default::default()
            };
            let url = format!("https://{host}/v1");
            if via_env {
                inputs.env_base_url = Some(url.clone());
            } else {
                inputs.base_url = Some(url.clone());
            }
            let mut catalog = fallback_catalog("m");
            let mut view = ModelProbe::hosted();
            assert!(reload_model_catalog(
                None,
                "m",
                &mut catalog,
                &inputs,
                &mut view
            ));
            let route = &crate::route_snapshots_from_catalog(&catalog)[0];
            assert_eq!(route.endpoint.base_url, url);
            assert_eq!(route.endpoint.api_key.as_deref(), Some("process-key"));
            assert_eq!(
                route.endpoint.prompt_cache.supports_prompt_cache_key,
                via_env
            );
            assert_eq!(
                route.endpoint.prompt_cache.session_header.as_deref(),
                via_env.then_some("x-grok-conv-id")
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pc_review_reload_clamps_active_and_unrecorded_resume() {
        for local in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            let source = format!("models=[{{id='startup',prompt_cache={local}}}]\nauth='none'\nmodel='startup'\nbase_url='https://api.x.ai/v1'\n");
            std::fs::write(&path, source).unwrap();
            let cfg = crate::load_config_from_path(
                &clap::Parser::try_parse_from(["tandrio"]).unwrap(),
                &crate::EnvSnapshot::default(),
                &path,
            )
            .unwrap();
            let mut wiring = crate::session_wiring_from_app_config(
                &cfg,
                dir.path(),
                ProviderScope::new(cfg.api, cfg.route_name.clone(), cfg.model.clone()),
            )
            .unwrap();
            let sampler = shell::sampler_config_from_route(
                wiring.routing().active_route.as_ref().unwrap(),
                85,
            )
            .unwrap();
            let mut memory = RouteMemory::install(&mut wiring, &sampler);
            let (permission, _) = InteractivePermission::pair();
            let factory = host_session_factory(
                dir.path().into(),
                memory.clone(),
                permission,
                None,
                wiring,
                Arc::new(AtomicU8::new(85)),
                vec![],
            );
            let mut opened = factory(Default::default()).await.unwrap();
            let handle = opened.guard.take().unwrap();
            let revision = handle.config_snapshot().await.unwrap().revision;
            let mut catalog = cfg.catalog.clone();
            let mut status = sample_status("startup");
            let mut view = ModelProbe::hosted();
            std::fs::write(&path,"prompt_cache=false\nauth='none'\nmodel='replacement'\nbase_url='https://replacement.example/v1'").unwrap();
            handle_model_command(
                &handle,
                None,
                &PromptQueueView::default(),
                &None,
                &None,
                &None,
                &None,
                Some(&path),
                &mut catalog,
                &mut memory,
                &mut status,
                &mut view,
            )
            .await;
            let after = handle.config_snapshot().await.unwrap();
            assert_eq!(after.revision, revision);
            let assert_status = |status: &StatusSnapshot, expected| {
                let mut output = ModelProbe::null();
                overlay_build::handle_status_command_with_flags(
                    &handle,
                    shell::PermissionMode::Default,
                    shell::WorkspaceTrust::Trusted,
                    status,
                    FollowUpBehavior::Queue,
                    &mut output,
                );
                let line = if expected {
                    "prompt cache  on"
                } else {
                    "prompt cache  off"
                };
                assert!(
                    output.systems.iter().any(|value| value == line),
                    "{:?}",
                    output.systems
                );
            };
            assert_status(&status, false);
            let active = after.route;
            assert_eq!(active.endpoint.base_url, "https://api.x.ai/v1");
            assert!(!active.endpoint.prompt_cache.enabled);
            assert!(
                !memory
                    .configuration_for_call(false)
                    .chosen
                    .endpoint
                    .prompt_cache
                    .enabled
            );
            // Deleting the file leaves only the running model in the picker.
            // Selecting it again must preserve the bound endpoint and its gate.
            std::fs::remove_file(&path).unwrap();
            for model in [None, Some("startup".to_owned())] {
                handle_model_command(
                    &handle,
                    model,
                    &PromptQueueView::default(),
                    &None,
                    &None,
                    &None,
                    &None,
                    Some(&path),
                    &mut catalog,
                    &mut memory,
                    &mut status,
                    &mut view,
                )
                .await;
            }
            let rebound = handle.config_snapshot().await.unwrap();
            assert_eq!(rebound.route.endpoint, active.endpoint);
            assert_eq!(rebound.routes.len(), 1);
            assert_eq!(
                rebound.routes[0].endpoint.prompt_cache,
                active.endpoint.prompt_cache
            );
            let history = chat::ChatStateHandle::spawn(dir.path().join("old.jsonl"), "sys".into())
                .await
                .unwrap();
            let old = history.path();
            history.shutdown_history().await.unwrap();
            drop(history);
            let mut resumed = factory(session_ops::SessionOpenTarget {
                resume_path: Some(old),
                ..Default::default()
            })
            .await
            .unwrap();
            let resumed = resumed.guard.take().unwrap();
            let fallback = resumed.config_snapshot().await.unwrap().route;
            assert_eq!(fallback.endpoint.base_url, active.endpoint.base_url);
            assert!(!fallback.endpoint.prompt_cache.enabled);
            std::fs::write(&path, "prompt_cache=true\nauth='none'\nmodel='replacement'\nbase_url='https://replacement.example/v1'").unwrap();
            handle_model_command(
                &handle,
                None,
                &PromptQueueView::default(),
                &None,
                &None,
                &None,
                &None,
                Some(&path),
                &mut catalog,
                &mut memory,
                &mut status,
                &mut view,
            )
            .await;
            let after = handle.config_snapshot().await.unwrap();
            assert_eq!(after.revision, revision);
            assert_eq!(after.route.endpoint.prompt_cache.enabled, local);
            assert_status(&status, local);
            assert!(
                after
                    .routes
                    .iter()
                    .find(|r| r.model_id == "replacement")
                    .unwrap()
                    .endpoint
                    .prompt_cache
                    .enabled
            );
            assert_eq!(
                memory
                    .configuration_for_call(true)
                    .startup
                    .endpoint
                    .prompt_cache
                    .enabled,
                local
            );
            assert!(handle.retire().await.unwrap().is_clean());
            assert!(resumed.retire().await.unwrap().is_clean());
        }
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reloaded_catalog_reaches_new_and_resumed_sessions() {
        use protocol::{ConversationItem, RouteItem, ThinkingLevel};
        use shell::sampler_config_from_route;
        use std::sync::{Arc, Mutex};

        let mut startup = windowed_route("startup-model", 100_000, 1000);
        startup.route_name = "startup".into();
        startup.reasoning = true;
        startup.startup_thinking = None;
        startup
            .thinking_map
            .insert(ThinkingLevel::Medium, "med".into());
        startup
            .thinking_map
            .insert(ThinkingLevel::High, "high".into());
        startup.endpoint.base_url = "https://startup.example/v1".into();
        startup.endpoint.auth_scheme = AuthScheme::None;
        startup.endpoint.api_key = None;
        let mut beta = startup.clone();
        beta.route_name = "beta".into();
        beta.model_id = "beta-model".into();
        beta.endpoint.model = "beta-model".into();
        beta.endpoint.base_url = "https://beta.example/v1".into();
        beta.endpoint.context_window = 200_000;

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_path_buf();
        let live = Arc::new(Mutex::new(startup.clone()));
        let sampler = sampler_config_from_route(&startup, 85).unwrap();
        let mut wiring = shell::SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "startup-model",
        ))
        .with_route_catalog(vec![startup.clone()], ThinkingLevel::Medium)
        .with_route_slots(startup.clone(), live.clone())
        .with_active_route(startup.clone())
        .with_persisted_routes(true);
        let memory = RouteMemory::install(&mut wiring, &sampler);
        let (permission, _asks) = InteractivePermission::pair();
        let factory = host_session_factory(
            cwd.clone(),
            memory.clone(),
            permission,
            None,
            wiring,
            Arc::new(AtomicU8::new(85)),
            Vec::new(),
        );
        memory.set_routes(vec![startup.clone(), beta.clone()], ThinkingLevel::High);

        let mut created = factory(session_ops::SessionOpenTarget::default())
            .await
            .expect("new session");
        let thinking = created.items.iter().find_map(|item| match item {
            ConversationItem::Route(route) => route.thinking,
            _ => None,
        });
        assert_eq!(thinking, Some(ThinkingLevel::High));
        let handle = created.guard.take().expect("handle");
        handle
            .set_route("beta".into(), "beta-model".into())
            .await
            .expect("new session can select the reloaded provider");
        {
            let slot = live.lock().expect("live");
            assert_eq!(slot.route_name, "beta");
            assert_eq!(slot.model_id, "beta-model");
            assert_eq!(slot.endpoint.base_url, "https://beta.example/v1");
        }
        assert!(handle.retire().await.unwrap().is_clean());

        *live.lock().expect("live") = startup.clone();
        let recorded = chat::ChatStateHandle::spawn(dir.path().join("resumed.jsonl"), "sys".into())
            .await
            .unwrap();
        recorded
            .append_route(RouteItem {
                provider: "beta".into(),
                model: "beta-model".into(),
                thinking: Some(ThinkingLevel::High),
            })
            .await
            .unwrap();
        let resumed_path = recorded.path();
        recorded.shutdown_history().await.unwrap();
        drop(recorded);
        let mut resumed = factory(session_ops::SessionOpenTarget {
            resume_path: Some(resumed_path),
            ..Default::default()
        })
        .await
        .expect("resume session");
        {
            let slot = live.lock().expect("live");
            assert_eq!(slot.route_name, "beta");
            assert_eq!(slot.model_id, "beta-model");
            assert_eq!(slot.endpoint.base_url, "https://beta.example/v1");
        }
        let handle = resumed.guard.take().expect("handle");
        assert!(handle.retire().await.unwrap().is_clean());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn effort_during_rewind_saves_the_applied_model() {
        use protocol::{ConversationResponse, RouteItem};
        use sampler::{scripted_handle, SamplingEvent, ScriptedResponse};
        use shell::{sampler_config_from_route, FollowUpRoute, TurnOutcome};
        use std::sync::Mutex;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = r#"
provider = "alpha"
model = "a"
[[providers]]
id = "alpha"
base_url = "https://alpha.example/v1"
auth = "none"
model_discovery = false
[[providers.models]]
id = "a"
reasoning = true
thinking_level = "low"
thinking_level_map = { low = "low", high = "high" }
[[providers]]
id = "beta"
base_url = "https://beta.example/v1"
auth = "none"
model_discovery = false
[[providers.models]]
id = "b"
reasoning = true
thinking_level = "low"
thinking_level_map = { low = "low", high = "high" }
"#;
        std::fs::write(&path, original).unwrap();
        let mut catalog = crate::config::load_provider_catalog(Some(original), "a").unwrap();
        let routes = crate::route_snapshots_from_catalog(&catalog);
        let startup = routes[0].clone();
        let beta = routes[1].clone();
        let live = Arc::new(Mutex::new(startup.clone()));
        let sampler_config = sampler_config_from_route(&startup, 85).unwrap();
        let wiring =
            SessionWiring::new(ProviderScope::new(ApiBackend::ChatCompletions, "test", "a"))
                .with_route_catalog(routes, ThinkingLevel::Medium)
                .with_route_slots(startup.clone(), live.clone())
                .with_active_route(startup);
        let mut memory = RouteMemory::from_wiring(&wiring, &sampler_config);
        let chat = chat::ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
            .await
            .unwrap();
        chat.append_route(RouteItem {
            provider: "alpha".into(),
            model: "a".into(),
            thinking: Some(ThinkingLevel::Low),
        })
        .await
        .unwrap();
        let (scripted, _) = scripted_handle(vec![ScriptedResponse::Events(vec![
            SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("ok", vec![]),
            },
        ])]);
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            scripted,
            chat,
            Arc::new(AtomicPermission::deny_by_default()),
            wiring,
        );
        let (prompt_tx, prompt_rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "first".into(),
            text: "before switch".into(),
            image_spans: vec![],
            route: FollowUpRoute::Queue,
            respond_to: prompt_tx,
        });
        let outcome = timeout(Duration::from_secs(5), prompt_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(outcome, TurnOutcome::Completed { .. }));
        handle.set_route("beta".into(), "b".into()).await.unwrap();
        let mut status = sample_status("b");
        status.route_name = "beta".into();
        status.model_id = "b".into();
        status.reasoning = true;
        status.thinking = Some(ThinkingLevel::Low);
        status.thinking_map = beta.thinking_map;
        let (rewind_tx, rewind_rx) = oneshot::channel();
        handle.send(SessionCommand::Rewind {
            target: None,
            respond_to: rewind_tx,
        });
        let mut view = ModelProbe::hosted();
        assert!(timeout(
            Duration::from_secs(5),
            super::overlay_build::handle_effort_command(
                &handle,
                Some("high".into()),
                &mut status,
                &mut catalog,
                &mut memory,
                Some(&path),
                &mut view,
            ),
        )
        .await
        .unwrap());
        assert_eq!(rewind_rx.await.unwrap().message, "rewound");
        assert!(view.toasts.is_empty(), "{:?}", view.toasts);
        assert_eq!(live.lock().unwrap().route_name, "alpha");
        assert_eq!(
            live.lock().unwrap().startup_thinking,
            Some(ThinkingLevel::High)
        );
        let after = std::fs::read_to_string(&path).unwrap();
        let saved = crate::config::load_provider_catalog(Some(&after), "a").unwrap();
        let levels = |catalog: &ProviderCatalog| {
            catalog
                .providers
                .iter()
                .map(|p| (p.route_name.clone(), p.models[0].startup_thinking))
                .collect::<Vec<_>>()
        };
        let expected = vec![
            ("alpha".into(), Some(ThinkingLevel::High)),
            ("beta".into(), Some(ThinkingLevel::Low)),
        ];
        assert_eq!(levels(&saved), expected);
        assert_eq!(levels(&catalog), expected);
        let doc: toml::Value = toml::from_str(&after).unwrap();
        assert_eq!(doc["provider"].as_str(), Some("alpha"));
        assert_eq!(doc["model"].as_str(), Some("a"));
        handle.set_route("beta".into(), "b".into()).await.unwrap();
        handle.set_route("alpha".into(), "a".into()).await.unwrap();
        assert_eq!(
            live.lock().unwrap().startup_thinking,
            Some(ThinkingLevel::High)
        );
        assert!(handle.retire().await.unwrap().is_clean());
    }

    #[tokio::test]
    async fn null_view_model_lists_catalog() {
        let home = tempfile::tempdir().unwrap();
        let path = write_home_config(
            home.path(),
            r#"
api_key = "test-key"
[[models]]
id = "gpt-5"
[[models]]
id = "gpt-5-mini"
"#,
        );
        let (handle, cmd_rx) = dummy_session_handle();
        tokio::spawn(async move {
            let mut cmd_rx = cmd_rx;
            while let Some(cmd) = cmd_rx.recv().await {
                if let SessionCommand::ReplaceRoutes { respond_to, .. } = cmd {
                    let _ = respond_to.send(Ok(()));
                }
            }
        });
        let mut catalog = fallback_catalog("gpt-5");
        let mut status = sample_status("gpt-5");
        let mut memory = bare_route_memory();
        let mut view = ModelProbe::null();
        let queue = PromptQueueView::default();
        handle_model_command(
            &handle,
            None,
            &queue,
            &None,
            &None,
            &None,
            &None,
            Some(path.as_path()),
            &mut catalog,
            &mut memory,
            &mut status,
            &mut view,
        )
        .await;
        let name_at = view
            .systems
            .iter()
            .position(|line| line.contains("Model Name:"))
            .expect("model name follows the list");
        assert!(name_at >= 2, "{:?}", view.systems);
        assert_eq!(view.systems[name_at - 1], "");
        assert!(
            view.systems[..name_at]
                .iter()
                .any(|line| line.contains("› gpt-5")),
            "{:?}",
            view.systems
        );
        assert!(
            view.systems[..name_at]
                .iter()
                .any(|line| line.contains("gpt-5-mini")),
            "{:?}",
            view.systems
        );
        assert!(view.toasts.is_empty(), "{:?}", view.toasts);
    }

    #[test]
    fn rename_overlay_prefills_picker_title_or_first_user() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"schema_version":2}"#,
                "\n",
                r#"{"type":"system","content":"sys"}"#,
                "\n",
                r#"{"type":"user","content":"hello"}"#,
                "\n",
                r#"{"type":"session_meta","title":"Renamed","manual":true}"#,
                "\n",
            ),
        )
        .unwrap();
        let overlay = rename_overlay_from(&path, &[]);
        assert_eq!(overlay, "Renamed");

        let missing = dir.path().join("missing.jsonl");
        let overlay =
            rename_overlay_from(&missing, &[ConversationItem::user("first user in memory")]);
        assert_eq!(overlay, "first user in memory");

        let env = ConversationItem::user(format!(
            "{}\n<cwd>/repo</cwd>\n{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
        ));
        let overlay = rename_overlay_from(
            &missing,
            &[
                ConversationItem::system("sys"),
                env,
                ConversationItem::user("real prompt"),
            ],
        );
        assert_eq!(overlay, "real prompt");
    }

    #[test]
    fn copy_overlay_from_items_skips_empty_and_newest_first() {
        assert!(copy_overlay_from_items(&[]).is_none());
        let items = copy_overlay_from_items(&[
            ConversationItem::user("prompt"),
            ConversationItem::assistant("older reply", vec![]),
            ConversationItem::assistant("", vec![]),
            ConversationItem::assistant("newest reply", vec![]),
        ])
        .expect("two copyable assistants");
        assert_eq!(
            items,
            vec!["newest reply".to_string(), "older reply".to_string()]
        );
    }

    #[test]
    fn permission_toggle_toasts_in_tui_and_dumps_without_auto_approve() {
        let mut hosted = ModelProbe::hosted();
        super::overlay_build::ephemeral_info(
            &mut hosted,
            crate::tui::permission_toggle_notice(true, true),
            crate::tui::permission_toggle_kind(true, true),
        );
        super::overlay_build::ephemeral_info(
            &mut hosted,
            crate::tui::permission_toggle_notice(true, false),
            crate::tui::permission_toggle_kind(true, false),
        );
        super::overlay_build::ephemeral_info(
            &mut hosted,
            crate::tui::permission_toggle_notice(false, true),
            crate::tui::permission_toggle_kind(false, true),
        );
        super::overlay_build::ephemeral_info(
            &mut hosted,
            crate::tui::permission_toggle_notice(false, false),
            crate::tui::permission_toggle_kind(false, false),
        );
        assert_eq!(
            hosted.toasts,
            vec![
                "\u{26A0} Always-approve ON: all tool actions auto-run".to_string(),
                "\u{2713} Always-approve: off".to_string(),
                "\u{26A0} Accept-edits ON: file edits auto-run".to_string(),
                "\u{2713} Accept-edits: off".to_string(),
            ]
        );
        assert!(
            hosted.systems.is_empty(),
            "TUI mode switches must not dump into scrollback: {:?}",
            hosted.systems
        );
        assert!(
            hosted
                .toasts
                .iter()
                .all(|text| !text.contains("auto-approve")),
            "{:?}",
            hosted.toasts
        );

        let mut dump = ModelProbe::null();
        super::overlay_build::ephemeral_info(
            &mut dump,
            crate::tui::permission_toggle_notice(true, true),
            crate::tui::permission_toggle_kind(true, true),
        );
        super::overlay_build::ephemeral_info(
            &mut dump,
            crate::tui::permission_toggle_notice(false, false),
            crate::tui::permission_toggle_kind(false, false),
        );
        assert_eq!(
            dump.systems,
            vec![
                "\u{26A0} Always-approve ON: all tool actions auto-run".to_string(),
                "\u{2713} Accept-edits: off".to_string(),
            ]
        );
        assert!(dump.toasts.is_empty(), "{:?}", dump.toasts);
        assert!(
            dump.systems
                .iter()
                .all(|text| !text.contains("auto-approve")),
            "{:?}",
            dump.systems
        );
    }

    #[tokio::test]
    async fn status_overlay_cold_resume_header_uses_live_context_window() {
        let (handle, mut cmd_rx) = dummy_session_handle();
        let (event_tx, events) = session_event_channel();
        drop(event_tx);
        let (permission, asks_rx) = InteractivePermission::pair();
        let (input_tx, input_rx) = input_event_channel();
        drop(input_tx);
        let mut sampler = unused_sampler_config();
        sampler.context_window = 11_000;
        let memory = bare_route_memory();
        let resumed_route = {
            let mut live = memory
                .live
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            live.model_id = "resumed-model".into();
            live.route_name = "remote".into();
            live.endpoint.context_window = 77_000;
            live.endpoint.context_window_overridden = true;
            live.clone()
        };
        tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                if let SessionCommand::ReadConfig { respond_to } = cmd {
                    let _ = respond_to.send(shell::CommittedConfig {
                        revision: 0,
                        active_turn: None,
                        route: resumed_route.clone(),
                        routes: vec![resumed_route.clone()],
                        effort: None,
                        effort_auto: false,
                        mode: shell::PermissionMode::Default,
                        context_window: 77_000,
                        context_window_known: true,
                        max_output: resumed_route.endpoint.max_completion_tokens,
                        compact_threshold: 85,
                        unavailable_providers: Default::default(),
                    });
                }
            }
        });
        let mut view = ModelProbe::hosted();
        let code = run_session_loop_with_max_turns(
            handle,
            events,
            permission,
            asks_rx,
            Some(input_rx),
            None,
            None,
            sampler,
            None,
            counting_hanging_factory(Arc::new(AtomicUsize::new(0))),
            None,
            FollowUpBehavior::Queue,
            None,
            None,
            Arc::new(AtomicU8::new(85)),
            ThemePreference::Oscura,
            RunEditCards::Expanded,
            ShowTimestamps::On,
            memory,
            None,
            None,
            WorktreeConfig::default(),
            Vec::new(),
            &mut view,
        )
        .await;
        assert_eq!(code, 1, "closed event channel ends the loop");
        assert_eq!(
            view.context_window,
            Some(77_000),
            "header denominator must follow the resumed live window, not startup 11_000"
        );
    }

    #[test]
    fn pc_observe_overlay_formats_configuration_and_always_approve() {
        let overlay = status_overlay_from(
            "gpt-5",
            "high",
            "text, image",
            8192,
            true,
            false,
            false,
            "sess-uuid",
            Path::new("/tmp/work"),
            None,
            "not a url https://user:secret@api.example.com/v1",
            FollowUpBehavior::Queue,
            "main (fallback)",
            true,
        );
        assert_eq!(
            overlay.last().unwrap(),
            &(crate::ui::StatusKey::PromptCache, "on".into())
        );
        assert_eq!(overlay[4].1, "always-approve");
        assert_eq!(overlay[5], (crate::ui::StatusKey::FollowUp, "queue".into()));
        assert_eq!(overlay[6].1, "sess-uuid");
        assert_eq!(overlay[7].1, "/tmp/work");
        assert_eq!(overlay[8].1, "not a url https://api.example.com/v1");
        assert_eq!(
            overlay[9],
            (crate::ui::StatusKey::SmallModel, "main (fallback)".into())
        );
        let blob = overlay
            .iter()
            .map(|(_, value)| value.as_str())
            .collect::<String>();
        assert!(!blob.contains("secret"), "{blob}");

        let defaulted = status_overlay_from(
            "gpt-5",
            "unsupported",
            "text",
            4096,
            false,
            false,
            false,
            "sess-uuid",
            Path::new("/Users/me/work"),
            Some(Path::new("/Users/me")),
            "https://user:secret@api.example.com/v1",
            FollowUpBehavior::Steer,
            "ollama/qwen3:8b",
            false,
        );
        assert_eq!(
            defaulted
                .iter()
                .map(|(label, _)| label.as_str())
                .collect::<Vec<_>>(),
            [
                "model",
                "thinking",
                "input",
                "max output",
                "permission",
                "follow-up",
                "session",
                "cwd",
                "endpoint",
                "small model",
                "prompt cache",
            ]
        );
        assert_eq!(defaulted[4].1, "default");
        assert_eq!(defaulted[5].1, "steer");
        assert_eq!(
            defaulted
                .iter()
                .find(|(key, _)| *key == crate::ui::StatusKey::PromptCache)
                .map(|(_, value)| value.as_str()),
            Some("off")
        );
        assert_eq!(
            defaulted
                .iter()
                .find(|(key, _)| *key == crate::ui::StatusKey::Cwd)
                .map(|(_, value)| value.as_str()),
            Some("~/work")
        );
        assert_eq!(
            defaulted
                .iter()
                .find(|(key, _)| *key == crate::ui::StatusKey::Endpoint)
                .map(|(_, value)| value.as_str()),
            Some("api.example.com")
        );
        assert_eq!(
            defaulted
                .iter()
                .find(|(key, _)| *key == crate::ui::StatusKey::SmallModel)
                .map(|(_, value)| value.as_str()),
            Some("ollama/qwen3:8b")
        );
        let blob: String = defaulted
            .iter()
            .flat_map(|(label, value)| [label.as_str(), value.as_str()])
            .collect();
        assert!(!blob.contains("secret"), "{blob}");
        assert!(!blob.contains("user:"), "{blob}");
    }

    #[test]
    fn status_overlay_includes_thinking_input_and_max_output() {
        for cache_enabled in [true, false] {
            let rows = status_overlay_from(
                "openai/gpt-5.1",
                "high",
                "text, image",
                8192,
                false,
                true,
                false,
                "sess",
                Path::new("/tmp/work"),
                None,
                "https://user:secret@api.example.com/v1",
                FollowUpBehavior::Queue,
                "main (fallback)",
                cache_enabled,
            );
            let lines = &rows;
            let names: Vec<_> = lines.iter().map(|(key, _)| key.as_str()).collect();
            assert!(!names.contains(&"tokens"));
            assert!(names.contains(&"prompt cache"));
            assert!(lines
                .iter()
                .all(|(_, value)| !value.contains("compact ") && !value.contains("Cache last")));
            assert!(lines.iter().any(|(key, value)| {
                key.as_str() == "prompt cache" && value == if cache_enabled { "on" } else { "off" }
            }));
            assert_eq!(rows[0].1, "openai/gpt-5.1");
            assert_eq!(rows[1].1, "high");
            assert_eq!(rows[2].1, "text, image");
            assert_eq!(rows[3].1, "8192");
            assert_eq!(rows[4].1, "accept-edits");
            assert_eq!(rows[8].1, "api.example.com");
            assert_eq!(rows[9].1, "main (fallback)");
            let blob: String = rows
                .iter()
                .flat_map(|(label, value)| [label.as_str(), value.as_str()])
                .collect();
            assert!(!blob.contains("secret"), "{blob}");
        }

        let text_only = status_overlay_from(
            "gpt-5",
            "auto (base: high)",
            "text",
            4096,
            false,
            false,
            true,
            "sess",
            Path::new("/tmp"),
            None,
            "https://api.example.com/v1",
            FollowUpBehavior::Steer,
            "ollama/qwen3:8b (unavailable)",
            true,
        );
        assert_eq!(text_only[1].1, "auto (base: high)");
        assert_eq!(text_only[2].1, "text");
        assert_eq!(text_only[3].1, "4096");
        assert_eq!(text_only[4].1, "auto");
        assert_eq!(text_only[5].1, "steer");
        assert_eq!(text_only[9].1, "ollama/qwen3:8b (unavailable)");
    }

    #[test]
    fn reject_compact_message_matches_actor() {
        assert_eq!(
            reject_compact_message(true),
            "compact is already running. Wait for it to finish and try again."
        );
        assert_eq!(
            reject_compact_message(false),
            "a turn or queued prompt is already pending. Wait for it to finish and try again."
        );
    }

    #[test]
    fn session_busy_includes_in_flight_compact() {
        let queue = PromptQueueView::default();
        let idle_compact: Option<oneshot::Receiver<Result<bool, String>>> = None;
        let idle_rewind: Option<crate::session_ui::runtime::RewindOperation> = None;
        assert!(!session_busy(&queue, &idle_compact, &idle_rewind, &None));

        let (_tx, rx) = oneshot::channel();
        assert!(session_busy(&queue, &Some(rx), &idle_rewind, &None));
    }

    #[test]
    fn rewind_picks_skip_environment_context() {
        let env = ConversationItem::user(format!(
            "{}\n<cwd>/repo</cwd>\n{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
        ));
        let items = vec![
            ConversationItem::system("sys"),
            env,
            ConversationItem::indexed_user("first turn", 1),
            ConversationItem::indexed_user("second turn", 2),
        ];
        assert_eq!(
            rewind_picks_from_items(&items),
            vec![
                RewindPick {
                    prompt_index: 1,
                    preview: "first turn".into(),
                },
                RewindPick {
                    prompt_index: 2,
                    preview: "second turn".into(),
                },
            ]
        );
    }

    #[test]
    fn rewind_picks_skip_session_meta() {
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("first turn", 1),
            ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: Some("Fix picker wrap".into()),
                manual: true,
                creation_source: None,
            }),
            ConversationItem::indexed_user("second turn", 2),
        ];
        assert_eq!(
            rewind_picks_from_items(&items),
            vec![
                RewindPick {
                    prompt_index: 1,
                    preview: "first turn".into(),
                },
                RewindPick {
                    prompt_index: 2,
                    preview: "second turn".into(),
                },
            ]
        );
    }

    #[test]
    fn rewind_picks_use_indexed_user_previews_and_skip_unindexed() {
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("ignored"),
            ConversationItem::indexed_user("first turn", 1),
            ConversationItem::indexed_user("  \nlatest turn\nmore", 2),
        ];
        assert_eq!(
            rewind_picks_from_items(&items),
            vec![
                RewindPick {
                    prompt_index: 1,
                    preview: "first turn".into(),
                },
                RewindPick {
                    prompt_index: 2,
                    preview: "latest turn".into(),
                },
            ]
        );
        assert_eq!(rewind_preview(""), "(no preview)");
        assert_eq!(rewind_preview("   \n  "), "(no preview)");
        let long = "x".repeat(80);
        let preview = rewind_preview(&long);
        assert!(preview.ends_with('\u{2026}'));
        assert_eq!(preview.chars().count(), 60);
    }

    #[test]
    fn session_busy_includes_in_flight_rewind() {
        let queue = PromptQueueView::default();
        let idle_compact: Option<oneshot::Receiver<Result<bool, String>>> = None;
        let (_tx, rx) = oneshot::channel::<RewindReport>();
        assert!(session_busy(
            &queue,
            &idle_compact,
            &Some(RewindOperation::Applying(rx)),
            &None
        ));
    }

    fn unused_sampler_config() -> SamplerConfig {
        SamplerConfig {
            base_url: "https://example.invalid/v1".into(),
            api_key: Some("k".into()),
            model: "gpt-5".into(),
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::Bearer,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            context_window: 256_000,
            context_window_overridden: true,
            max_completion_tokens: 8_192,
            max_completion_tokens_overridden: true,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            auto_compact_threshold_percent: 85,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: true,
            accepts_images: true,
            generation: 0,
            provider_scope: derive_provider_scope(
                ApiBackend::ChatCompletions,
                None,
                "gpt-5",
                "https://example.invalid/v1",
            )
            .unwrap(),
        }
    }

    fn write_resume_jsonl(path: &Path) {
        std::fs::write(path, "{\"type\":\"system\",\"content\":\"sys\"}\n").unwrap();
    }

    fn empty_config_wiring(cwd: &Path) -> SessionWiring {
        let cfg = load_config(
            &Cli::try_parse_from(["tandrio"]).unwrap(),
            &EnvSnapshot {
                api_key: Some("test-key".into()),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        let policy = session_policy_from_app_config(&cfg, cwd).unwrap();
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "caller-scope",
            "gpt-5",
        ))
        .with_policy(policy)
    }

    fn assert_empty_config_policy(handle: &SessionHandle) {
        let policy = handle.policy();
        let cwd = handle.cwd();
        assert!(policy.enforce_workspace_boundary);
        assert!(policy.bash_verdict().is_none());
        assert!(policy
            .policy
            .evaluate(&ToolAccess::Bash("echo hi".into()), &cwd)
            .is_none());
        assert!(matches!(
            policy
                .policy
                .evaluate(&ToolAccess::Read(Some(cwd.join(".env"))), &cwd),
            Some(PolicyVerdict::Deny(_))
        ));
    }

    #[tokio::test]
    async fn replace_session_keeps_empty_config_policy() {
        let dir = tempfile::tempdir().unwrap();
        let resume = dir.path().join("session.jsonl");
        write_resume_jsonl(&resume);
        let wiring = empty_config_wiring(dir.path());
        let (permission, mut asks_rx) = InteractivePermission::pair();
        let mut handle = AgentHost::new_session_with_max_turns(
            dir.path().to_path_buf(),
            unused_sampler_config(),
            permission.clone(),
            Some(resume),
            None,
            wiring.clone(),
        )
        .await
        .unwrap();
        let mut events = handle.subscribe().unwrap();
        assert_empty_config_policy(&handle);

        let next_resume = dir.path().join("cleared.jsonl");
        write_resume_jsonl(&next_resume);
        let sampler = unused_sampler_config();
        let route_memory = RouteMemory::from_wiring(&wiring, &sampler);
        let factory = host_session_factory(
            handle.cwd(),
            route_memory,
            permission.clone(),
            None,
            wiring.clone(),
            Arc::new(AtomicU8::new(85)),
            Vec::new(),
        );
        let prepared = factory(session_ops::SessionOpenTarget {
            resume_path: Some(next_resume),
            ..Default::default()
        })
        .await
        .expect("prepare replacement");
        let mut queue = PromptQueueView::default();
        let mut active_ask = None;
        let mut cancel_ack = None;
        let mut compact_rx = None;
        let mut rewind_rx = None;
        let mut mcp_rx = None;
        let mut mcp_cache = handle.mcp_status();
        let mut skills_rx = None;
        let mut skill_toggle_rx = None;
        let mut skills_cache = handle.skills_status();
        let mut reload_rx = None;
        let mut delete_rx = None;
        let mut route_receipt = None;
        let mut route_input_queue = std::collections::VecDeque::new();
        let mut replaying_route_inputs = false;
        let mut route_input_replay_cancelled = false;
        let mut pending_line = None;
        let mut pending_rewind = None;
        let mut after_cancel = AfterCancel::None;
        let mut view = NullView::default();
        install_prepared_session(
            &mut handle,
            &mut events,
            &mut asks_rx,
            &mut queue,
            &mut active_ask,
            &mut cancel_ack,
            &mut compact_rx,
            &mut rewind_rx,
            &mut mcp_rx,
            &mut mcp_cache,
            &mut skills_rx,
            &mut skill_toggle_rx,
            &mut skills_cache,
            &mut reload_rx,
            &mut delete_rx,
            &mut route_receipt,
            &mut route_input_queue,
            &mut replaying_route_inputs,
            &mut route_input_replay_cancelled,
            &mut pending_line,
            &mut pending_rewind,
            &mut after_cancel,
            &mut view,
            prepared,
            None,
        )
        .await;
        assert_empty_config_policy(&handle);
        assert!(handle.retire().await.unwrap().is_clean());
    }

    #[tokio::test]
    async fn settings_replaced_session_inherits_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let resume = dir.path().join("session.jsonl");
        write_resume_jsonl(&resume);
        let live = Arc::new(AtomicU8::new(85));
        let (permission, mut asks_rx) = InteractivePermission::pair();
        let sampler = unused_sampler_config();
        let wiring = empty_config_wiring(dir.path());
        let route_memory = RouteMemory::from_wiring(&wiring, &sampler);
        let factory = host_session_factory(
            dir.path().to_path_buf(),
            route_memory,
            permission,
            None,
            wiring,
            live.clone(),
            Vec::new(),
        );
        live.store(90, Ordering::SeqCst);
        let prepared = factory(session_ops::SessionOpenTarget {
            resume_path: Some(resume),
            ..Default::default()
        })
        .await
        .expect("prepare replacement");
        // Guard handle is private; install, then read the spawned sampler.
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        drop(cmd_rx);
        let (_event_tx, mut events) = session_event_channel();
        let (_dummy_tx, dummy_rx) = session_event_channel();
        let mut handle = SessionHandle::from_parts(
            cmd_tx,
            dummy_rx,
            "inherit".into(),
            dir.path().to_path_buf(),
            dir.path().join("dummy.jsonl"),
            Arc::new(AtomicPermission::deny_by_default()),
        );
        let mut queue = PromptQueueView::default();
        let mut active_ask = None;
        let mut cancel_ack = None;
        let mut compact_rx = None;
        let mut rewind_rx = None;
        let mut mcp_rx = None;
        let mut mcp_cache = Vec::new();
        let mut skills_rx = None;
        let mut skill_toggle_rx = None;
        let mut skills_cache = Vec::new();
        let mut reload_rx = None;
        let mut delete_rx = None;
        let mut route_receipt = None;
        let mut route_input_queue = std::collections::VecDeque::new();
        let mut replaying_route_inputs = false;
        let mut route_input_replay_cancelled = false;
        let mut pending_line = None;
        let mut pending_rewind = None;
        let mut after_cancel = AfterCancel::None;
        let mut view = NullView::default();
        install_prepared_session(
            &mut handle,
            &mut events,
            &mut asks_rx,
            &mut queue,
            &mut active_ask,
            &mut cancel_ack,
            &mut compact_rx,
            &mut rewind_rx,
            &mut mcp_rx,
            &mut mcp_cache,
            &mut skills_rx,
            &mut skill_toggle_rx,
            &mut skills_cache,
            &mut reload_rx,
            &mut delete_rx,
            &mut route_receipt,
            &mut route_input_queue,
            &mut replaying_route_inputs,
            &mut route_input_replay_cancelled,
            &mut pending_line,
            &mut pending_rewind,
            &mut after_cancel,
            &mut view,
            prepared,
            None,
        )
        .await;
        let percent = handle.auto_compact_threshold_percent().await.unwrap();
        assert_eq!(percent, 90);
        assert!(handle.retire().await.unwrap().is_clean());
    }

    #[tokio::test]
    async fn run_session_ui_with_input_threads_empty_config_wiring_through_clear() {
        let dir = tempfile::tempdir().unwrap();
        let resume = dir.path().join("session.jsonl");
        write_resume_jsonl(&resume);
        let wiring = empty_config_wiring(dir.path());
        let (permission, asks_rx) = InteractivePermission::pair();
        let (input_tx, input_rx) = input_event_channel();
        input_tx.send(InputEvent::Line("/clear".into())).unwrap();
        let ui = tokio::spawn(run_session_ui_with_input(
            dir.path().to_path_buf(),
            unused_sampler_config(),
            permission,
            asks_rx,
            Some(resume),
            None,
            Some(input_rx),
            wiring,
        ));
        let code = exit_ui_after_session_replace(input_tx, ui).await;
        assert_eq!(code, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replacement_preserves_live_permission_mode() {
        use std::sync::Mutex;
        use tokio::sync::Notify;

        struct ReplaceTrackView {
            inner: NullView,
            replace_pending: bool,
            replaces: Arc<AtomicUsize>,
            replaced: Arc<Notify>,
            view_modes: Arc<Mutex<Vec<(bool, bool, bool)>>>,
        }

        impl TerminalEvents for ReplaceTrackView {}

        impl SessionView for ReplaceTrackView {
            fn echo_user(&mut self, text: &str) {
                self.inner.echo_user(text);
            }
            fn begin_turn(&mut self) {
                self.inner.begin_turn();
            }
            fn apply_event(&mut self, event: &SessionEvent) {
                self.inner.apply_event(event);
            }
            fn system(&mut self, text: &str, kind: SystemKind) {
                self.inner.system(text, kind);
            }
            fn set_permission_ask(&mut self, ask: Option<(&str, &str)>) {
                self.inner.set_permission_ask(ask);
            }
            fn set_permission_preview(&mut self, name: &str, preview: &tools::PermissionPreview) {
                self.inner.set_permission_preview(name, preview);
            }
            fn set_permission_card(&mut self, card: Option<&crate::ui::PermissionCardSnapshot>) {
                self.inner.set_permission_card(card);
            }
            fn set_permission_guidance(&mut self, prompt_id: uuid::Uuid, active: bool) {
                self.inner.set_permission_guidance(prompt_id, active);
            }
            fn permission_resolved(&mut self, allowed: bool) {
                self.inner.permission_resolved(allowed);
            }
            fn set_permission_mode(
                &mut self,
                bypass: bool,
                accept_edits: bool,
                auto_approve: bool,
            ) {
                self.view_modes
                    .lock()
                    .unwrap()
                    .push((bypass, accept_edits, auto_approve));
                self.inner
                    .set_permission_mode(bypass, accept_edits, auto_approve);
            }
            fn bind_permission_session(
                &mut self,
                session_id: &str,
                workspace: Option<&protocol::WorkspaceIdentity>,
            ) {
                self.inner.bind_permission_session(session_id, workspace);
            }
            fn permission_view_session_id(&self) -> Option<String> {
                self.inner.permission_view_session_id()
            }
            fn set_cancelling(&mut self) {
                self.inner.set_cancelling();
            }
            fn clear_cancelling(&mut self) {
                self.inner.clear_cancelling();
            }
            fn set_queue(&mut self, queue: &PromptQueueView) {
                self.inner.set_queue(queue);
            }
            fn set_model(&mut self, model: &str) {
                self.inner.set_model(model);
            }
            fn set_header(&mut self, branch: Option<&str>, cwd: &Path) {
                self.inner.set_header(branch, cwd);
            }
            fn set_context_window(&mut self, window: Option<u64>) {
                self.inner.set_context_window(window);
            }
            fn replace_items(&mut self, items: &[ConversationItem]) {
                self.inner.replace_items(items);
            }
            fn reset_usage(&mut self) {
                self.inner.reset_usage();
            }
            fn tick(&mut self, now: Instant) {
                self.inner.tick(now);
            }
            fn input_is_empty(&self) -> bool {
                self.inner.input_is_empty()
            }
            fn clear_input(&mut self) {
                self.inner.clear_input();
            }
            fn set_input(&mut self, text: &str) {
                self.inner.set_input(text);
            }
            fn set_ui_operation(&mut self, operation: Option<UiOperation>) {
                self.inner.set_ui_operation(operation);
            }
            fn set_session_replace_pending(&mut self, pending: bool) {
                if self.replace_pending && !pending {
                    self.replaces.fetch_add(1, Ordering::SeqCst);
                    self.replaced.notify_waiters();
                }
                self.replace_pending = pending;
                self.inner.set_session_replace_pending(pending);
            }
            fn toast(&mut self, text: &str, duration: Duration, kind: ToastKind) {
                self.inner.toast(text, duration, kind);
            }
            fn overlay(&mut self, cmd: crate::ui::OverlayCommand) -> crate::ui::OverlayAck {
                self.inner.overlay(cmd)
            }
        }

        async fn run_case(
            cli_args: &[&str],
            sidecar_mode: &str,
            toggle_cmd: &str,
            expect_initial: (bool, bool, bool),
            expect_replaced: (bool, bool, bool),
        ) {
            let dir = tempfile::tempdir().unwrap();
            let cwd = std::fs::canonicalize(dir.path()).unwrap();
            let layout = chat::SessionStorageLayout {
                root: cwd.join("sessions"),
            };
            let ws =
                protocol::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
            let (_, resume_target) = chat::create_session(&layout, &ws).unwrap();
            let resume_chat = chat::ChatStateHandle::spawn(resume_target.clone(), "sys".into())
                .await
                .unwrap();
            resume_chat
                .push_user_message("prior-msg".into())
                .await
                .unwrap();
            resume_chat.shutdown_history().await.unwrap();
            std::fs::write(
                resume_target.with_extension("config.json"),
                serde_json::json!({
                    "mode": sidecar_mode,
                    "compact_threshold": 85,
                    "effort_auto": false
                })
                .to_string(),
            )
            .unwrap();

            let cli = Cli::try_parse_from(cli_args).unwrap();
            let startup_mode = crate::permission_mode_from_cli(&cli);
            let sampler = unused_sampler_config();
            let mut wiring = empty_config_wiring(&cwd)
                .with_storage(layout)
                .with_permission_mode(startup_mode)
                .with_restore_persisted_permission_mode(false);
            let route_memory = RouteMemory::install(&mut wiring, &sampler);
            let (permission, asks_rx) = InteractivePermission::pair();
            let handle = AgentHost::new_session_with_max_turns(
                cwd.clone(),
                sampler.clone(),
                permission.scoped_for_session(),
                None,
                None,
                wiring.clone(),
            )
            .await
            .unwrap();
            let initial_perm = handle.permission();
            assert_eq!(
                (
                    initial_perm.bypass(),
                    initial_perm.accept_edits(),
                    initial_perm.auto_approve(),
                ),
                expect_initial,
                "initial handle permission mismatch for {cli_args:?}"
            );
            handle
                .push_item(ConversationItem::user("seed-for-new"))
                .await
                .unwrap();

            let events = handle.subscribe().unwrap();
            let inner_factory = host_session_factory(
                cwd,
                route_memory,
                permission.clone(),
                None,
                wiring.clone(),
                Arc::new(AtomicU8::new(sampler.auto_compact_threshold_percent)),
                Vec::new(),
            );
            let created_handles = Arc::new(Mutex::new(Vec::new()));
            let created_log = Arc::clone(&created_handles);
            let spy_factory: SessionFactory = Arc::new(move |target| {
                let inner = Arc::clone(&inner_factory);
                let created_log = Arc::clone(&created_log);
                Box::pin(async move {
                    let resume_path = target.resume_path.clone();
                    let prepared = inner(target).await?;
                    let created = prepared.guard.handle_ref().expect("created handle");
                    let perm = created.permission();
                    created_log.lock().unwrap().push((
                        resume_path.clone(),
                        perm.bypass(),
                        perm.accept_edits(),
                        perm.auto_approve(),
                    ));
                    if resume_path.is_none() {
                        created
                            .push_item(ConversationItem::user("seed-for-clear"))
                            .await?;
                    }
                    Ok(prepared)
                })
            });

            let replaces = Arc::new(AtomicUsize::new(0));
            let replaced = Arc::new(Notify::new());
            let view_modes = Arc::new(Mutex::new(Vec::new()));
            let (input_tx, input_rx) = input_event_channel();
            let mut view = ReplaceTrackView {
                inner: NullView::default(),
                replace_pending: false,
                replaces: Arc::clone(&replaces),
                replaced: Arc::clone(&replaced),
                view_modes: Arc::clone(&view_modes),
            };
            let ui = tokio::spawn(async move {
                run_session_loop_with_factory(
                    handle,
                    events,
                    permission,
                    asks_rx,
                    input_rx,
                    None,
                    None,
                    sampler,
                    wiring,
                    spy_factory,
                    &mut view,
                )
                .await
            });

            let wait_replace = |target_count: usize| {
                let replaces = Arc::clone(&replaces);
                let replaced = Arc::clone(&replaced);
                async move {
                    timeout(Duration::from_secs(10), async move {
                        while replaces.load(Ordering::SeqCst) < target_count {
                            replaced.notified().await;
                        }
                    })
                    .await
                    .expect("replacement completed");
                }
            };

            input_tx
                .send(InputEvent::Line(toggle_cmd.to_string()))
                .unwrap();
            input_tx.send(InputEvent::Line("/new".into())).unwrap();
            wait_replace(1).await;

            input_tx.send(InputEvent::Line("/clear".into())).unwrap();
            wait_replace(2).await;

            input_tx
                .send(InputEvent::ResumeSession(resume_target.clone()))
                .unwrap();
            wait_replace(3).await;

            input_tx.send(InputEvent::Line("/exit".into())).unwrap();
            let code = timeout(Duration::from_secs(10), ui)
                .await
                .expect("ui exit")
                .expect("ui join");
            assert_eq!(code, 0);

            let recorded = created_handles.lock().unwrap();
            assert_eq!(recorded.len(), 3, "expected /new, /clear, and resume");
            assert!(recorded[0].0.is_none(), "/new should have no resume_path");
            assert!(recorded[1].0.is_none(), "/clear should have no resume_path");
            assert_eq!(
                recorded[2].0.as_ref(),
                Some(&resume_target),
                "third replacement should be resume target"
            );
            for (idx, (_, bypass, accept_edits, auto_approve)) in recorded.iter().enumerate() {
                assert_eq!(
                    (*bypass, *accept_edits, *auto_approve),
                    expect_replaced,
                    "created handle #{idx} permission mismatch for {cli_args:?} after {toggle_cmd}"
                );
            }
            assert_eq!(
                view_modes.lock().unwrap().last().copied(),
                Some(expect_replaced)
            );
        }

        // 1. Start with --bypass, switch to default via /permissions, replace via /new, /clear, and resume.
        run_case(
            &["tandrio", "--bypass"],
            "Bypass",
            "/permissions default",
            (true, false, false),
            (false, false, false),
        )
        .await;

        // 2. Start with normal mode, enable accept-edits at runtime, replace via /new, /clear, and resume.
        run_case(
            &["tandrio"],
            "Default",
            "/permissions accept-edits",
            (false, false, false),
            (false, true, false),
        )
        .await;
    }

    #[tokio::test]
    async fn rollback_startup_worktree_skips_when_already_removed() {
        let temp = tempfile::tempdir().unwrap();
        let non_git_source = temp.path().join("not-a-repo");
        std::fs::create_dir_all(&non_git_source).unwrap();
        let missing_wt = temp.path().join("already-cleaned-wt");
        assert!(!missing_wt.exists());

        rollback_startup_worktree(Some((non_git_source, missing_wt)))
            .await
            .expect("already-removed worktree should skip remove_worktree");
    }

    #[tokio::test]
    async fn rollback_startup_worktree_removes_existing_worktree() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .env("GIT_TERMINAL_PROMPT", "0")
                .current_dir(&repo)
                .args(args)
                .output()
                .expect("git should run")
        };
        assert!(git(&["init"]).status.success());
        assert!(git(&["config", "user.name", "Test User"]).status.success());
        assert!(git(&["config", "user.email", "test@example.com"])
            .status
            .success());
        std::fs::write(repo.join("README.md"), "hi\n").unwrap();
        assert!(git(&["add", "README.md"]).status.success());
        assert!(git(&["commit", "-m", "init"]).status.success());

        let base = temp.path().join("worktrees");
        let wt = crate::worktree::create_detached_worktree_with_options(&base, &repo, false)
            .expect("create worktree");
        assert!(wt.root.exists());

        rollback_startup_worktree(Some((wt.source_root, wt.root.clone())))
            .await
            .expect("existing worktree should be removed");
        assert!(!wt.root.exists());
    }

    #[tokio::test]
    async fn slash_model_small_persists_updates_runtime_and_refreshes_overlay() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_home_config(
            dir.path(),
            r#"
provider = "b"
model = "main-model"

[[providers]]
id = "a"
api = "chat_completions"
base_url = "https://a.example/v1"
auth = "none"
models = [{ id = "shared" }, { id = "only-a" }]

[[providers]]
id = "b"
api = "chat_completions"
base_url = "https://b.example/v1"
auth = "none"
models = [{ id = "main-model" }, { id = "shared" }]
"#,
        );
        let (handle, mut cmd_rx) = dummy_session_handle();
        let applied = Arc::new(std::sync::Mutex::new(Vec::<SmallModelRoute>::new()));
        let applied_log = Arc::clone(&applied);
        tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                match cmd {
                    SessionCommand::ReplaceRoutes { respond_to, .. } => {
                        let _ = respond_to.send(Ok(()));
                    }
                    SessionCommand::SetSmallModel {
                        small_model,
                        respond_to,
                    } => {
                        applied_log.lock().expect("applied_log").push(small_model);
                        let _ = respond_to.send(Ok(()));
                    }
                    _ => {}
                }
            }
        });

        let mut catalog = crate::config::load_config_from_path(
            &<crate::cli::Cli as clap::Parser>::parse_from(["tandrio"]),
            &crate::config::EnvSnapshot::default(),
            &path,
        )
        .unwrap()
        .catalog;
        let mut status = sample_status("main-model");
        status.route_name = "b".into();
        status.model = "(b) main-model".into();
        let mut memory = bare_route_memory();
        let mut shown_warnings = HashSet::new();
        let queue = PromptQueueView::default();
        let mut view = ModelProbe::hosted();
        let (current, small, entries) = model_overlay_from(
            &catalog,
            &status.route_name,
            &status.model_id,
            &status.small_model,
        );
        view.overlay = Some((current, small, entries));

        // 1. Ambiguous bare token prefers parent provider `b`.
        handle_small_model_command(
            &handle,
            Some(super::overlay_build::ModelTarget::Command("shared".into())),
            &None,
            &queue,
            &None,
            &None,
            &None,
            &None,
            Some(path.as_path()),
            &mut catalog,
            &mut shown_warnings,
            &mut memory,
            &mut status,
            &mut view,
        )
        .await;

        assert_eq!(status.route_name, "b");
        assert_eq!(status.model_id, "main-model");
        assert!(matches!(
            status.small_model,
            SmallModelRoute::Available(ref route)
                if route.route_name == "b" && route.model_id == "shared"
        ));
        assert!(matches!(
            memory.small_model(),
            SmallModelRoute::Available(ref route)
                if route.route_name == "b" && route.model_id == "shared"
        ));
        assert_eq!(
            view.overlay
                .as_ref()
                .and_then(|(_, small, _)| small.as_deref()),
            Some("b/shared")
        );
        assert_eq!(
            view.toasts.last().map(String::as_str),
            Some("small model: b/shared")
        );
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("[small_model]"), "{saved}");
        assert!(saved.contains("provider = \"b\""), "{saved}");
        assert!(saved.contains("model = \"shared\""), "{saved}");

        // 2. Ambiguous bare token without parent match reports candidates without mutating state.
        status.route_name = "other".into();
        handle_small_model_command(
            &handle,
            Some(super::overlay_build::ModelTarget::Command("shared".into())),
            &None,
            &queue,
            &None,
            &None,
            &None,
            &None,
            Some(path.as_path()),
            &mut catalog,
            &mut shown_warnings,
            &mut memory,
            &mut status,
            &mut view,
        )
        .await;
        assert!(
            view.toasts
                .last()
                .is_some_and(|t| t.contains("ambiguous model: shared (a/shared, b/shared)")),
            "{:?}",
            view.toasts
        );
        assert!(matches!(
            status.small_model,
            SmallModelRoute::Available(ref route)
                if route.route_name == "b" && route.model_id == "shared"
        ));

        // 3. Clearing via `none` removes [small_model] and updates runtime + overlay.
        handle_small_model_command(
            &handle,
            None,
            &None,
            &queue,
            &None,
            &None,
            &None,
            &None,
            Some(path.as_path()),
            &mut catalog,
            &mut shown_warnings,
            &mut memory,
            &mut status,
            &mut view,
        )
        .await;
        assert!(matches!(status.small_model, SmallModelRoute::Unconfigured));
        assert!(matches!(
            memory.small_model(),
            SmallModelRoute::Unconfigured
        ));
        assert_eq!(
            view.overlay
                .as_ref()
                .and_then(|(_, small, _)| small.as_deref()),
            None
        );
        assert_eq!(
            view.toasts.last().map(String::as_str),
            Some("small model cleared")
        );
        let cleared = std::fs::read_to_string(&path).unwrap();
        assert!(!cleared.contains("[small_model]"), "{cleared}");
        assert_eq!(applied.lock().expect("applied").len(), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unconfigured_small_model_hints_point_to_slash_model_small() {
        assert_eq!(
            small_model_status_label(&SmallModelRoute::Unconfigured),
            "main (fallback) · /model --small <model>"
        );

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let mut catalog = provider_catalog(vec![bare_model("gpt-5", "GPT-5", None, None)]);
        catalog.providers[0].models[0].reasoning = true;
        catalog.providers[0].models[0]
            .thinking_map
            .insert(protocol::ThinkingLevel::Medium, "medium".into());
        let route = crate::route_snapshot_for_model(
            &catalog,
            &catalog.providers[0],
            &catalog.providers[0].models[0],
        );
        let sampler = shell::sampler_config_from_route(&route, 85).unwrap();
        let mut wiring = SessionWiring::new(protocol::ProviderScope::new(
            protocol::ApiBackend::ChatCompletions,
            "default",
            "gpt-5",
        ))
        .with_storage(chat::SessionStorageLayout {
            root: dir.path().join("storage"),
        })
        .with_sampler_override(sampler::scripted_handle(vec![]).0);
        {
            let routing = wiring.routing_mut();
            routing.routes = vec![route.clone()];
            routing.active_route = Some(route.clone());
            routing.startup_route = Some(route);
        }
        let mut memory = RouteMemory::from_wiring(&wiring, &sampler);
        let handle = AgentHost::new_session(
            ws,
            sampler,
            Arc::new(AtomicPermission::deny_by_default()),
            None,
            wiring,
        )
        .await
        .unwrap();

        let mut status = sample_status("gpt-5");
        status.reasoning = true;
        status
            .thinking_map
            .insert(protocol::ThinkingLevel::Medium, "medium".into());
        let mut view = ModelProbe::hosted();

        assert!(
            handle_effort_command(
                &handle,
                Some("auto".into()),
                &mut status,
                &mut catalog,
                &mut memory,
                None,
                &mut view,
            )
            .await
        );
        assert!(
            view.toasts
                .iter()
                .any(|t| t.contains("/model --small <model>")),
            "{:?}",
            view.toasts
        );

        view.toasts.clear();
        handle_rename_command(&handle, None, true, &status.small_model, &mut view).await;
        assert!(
            view.toasts
                .iter()
                .any(|t| t.contains("/model --small <model>")),
            "{:?}",
            view.toasts
        );
        let _ = handle.shutdown().await;
    }
}

#[cfg(all(test, unix))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "mutates process-wide header command cache; run in dedicated process"]
async fn headers_reload_invalidates_committed_changes_only() {
    use std::os::unix::fs::PermissionsExt;

    use acp::CredentialSource;
    use clap::Parser;
    use protocol::{ApiBackend, ProviderScope};
    use sampler::{resolve_request_headers, scripted_handle, HeaderValues, ScriptedResponse};
    use shell::sampler_config_from_route;
    use tokio::time::timeout;
    use tools::AtomicPermission;

    use crate::acp_auth::AppCredentialSource;
    use crate::config::{FollowUpBehavior, RunEditCards, ShowTimestamps, ThemePreference};
    use crate::permission_ui::InteractivePermission;
    use crate::tui::NullView;
    use crate::ui::PromptQueueView;
    use crate::{load_config_from_path, session_wiring_from_app_config, Cli, EnvSnapshot};

    struct PermGuard {
        path: PathBuf,
        mode: u32,
    }
    impl Drop for PermGuard {
        fn drop(&mut self) {
            let _ =
                std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(self.mode));
        }
    }

    fn runs(path: &Path) -> usize {
        std::fs::read_to_string(path)
            .map(|text| text.lines().count())
            .unwrap_or(0)
    }

    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("AGENTS.md"), "initial agents\n").unwrap();

    let user_dir = tmp.path().join("user");
    let skills_dir = user_dir.join("skills");
    std::fs::create_dir_all(skills_dir.join("good-skill")).unwrap();
    std::fs::write(
        skills_dir.join("good-skill/SKILL.md"),
        "---\nname: good-skill\ndescription: Good skill\n---\nBody\n",
    )
    .unwrap();

    let cfg_path = tmp.path().join("config.toml");
    let valid_toml = r#"
provider = "a"
model = "a-model"

[[providers]]
id = "a"
api = "chat_completions"
base_url = "https://a.example/v1"
auth = "none"
model_discovery = false
models = [{ id = "a-model" }]
"#;
    std::fs::write(&cfg_path, valid_toml).unwrap();

    let cli = Cli::try_parse_from(["tandrio"]).unwrap();
    let cfg = load_config_from_path(&cli, &EnvSnapshot::default(), &cfg_path).unwrap();
    let mut wiring = session_wiring_from_app_config(
        &cfg,
        &ws,
        ProviderScope::new(ApiBackend::ChatCompletions, "a", "a-model"),
    )
    .unwrap()
    .with_storage(chat::SessionStorageLayout {
        root: tmp.path().join("storage"),
    })
    .with_skill_roots(Some(user_dir.clone()), None, None)
    .with_sampler_override(scripted_handle(vec![ScriptedResponse::HangUntilCancel]).0);
    let active_route = wiring.routing().active_route.clone().unwrap();
    let sampler = sampler_config_from_route(&active_route, 85).unwrap();
    let route_memory = runtime::RouteMemory::install(&mut wiring, &sampler);
    let (permission, _asks) = InteractivePermission::pair();
    let factory = session_ops::host_session_factory(
        ws.clone(),
        route_memory.clone(),
        permission.clone(),
        None,
        wiring.clone(),
        Arc::new(AtomicU8::new(85)),
        Vec::new(),
    );
    let handle = AgentHost::new_session(
        ws.clone(),
        sampler.clone(),
        Arc::new(AtomicPermission::deny_by_default()),
        None,
        wiring,
    )
    .await
    .unwrap();

    let skills_cache = handle.skills_status();
    let session_dir = handle.session_path().parent().unwrap().to_path_buf();
    let (subagent_submit_tx, subagent_submit_rx) = mpsc::unbounded_channel();
    let (subagent_cancel_tx, subagent_cancel_rx) = mpsc::unbounded_channel();
    let (resume_scan_tx, resume_scan_rx) = mpsc::unbounded_channel();
    let (resume_preview_tx, resume_preview_rx) = mpsc::unbounded_channel();
    let resume_worker = runtime::ResumeScanWorker::new(resume_scan_tx);
    let mut rt = runtime::SessionRuntime {
        handle,
        permission,
        factory,
        config_path: Some(cfg_path.clone()),
        skill_user_dir: Some(user_dir),
        skill_home: None,
        queue: PromptQueueView::default(),
        active_ask: None,
        queued_asks: std::collections::VecDeque::new(),
        active_question: None,
        queued_questions: std::collections::VecDeque::new(),
        guidance_editing_prompt: None,
        cancel_wait: None,
        compact_rx: None,
        rewind_rx: None,
        stale_history: false,
        mcp_rx: None,
        mcp_cache: Vec::new(),
        skills_rx: None,
        skill_toggle_rx: None,
        skills_cache,
        reload_rx: None,
        deferred_worktrees: None,
        worktree_rx: None,
        delete_rx: None,
        route_receipt: None,
        route_input_queue: std::collections::VecDeque::new(),
        route_request_sequence: 0,
        replaying_route_inputs: false,
        route_input_replay_cancelled: false,
        pending_delete: false,
        pending_rewind: None,
        after_cancel: runtime::AfterCancel::None,
        pending_line: None,
        replace_phase: None,
        status: runtime::StatusSnapshot {
            model: "a-model".into(),
            route_name: "a".into(),
            model_id: "a-model".into(),
            reasoning: false,
            thinking: None,
            effort_auto: false,
            thinking_map: std::collections::BTreeMap::new(),
            accepts_images: true,
            max_completion_tokens: sampler.max_completion_tokens,
            used_tokens: None,
            cache_usage: Default::default(),
            prompt_cache_enabled: true,
            context_window: sampler
                .context_window_overridden
                .then_some(sampler.context_window)
                .filter(|&w| w > 0),
            auto_compact_threshold_percent: 85,
            base_url: sampler.base_url.clone(),
            small_model: shell::SmallModelRoute::Unconfigured,
        },
        catalog: cfg.catalog.clone(),
        follow_up: FollowUpBehavior::default(),
        running_key: None,
        echoed: std::collections::HashSet::new(),
        shown_config_warnings: std::collections::HashSet::new(),
        reported_completed_tasks: std::collections::HashSet::new(),
        task_refresh_error: None,
        task_completions: None,
        startup_model: "a-model".into(),
        startup_choices: vec!["a-model".into()],
        startup_catalog_loaded: false,
        images_omitted_noted: false,
        theme: ThemePreference::Oscura,
        run_edit: RunEditCards::Expanded,
        show_timestamps: ShowTimestamps::On,
        worktree_mode: crate::config::WorktreePreference::Ask,
        worktree_clone_deps: true,
        live_auto_compact_threshold: Arc::new(AtomicU8::new(85)),
        route_memory,
        effective_permission: Default::default(),
        in_flight_subagent_cancels: std::collections::HashSet::new(),
        in_flight_subagent_submits: std::collections::HashSet::new(),
        subagent_submit_tx,
        subagent_submit_rx,
        subagent_cancel_tx,
        subagent_cancel_rx,
        resume_scan_generation: 0,
        resume_overlay_active: false,
        resume_scanned_paths: std::collections::BTreeMap::new(),
        resume_scan_rx,
        resume_preview_tx,
        resume_preview_rx,
        resume_worker,
        resume_scan_hooks: None,
    };

    let cmd_dir = tempfile::tempdir().unwrap();
    let ok_count = cmd_dir.path().join("ok.count");
    let fail_count = cmd_dir.path().join("fail.count");
    let ok_raw = vec![(
        "X-Ok".to_string(),
        format!("!sh -c 'echo x >> {} && echo ok-val'", ok_count.display()),
    )];
    let fail_raw = vec![(
        "X-Fail".to_string(),
        format!("!sh -c 'echo x >> {} && exit 1'", fail_count.display()),
    )];

    sampler::invalidate_header_commands();
    let warmed = resolve_request_headers(&ok_raw, HeaderValues::Config).await;
    assert_eq!(
        warmed.pairs,
        vec![("X-Ok".to_string(), "ok-val".to_string())]
    );
    assert_eq!(runs(&ok_count), 1);
    let cached = resolve_request_headers(&ok_raw, HeaderValues::Config).await;
    assert_eq!(cached.pairs, warmed.pairs);
    assert_eq!(runs(&ok_count), 1);

    let failed = resolve_request_headers(&fail_raw, HeaderValues::Config).await;
    assert!(failed.pairs.is_empty());
    assert_eq!(runs(&fail_count), 1);
    let backed_off = resolve_request_headers(&fail_raw, HeaderValues::Config).await;
    assert!(backed_off.pairs.is_empty());
    assert_eq!(runs(&fail_count), 1);

    let mut view = NullView::default();

    // 1. /settings must preserve both command cache and failure backoff.
    assert!(rt
        .handle_line("/settings".into(), &mut view)
        .await
        .is_none());
    assert_eq!(
        resolve_request_headers(&ok_raw, HeaderValues::Config)
            .await
            .pairs,
        warmed.pairs
    );
    assert!(resolve_request_headers(&fail_raw, HeaderValues::Config)
        .await
        .pairs
        .is_empty());
    assert_eq!(runs(&ok_count), 1);
    assert_eq!(runs(&fail_count), 1);

    // 2. ACP provider enumeration must preserve cache and backoff.
    let acp_cli = Cli::try_parse_from(["tandrio", "--acp"]).unwrap();
    let acp_source = AppCredentialSource::new(Some(cfg_path.clone()), acp_cli);
    assert_eq!(acp_source.known_providers().unwrap(), vec!["a"]);
    assert_eq!(
        resolve_request_headers(&ok_raw, HeaderValues::Config)
            .await
            .pairs,
        warmed.pairs
    );
    assert!(resolve_request_headers(&fail_raw, HeaderValues::Config)
        .await
        .pairs
        .is_empty());
    assert_eq!(runs(&ok_count), 1);
    assert_eq!(runs(&fail_count), 1);

    // 3. Invalid catalog on /model must preserve cache and backoff.
    std::fs::write(&cfg_path, "[[[ invalid toml").unwrap();
    assert!(rt.handle_line("/model".into(), &mut view).await.is_none());
    assert_eq!(
        resolve_request_headers(&ok_raw, HeaderValues::Config)
            .await
            .pairs,
        warmed.pairs
    );
    assert!(resolve_request_headers(&fail_raw, HeaderValues::Config)
        .await
        .pairs
        .is_empty());
    assert_eq!(runs(&ok_count), 1);
    assert_eq!(runs(&fail_count), 1);
    std::fs::write(&cfg_path, valid_toml).unwrap();

    // 4. Failed /reload must preserve cache and backoff.
    std::fs::write(ws.join("AGENTS.md"), "failed-agents-v2\n").unwrap();
    {
        let _perm = PermGuard {
            path: session_dir.clone(),
            mode: 0o755,
        };
        std::fs::set_permissions(&session_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        assert!(rt.handle_line("/reload".into(), &mut view).await.is_none());
        let reload_rx = rt.reload_rx.take().expect("/reload rx");
        let outcome = timeout(Duration::from_secs(5), reload_rx)
            .await
            .expect("/reload timeout")
            .expect("reload channel");
        assert!(outcome.is_err(), "expected failed reload: {outcome:?}");
    }
    assert_eq!(
        resolve_request_headers(&ok_raw, HeaderValues::Config)
            .await
            .pairs,
        warmed.pairs
    );
    assert!(resolve_request_headers(&fail_raw, HeaderValues::Config)
        .await
        .pairs
        .is_empty());
    assert_eq!(runs(&ok_count), 1);
    assert_eq!(runs(&fail_count), 1);

    // 5. Partial-failure /reload (AGENTS.md commits, skill read fails) must preserve cache and backoff.
    std::fs::create_dir_all(skills_dir.join("bad-skill")).unwrap();
    let bad_skill = skills_dir.join("bad-skill/SKILL.md");
    std::fs::write(&bad_skill, "---\nname: bad-skill\ndescription: Bad\n---\n").unwrap();
    std::fs::write(ws.join("AGENTS.md"), "partial-agents-v2\n").unwrap();
    {
        let _perm = PermGuard {
            path: bad_skill.clone(),
            mode: 0o644,
        };
        std::fs::set_permissions(&bad_skill, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(rt.handle_line("/reload".into(), &mut view).await.is_none());
        let reload_rx = rt.reload_rx.take().expect("partial /reload rx");
        let outcome = timeout(Duration::from_secs(5), reload_rx)
            .await
            .expect("partial /reload timeout")
            .expect("partial reload channel");
        let summary = outcome.expect("partial reload returns Ok with partial errors");
        assert!(
            summary.contains("AGENTS.md") && summary.contains("partial errors:"),
            "expected partial-failure reload summary, got: {summary}"
        );
    }
    assert_eq!(
        resolve_request_headers(&ok_raw, HeaderValues::Config)
            .await
            .pairs,
        warmed.pairs
    );
    assert!(resolve_request_headers(&fail_raw, HeaderValues::Config)
        .await
        .pairs
        .is_empty());
    assert_eq!(runs(&ok_count), 1);
    assert_eq!(runs(&fail_count), 1);

    // 6. Committed /model catalog replacement invalidates both cache and failure backoff.
    let updated_toml = r#"
provider = "a"
model = "a-model"

[[providers]]
id = "a"
api = "chat_completions"
base_url = "https://a.example/v1"
auth = "none"
model_discovery = false
models = [{ id = "a-model" }, { id = "a-model-2" }]
"#;
    std::fs::write(&cfg_path, updated_toml).unwrap();
    assert!(rt.handle_line("/model".into(), &mut view).await.is_none());
    assert_eq!(rt.catalog.providers[0].models.len(), 2);

    assert_eq!(
        resolve_request_headers(&ok_raw, HeaderValues::Config)
            .await
            .pairs,
        warmed.pairs
    );
    assert_eq!(runs(&ok_count), 2);
    assert!(resolve_request_headers(&fail_raw, HeaderValues::Config)
        .await
        .pairs
        .is_empty());
    assert_eq!(runs(&fail_count), 2);
    // Re-warmed values remain cached until the next committed change.
    assert_eq!(
        resolve_request_headers(&ok_raw, HeaderValues::Config)
            .await
            .pairs,
        warmed.pairs
    );
    assert!(resolve_request_headers(&fail_raw, HeaderValues::Config)
        .await
        .pairs
        .is_empty());
    assert_eq!(runs(&ok_count), 2);
    assert_eq!(runs(&fail_count), 2);

    // 7. Clean /reload without errors invalidates both cache and failure backoff.
    std::fs::remove_dir_all(skills_dir.join("bad-skill")).unwrap();
    std::fs::write(ws.join("AGENTS.md"), "clean-agents-v3\n").unwrap();
    assert!(rt.handle_line("/reload".into(), &mut view).await.is_none());
    let reload_rx = rt.reload_rx.take().expect("clean /reload rx");
    let summary = timeout(Duration::from_secs(5), reload_rx)
        .await
        .expect("clean /reload timeout")
        .expect("clean reload channel")
        .expect("clean reload succeeds");
    assert!(summary.contains("AGENTS.md"), "{summary}");
    assert!(!summary.contains("partial errors:"), "{summary}");

    assert_eq!(
        resolve_request_headers(&ok_raw, HeaderValues::Config)
            .await
            .pairs,
        warmed.pairs
    );
    assert_eq!(runs(&ok_count), 3);
    assert!(resolve_request_headers(&fail_raw, HeaderValues::Config)
        .await
        .pairs
        .is_empty());
    assert_eq!(runs(&fail_count), 3);

    let _ = rt.handle.shutdown().await;
}
