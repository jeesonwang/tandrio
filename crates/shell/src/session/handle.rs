use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use chat::ChatStateHandle;
use protocol::{ConversationItem, ImageSpan, ToolSpec};
use skills::SkillInfo;
use tokio::sync::{mpsc, oneshot};
use tools::{PermissionHandle, SessionPolicy, ToolBridge};

use protocol::ThinkingLevel;

use super::{
    ExtensionOps, ExtensionSnapshot, InjectTestPause, RewindTestHold, RouteSnapshot,
    SessionCommand, SessionEventReceiver, SubscribeError, TurnOutcome,
};

pub struct SubmittedOperation {
    pub operation_id: String,
    pub completion: oneshot::Receiver<Result<(), String>>,
}

pub struct SubmittedSkill {
    pub prompt_id: String,
    pub completion: oneshot::Receiver<Result<TurnOutcome, String>>,
}

pub struct SessionHandle {
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    event_rx: Mutex<Option<SessionEventReceiver>>,
    session_id: String,
    cwd: PathBuf,
    session_path: PathBuf,
    #[allow(dead_code)]
    permission: Arc<dyn PermissionHandle>,
    policy: SessionPolicy,
    extensions: ExtensionOps,
    bridge: Option<Arc<ToolBridge>>,
    chat: Option<ChatStateHandle>,
    inject_pause: Arc<Mutex<Option<InjectTestPause>>>,
    rewind_test_hold: Arc<Mutex<Option<RewindTestHold>>>,
}

impl fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionHandle")
            .field("session_id", &self.session_id)
            .field("cwd", &self.cwd)
            .field("session_path", &self.session_path)
            .finish_non_exhaustive()
    }
}

impl SessionHandle {
    pub fn from_parts(
        cmd_tx: mpsc::UnboundedSender<SessionCommand>,
        event_rx: SessionEventReceiver,
        session_id: String,
        cwd: PathBuf,
        session_path: PathBuf,
        permission: Arc<dyn PermissionHandle>,
    ) -> Self {
        Self {
            cmd_tx,
            event_rx: Mutex::new(Some(event_rx)),
            session_id,
            cwd,
            session_path,
            permission,
            policy: SessionPolicy::default(),
            extensions: ExtensionOps::disabled(),
            bridge: None,
            chat: None,
            inject_pause: Arc::new(Mutex::new(None)),
            rewind_test_hold: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn with_inject_pause(
        mut self,
        inject_pause: Arc<Mutex<Option<InjectTestPause>>>,
    ) -> Self {
        self.inject_pause = inject_pause;
        self
    }

    pub fn set_inject_test_pause(&self, pause: Option<InjectTestPause>) {
        *self.inject_pause.lock().expect("inject pause") = pause;
    }

    pub(crate) fn with_rewind_test_hold(
        mut self,
        rewind_test_hold: Arc<Mutex<Option<RewindTestHold>>>,
    ) -> Self {
        self.rewind_test_hold = rewind_test_hold;
        self
    }

    pub fn set_rewind_test_hold(&self, hold: Option<RewindTestHold>) {
        *self.rewind_test_hold.lock().expect("rewind hold") = hold;
    }

    pub(crate) fn with_session_policy(mut self, policy: SessionPolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn with_extensions(mut self, extensions: ExtensionOps) -> Self {
        self.extensions = extensions;
        self
    }

    pub(crate) fn with_bridge(mut self, bridge: Arc<ToolBridge>) -> Self {
        self.bridge = Some(bridge);
        self
    }

    pub(crate) fn with_chat(mut self, chat: ChatStateHandle) -> Self {
        self.chat = Some(chat);
        self
    }

    pub fn policy(&self) -> &SessionPolicy {
        &self.policy
    }

    pub fn send(&self, cmd: SessionCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn queue_remove(&self, prompt_id: String) {
        self.send(SessionCommand::QueueRemove { prompt_id });
    }

    pub fn queue_reorder(&self, prompt_id: String, delta: i32) {
        self.send(SessionCommand::QueueReorder { prompt_id, delta });
    }

    pub fn queue_take(&self, prompt_id: String) -> oneshot::Receiver<Option<String>> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::QueueTake {
            prompt_id,
            respond_to: tx,
        });
        rx
    }

    pub fn queue_begin_edit(&self, prompt_id: String) {
        self.send(SessionCommand::QueueBeginEdit { prompt_id });
    }

    pub fn queue_abort_edit(&self, drain: bool) {
        self.send(SessionCommand::QueueAbortEdit { drain });
    }

    pub fn queue_edit(
        &self,
        prompt_id: String,
        text: String,
        image_spans: Vec<ImageSpan>,
        drain: bool,
    ) {
        self.send(SessionCommand::QueueEdit {
            prompt_id,
            text,
            image_spans,
            drain,
        });
    }

    pub fn queue_send_now(&self, prompt_id: String) {
        self.send(SessionCommand::QueueSendNow { prompt_id });
    }

    pub fn subscribe(&self) -> Result<SessionEventReceiver, SubscribeError> {
        self.event_rx
            .lock()
            .expect("session subscribe")
            .take()
            .ok_or(SubscribeError::AlreadySubscribed)
    }

    pub fn session_id(&self) -> String {
        self.session_id.clone()
    }

    pub fn cwd(&self) -> PathBuf {
        self.cwd.clone()
    }

    pub fn session_path(&self) -> PathBuf {
        self.session_path.clone()
    }

    pub fn image_store(&self) -> Option<Arc<chat::SessionImageStore>> {
        match self.chat.as_ref() {
            Some(chat) => chat.image_store(),
            None => None,
        }
    }

    pub async fn items(&self) -> Result<Vec<ConversationItem>, String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::GetItems { respond_to: tx });
        rx.await.map_err(|_| "session actor closed".to_string())?
    }

