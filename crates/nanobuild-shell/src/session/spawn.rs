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
    tokio::spawn(SessionActor::new(agent, turn_ctx, mailbox, finished_tx, finished_rx).run());
    SessionHandle::new(cmd_tx, event_rx)
}
