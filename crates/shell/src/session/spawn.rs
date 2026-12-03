use std::collections::BTreeMap;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};

use super::actor::SessionActor;
use super::turn::TurnFinished;
use super::{
    SessionCommand, SessionEventReceiver, SessionHandle, SessionHub, ShutdownTestHold,
    SubagentAcceptSendHold, SubagentTaintTestHold, TurnCtx,
};
use crate::subagents::{PersistedChildConfig, SubagentOrigins, DEFAULT_MAX_RESIDENT_SUBAGENTS};
use agent::Agent;
use mcp::McpServerConfig;
use tokio::sync::mpsc;

pub(crate) struct PreparedSession {
    agent: Agent,
    turn_ctx: TurnCtx,
    mailbox: mpsc::UnboundedReceiver<SessionCommand>,
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    finished_tx: mpsc::UnboundedSender<TurnFinished>,
    finished_rx: mpsc::UnboundedReceiver<TurnFinished>,
    mcp_servers: BTreeMap<String, McpServerConfig>,
    reload_seed: Option<PersistedChildConfig>,
    origins: SubagentOrigins,
    root_wait_bounds: tools::WaitBounds,
    root_max_resident_subagents: usize,
    shutdown_test_hold: Arc<Mutex<Option<ShutdownTestHold>>>,
    shutdown_hold_epoch: Arc<AtomicU64>,
    subagent_taint_hold: Arc<Mutex<Option<SubagentTaintTestHold>>>,
    accept_send_hold: Arc<Mutex<Option<SubagentAcceptSendHold>>>,
    hub: SessionHub,
    task_event_rx: mpsc::UnboundedReceiver<tools::TaskLifecycleEvent>,
    restore_persisted_permission_mode: bool,
    pub(crate) handle: SessionHandle,
}

impl PreparedSession {
    pub(crate) fn root_cache_switch(&self) -> crate::aux_model::RootPromptCacheSwitch {
        self.turn_ctx.aux_model.root_cache_switch.clone()
    }

    pub(crate) fn set_subagent_tree_config(
        &mut self,
        wait_bounds: tools::WaitBounds,
        max_resident_subagents: usize,
    ) {
        self.root_wait_bounds = wait_bounds;
        self.root_max_resident_subagents = max_resident_subagents;
    }

    pub(crate) fn set_restore_persisted_permission_mode(&mut self, restore: bool) {
        self.restore_persisted_permission_mode = restore;
    }
}