    pub async fn rewind_history(&self) -> Result<Vec<ConversationItem>, String> {
        if let Some(chat) = &self.chat {
            return chat.rewind_history().await.map_err(|err| err.to_string());
        }
        self.items().await
    }

    pub async fn push_item(&self, item: ConversationItem) -> Result<(), String> {
        let chat = self
            .chat
            .as_ref()
            .ok_or_else(|| "session chat unavailable".to_string())?;
        chat.push_item(item).await.map_err(|err| err.to_string())
    }

    pub async fn delete(&self) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::Delete { respond_to: tx });
        rx.await.map_err(|_| "session actor closed".to_string())?
    }

    pub async fn set_model(
        &self,
        model: String,
        context_window: Option<u64>,
        max_completion_tokens: Option<u32>,
    ) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::SetModel {
            model,
            context_window,
            max_completion_tokens,
            respond_to: tx,
        });
        rx.await.map_err(|_| "session actor closed".to_string())?
    }

    pub async fn replace_routes(
        &self,
        routes: Vec<RouteSnapshot>,
        default_thinking_level: ThinkingLevel,
    ) {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::ReplaceRoutes {
            routes,
            default_thinking_level,
            respond_to: tx,
        });
        let _ = rx.await;
    }

    pub async fn set_route(&self, route_name: String, model_id: String) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::SetRoute {
            route_name,
            model_id,
            respond_to: tx,
        });
        rx.await.map_err(|_| "session actor closed".to_string())?
    }

    pub async fn set_effort(&self, level: ThinkingLevel) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::SetEffort {
            level,
            respond_to: tx,
        });
        rx.await.map_err(|_| "session actor closed".to_string())?
    }

    pub fn set_auto_compact_threshold(&self, percent: u8) {
        self.send(SessionCommand::SetAutoCompactThreshold { percent });
    }

    pub async fn auto_compact_threshold_percent(&self) -> Result<u8, String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::ReadAutoCompactThreshold { respond_to: tx });
        rx.await.map_err(|_| "session actor closed".to_string())
    }

    pub fn extension_snapshot(&self) -> ExtensionSnapshot {
        self.extensions.snapshot()
    }

    pub fn mcp_snapshot(&self) -> Option<mcp::McpRuntimeSnapshot> {
        self.extensions.mcp_snapshot()
    }

    pub fn mcp_status(&self) -> Vec<mcp::McpServerInfo> {
        self.extensions.mcp_status()
    }

    pub fn skills_status(&self) -> Vec<SkillInfo> {
        self.extensions.skills_status()
    }

    pub fn skills_diagnostics(&self) -> Vec<skills::SkillDiagnostic> {
        self.extensions.skills_diagnostics()
    }

    pub fn tool_definitions(&self) -> Vec<ToolSpec> {
        self.bridge
            .as_ref()
            .map(|bridge| bridge.tool_definitions())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn test_bridge(&self) -> Option<Arc<ToolBridge>> {
        self.bridge.clone()
    }

    pub fn submit_skill(
        &self,
        name: String,
        args: String,
        original_input: String,
    ) -> SubmittedSkill {
        self.submit_skill_with_images(name, args, original_input, Vec::new())
    }

    pub fn submit_skill_with_images(
        &self,
        name: String,
        args: String,
        original_input: String,
        image_spans: Vec<protocol::ImageSpan>,
    ) -> SubmittedSkill {
        let prompt_id = uuid::Uuid::now_v7().to_string();
        let (tx, rx) = oneshot::channel();
        let cmd = SessionCommand::SkillPrompt {
            prompt_id: prompt_id.clone(),
            name,
            args,
            original_input,
            image_spans,
            respond_to: tx,
        };
        if self.cmd_tx.send(cmd).is_err() {
            let (failed_tx, failed_rx) = oneshot::channel();
            let _ = failed_tx.send(Err("session actor closed".into()));
            return SubmittedSkill {
                prompt_id,
                completion: failed_rx,
            };
        }
        let (out_tx, out_rx) = oneshot::channel();
        tokio::spawn(async move {
            match rx.await {
                Ok(outcome) => {
                    let _ = out_tx.send(Ok(outcome));
                }
                Err(_) => {
                    let _ = out_tx.send(Err("session actor closed".into()));
                }
            }
        });
        SubmittedSkill {
            prompt_id,
            completion: out_rx,
        }
    }

    pub fn submit_skills_reload(&self) -> SubmittedOperation {
        let operation_id = uuid::Uuid::now_v7().to_string();
        let (tx, rx) = oneshot::channel();
        let cmd = SessionCommand::SkillsReload {
            operation_id: operation_id.clone(),
            respond_to: tx,
        };
        if self.cmd_tx.send(cmd).is_err() {
            let (failed_tx, failed_rx) = oneshot::channel();
            let _ = failed_tx.send(Err("session actor closed".into()));
            return SubmittedOperation {
                operation_id,
                completion: failed_rx,
            };
        }
        SubmittedOperation {
            operation_id,
            completion: rx,
        }
    }

    pub fn submit_set_skill_enabled(&self, name: String, enabled: bool) -> SubmittedOperation {
        let operation_id = uuid::Uuid::now_v7().to_string();
        let (tx, rx) = oneshot::channel();
        let cmd = SessionCommand::SetSkillEnabled {
            name,
            enabled,
            respond_to: tx,
        };
        if self.cmd_tx.send(cmd).is_err() {
            let (failed_tx, failed_rx) = oneshot::channel();
            let _ = failed_tx.send(Err("session actor closed".into()));
            return SubmittedOperation {
                operation_id,
                completion: failed_rx,
            };
        }
        SubmittedOperation {
            operation_id,
            completion: rx,
        }
    }

    pub fn submit_reconnect(&self) -> SubmittedOperation {
        self.submit_mcp_reconnect_inner(None)
    }

    pub fn submit_mcp_reconnect(&self, server: String) -> SubmittedOperation {
        self.submit_mcp_reconnect_inner(Some(server))
    }

    pub fn submit_reload(&self) -> SubmittedOperation {
        self.submit_extension_op(false, None)
    }

    fn submit_mcp_reconnect_inner(&self, server: Option<String>) -> SubmittedOperation {
        self.submit_extension_op(true, server)
    }

    fn submit_extension_op(&self, reconnect: bool, server: Option<String>) -> SubmittedOperation {
        let operation_id = uuid::Uuid::now_v7().to_string();
        let (tx, rx) = oneshot::channel();
        let cmd = if reconnect {
            SessionCommand::Reconnect {
                operation_id: operation_id.clone(),
                server,
                respond_to: tx,
            }
        } else {
            SessionCommand::Reload {
                operation_id: operation_id.clone(),
                respond_to: tx,
            }
        };
        if self.cmd_tx.send(cmd).is_err() {
            let (failed_tx, failed_rx) = oneshot::channel();
            let _ = failed_tx.send(Err("session actor closed".into()));
            return SubmittedOperation {
                operation_id,
                completion: failed_rx,
            };
        }
        SubmittedOperation {
            operation_id,
            completion: rx,
        }
    }
}
