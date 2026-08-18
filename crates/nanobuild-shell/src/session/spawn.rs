use std::sync::Arc;

use nanobuild_agent::Agent;
use tokio::sync::mpsc;

use super::actor::SessionActor;
use super::{SessionEvent, SessionHandle, TurnCtx};

pub(crate) fn spawn(
    agent: Agent,
    turn_ctx: TurnCtx,
    event_rx: mpsc::UnboundedReceiver<SessionEvent>,
) -> SessionHandle {
    debug_assert!(Arc::ptr_eq(&agent.tools, &turn_ctx.bridge));
    let (cmd_tx, mailbox) = mpsc::unbounded_channel();
    let (finished_tx, finished_rx) = mpsc::unbounded_channel();
    let session_path = turn_ctx.chat.path();
    let session_id = session_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();
    let cwd = turn_ctx.cwd.clone();
    let permission = turn_ctx.permission.clone();
    tokio::spawn(SessionActor::new(agent, turn_ctx, mailbox, finished_tx, finished_rx).run());
    SessionHandle::from_parts(cmd_tx, event_rx, session_id, cwd, session_path, permission)
}