pub(crate) fn prepare_session(
    agent: Agent,
    turn_ctx: TurnCtx,
    event_rx: SessionEventReceiver,
    mcp_servers: BTreeMap<String, McpServerConfig>,
    reload_seed: Option<PersistedChildConfig>,
    subagents_enabled: bool,
    origins: SubagentOrigins,
) -> PreparedSession {
    debug_assert!(Arc::ptr_eq(&agent.tools, &turn_ctx.bridge));
    let (cmd_tx, mailbox) = mpsc::unbounded_channel();
    let mut turn_ctx = turn_ctx;
    turn_ctx.cmd_tx = cmd_tx.clone();
    let (finished_tx, finished_rx) = mpsc::unbounded_channel();
    let workspace = turn_ctx.workspace.clone();
    let chat = turn_ctx.chat.clone();
    let session_path = turn_ctx.chat.path();
    let session_id = session_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();
    let cwd = turn_ctx.cwd.clone();
    let permission = turn_ctx.permission.clone();
    let policy = turn_ctx.policy.clone();
    let extensions = turn_ctx.extensions.clone();
    let bridge = turn_ctx.bridge.clone();
    let inject_pause = turn_ctx.inject_pause.clone();
    let rewind_test_hold = turn_ctx.rewind_test_hold.clone();
    let live_route = turn_ctx.live_route.clone();
    let shutdown_test_hold = Arc::new(Mutex::new(None::<ShutdownTestHold>));
    let shutdown_hold_epoch = Arc::new(AtomicU64::new(0));
    let subagent_taint_hold = Arc::new(Mutex::new(None::<SubagentTaintTestHold>));
    let accept_send_hold = Arc::new(Mutex::new(None::<SubagentAcceptSendHold>));
    let events = turn_ctx.events.clone();
    let rewind = Arc::clone(&turn_ctx.rewind);
    let hub = SessionHub::new();
    let mut handle = SessionHandle::from_parts(
        cmd_tx.clone(),
        event_rx,
        session_id,
        cwd,
        session_path,
        permission,
    )
    .with_session_policy(policy)
    .with_extensions(extensions)
    .with_bridge(bridge)
    .with_chat(chat)
    .with_inject_pause(inject_pause)
    .with_rewind_test_hold(rewind_test_hold)
    .with_live_route(live_route)
    .with_effort_auto(Arc::clone(&turn_ctx.effort_auto))
    .with_shutdown_test_hold(Arc::clone(&shutdown_test_hold))
    .with_shutdown_hold_epoch(Arc::clone(&shutdown_hold_epoch))
    .with_event_sender(events)
    .with_rewind(rewind)
    .with_subagents_enabled(subagents_enabled)
    .with_subagent_taint_hold(Arc::clone(&subagent_taint_hold))
    .with_subagent_accept_send_hold(Arc::clone(&accept_send_hold))
    .with_hub(hub.clone())
    .with_tasks_coordinator(Arc::clone(&turn_ctx.tasks_coordinator))
    .with_changes(turn_ctx.changes.clone())
    .with_live_root_policy(turn_ctx.live_root_policy.clone())
    .with_caller_taint(turn_ctx.caller_taint.clone())
    .with_auto_context(
        turn_ctx.tandrio_home.clone(),
        turn_ctx.protected_skill_roots.clone(),
        turn_ctx.repo_root.clone(),
        turn_ctx.auto_title_enabled,
    )
    .with_role_catalog(Arc::clone(&turn_ctx.role_catalog));
    if let Some(workspace) = workspace {
        handle = handle
            .with_workspace(workspace.clone())
            .with_authorized_workspace(workspace);
    }
    let (task_sink, task_event_rx) = tools::TaskEventSink::channel();
    turn_ctx.bridge.tasks.set_event_sink(task_sink.clone());
    turn_ctx.bridge.bash.set_event_sink(task_sink);
    PreparedSession {
        agent,
        turn_ctx,
        mailbox,
        cmd_tx,
        finished_tx,
        finished_rx,
        mcp_servers,
        reload_seed,
        origins,
        root_wait_bounds: tools::WaitBounds::default(),
        root_max_resident_subagents: DEFAULT_MAX_RESIDENT_SUBAGENTS,
        shutdown_test_hold,
        shutdown_hold_epoch,
        subagent_taint_hold,
        accept_send_hold,
        hub,
        task_event_rx,
        restore_persisted_permission_mode: true,
        handle,
    }
}

pub(crate) fn start_prepared(prepared: PreparedSession) -> SessionHandle {
    let PreparedSession {
        agent,
        turn_ctx,
        mailbox,
        cmd_tx,
        finished_tx,
        finished_rx,
        mcp_servers,
        reload_seed,
        origins,
        root_wait_bounds,
        root_max_resident_subagents,
        shutdown_test_hold,
        shutdown_hold_epoch,
        subagent_taint_hold,
        accept_send_hold,
        hub,
        task_event_rx,
        restore_persisted_permission_mode,
        handle,
    } = prepared;
    let actor = SessionActor::new(
        agent,
        turn_ctx,
        mailbox,
        cmd_tx,
        finished_tx,
        finished_rx,
        mcp_servers,
        reload_seed,
        origins,
        shutdown_test_hold,
        subagent_taint_hold,
        accept_send_hold,
        hub,
        task_event_rx,
    )
    .with_subagent_tree_config(root_wait_bounds, root_max_resident_subagents)
    .with_shutdown_hold_epoch(shutdown_hold_epoch)
    .with_restore_persisted_permission_mode(restore_persisted_permission_mode);
    tokio::spawn(actor.run());
    handle
}

#[cfg(test)]
pub(crate) fn spawn(
    agent: Agent,
    turn_ctx: TurnCtx,
    event_rx: SessionEventReceiver,
    mcp_servers: BTreeMap<String, McpServerConfig>,
    reload_seed: Option<PersistedChildConfig>,
    subagents_enabled: bool,
) -> SessionHandle {
    start_prepared(prepare_session(
        agent,
        turn_ctx,
        event_rx,
        mcp_servers,
        reload_seed,
        subagents_enabled,
        SubagentOrigins::default(),
    ))
}
