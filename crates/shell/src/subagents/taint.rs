use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

use crate::session::SessionCommand;

pub const V2_SUBAGENT_TAINT_REASON: &str = "subagent activity";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnEffectKind {
    SpawnAgent,
    SendAgentMessage,
    InterruptAgent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnEffectState {
    Provisional,
    Accepted,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TurnEffectKey {
    pub session_id: String,
    pub turn_id: String,
    pub tool_call_id: String,
}

impl TurnEffectKey {
    pub fn new(
        session_id: impl Into<String>,
        turn_id: impl Into<String>,
        tool_call_id: impl Into<String>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            turn_id: turn_id.into(),
            tool_call_id: tool_call_id.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnEffectRecord {
    pub session_id: String,
    pub turn_id: String,
    pub tool_call_id: String,
    pub kind: TurnEffectKind,
    pub state: TurnEffectState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallerTurnOrigin {
    UserTurn {
        session_id: String,
        turn_id: String,
        tool_call_id: String,
    },
    AgentWake {
        session_id: String,
        turn_id: String,
        tool_call_id: String,
    },
}

impl CallerTurnOrigin {
    pub fn session_id(&self) -> &str {
        match self {
            Self::UserTurn { session_id, .. } | Self::AgentWake { session_id, .. } => session_id,
        }
    }

    pub fn turn_id(&self) -> &str {
        match self {
            Self::UserTurn { turn_id, .. } | Self::AgentWake { turn_id, .. } => turn_id,
        }
    }

    pub fn tool_call_id(&self) -> &str {
        match self {
            Self::UserTurn { tool_call_id, .. } | Self::AgentWake { tool_call_id, .. } => {
                tool_call_id
            }
        }
    }

    pub fn is_user_turn(&self) -> bool {
        matches!(self, Self::UserTurn { .. })
    }

    pub fn effect_key(&self) -> TurnEffectKey {
        TurnEffectKey {
            session_id: self.session_id().to_string(),
            turn_id: self.turn_id().to_string(),
            tool_call_id: self.tool_call_id().to_string(),
        }
    }
}

/// Persistent recorder for agent-wake side effects, keyed by `(session_id, turn_id, tool_call_id)`.
#[async_trait]
pub trait TurnEffectRecorder: Send + Sync {
    async fn record_provisional(
        &self,
        key: &TurnEffectKey,
        kind: TurnEffectKind,
    ) -> Result<(), String>;

    async fn finalize_accepted(
        &self,
        key: &TurnEffectKey,
        kind: TurnEffectKind,
    ) -> Result<(), String>;

    async fn remove_provisional(&self, key: &TurnEffectKey) -> Result<(), String>;
}

/// Checkpoint taint bridge for interactive user turns using the session's open `RewindPoint`.
#[async_trait]
pub trait UserCheckpointTaint: Send + Sync {
    async fn mark_provisional(&self, reason: &str) -> Result<u64, String>;

    async fn clear_unless(&self, preserve: Option<u64>) -> Result<(), String>;
}

/// Routes user-turn checkpoint taints through the session actor's `MarkSubagentTaint` command.
pub struct SessionCheckpointTaint {
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
}

impl SessionCheckpointTaint {
    pub fn new(cmd_tx: mpsc::UnboundedSender<SessionCommand>) -> Self {
        Self { cmd_tx }
    }
}

#[async_trait]
impl UserCheckpointTaint for SessionCheckpointTaint {
    async fn mark_provisional(&self, reason: &str) -> Result<u64, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::MarkSubagentTaint {
                reason: reason.to_string(),
                rollback: false,
                preserve: None,
                respond_to: tx,
            })
            .map_err(|_| "session actor closed".to_string())?;
        rx.await.map_err(|_| "session actor closed".to_string())?
    }

    async fn clear_unless(&self, preserve: Option<u64>) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::MarkSubagentTaint {
                reason: String::new(),
                rollback: true,
                preserve,
                respond_to: tx,
            })
            .map_err(|_| "session actor closed".to_string())?;
        let _ = rx.await.map_err(|_| "session actor closed".to_string())??;
        Ok(())
    }
}

/// Binds each dispatched tool call to its originating session and turn mode (`UserTurn` vs `AgentWake`),
/// ensuring nested or delayed calls record against the exact turn that dispatched them even after
/// the root prompt ends.
pub struct CallerTaintSession {
    session_id: String,
    turn_is_user: Mutex<HashMap<String, bool>>,
    call_origins: Mutex<HashMap<(String, String), CallerTurnOrigin>>,
}

impl CallerTaintSession {
    pub fn new(session_id: String) -> Self {
        Self {
            session_id,
            turn_is_user: Mutex::new(HashMap::new()),
            call_origins: Mutex::new(HashMap::new()),
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn note_turn_started(&self, turn_id: &str, is_user_turn: bool) {
        self.turn_is_user
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(turn_id.to_string(), is_user_turn);
    }

    pub fn note_turn_finished(&self, turn_id: &str) {
        self.turn_is_user
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(turn_id);
    }

    /// Captures and stores the caller origin at tool-dispatch time.
    pub fn bind_dispatch_origin(
        &self,
        turn_id: Option<&str>,
        call_id: &str,
        fallback_is_user: bool,
    ) -> CallerTurnOrigin {
        let tid = turn_id.unwrap_or_default().to_string();
        let is_user = self
            .turn_is_user
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&tid)
            .copied()
            .unwrap_or(fallback_is_user);
        let origin = if is_user {
            CallerTurnOrigin::UserTurn {
                session_id: self.session_id.clone(),
                turn_id: tid.clone(),
                tool_call_id: call_id.to_string(),
            }
        } else {
            CallerTurnOrigin::AgentWake {
                session_id: self.session_id.clone(),
                turn_id: tid.clone(),
                tool_call_id: call_id.to_string(),
            }
        };
        let mut origins = self.call_origins.lock().unwrap_or_else(|p| p.into_inner());
        origins.insert((tid, call_id.to_string()), origin.clone());
        origin
    }

    /// Returns the origin captured when the tool was dispatched, or constructs a fallback
    /// without creating a user rewind point for agent wakes.
    pub fn origin_for_call(
        &self,
        turn_id: Option<&str>,
        call_id: &str,
        fallback_is_user: bool,
    ) -> CallerTurnOrigin {
        let tid = turn_id.unwrap_or_default().to_string();
        if let Some(bound) = self
            .call_origins
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&(tid.clone(), call_id.to_string()))
            .cloned()
        {
            return bound;
        }
        self.bind_dispatch_origin(turn_id, call_id, fallback_is_user)
    }

    pub fn take_call_origin(&self, turn_id: Option<&str>, call_id: &str) -> Option<CallerTurnOrigin> {
        let tid = turn_id.unwrap_or_default().to_string();
        self.call_origins
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&(tid, call_id.to_string()))
    }
}

#[derive(Default)]
struct UserCheckpointLedger {
    checkpoint_id: Option<u64>,
    kept: usize,
    pending: usize,
}

enum CheckpointRollback {
    No,
    Clear { preserve: Option<u64> },
}

impl UserCheckpointLedger {
    fn charge_pending(&mut self) {
        self.pending += 1;
    }

    fn keep(&mut self, id: u64) {
        self.pending = self.pending.saturating_sub(1);
        if self.checkpoint_id != Some(id) {
            self.checkpoint_id = Some(id);
            self.kept = 0;
        }
        self.kept += 1;
    }

    fn discard_pending(&mut self, landed: Option<u64>) -> CheckpointRollback {
        self.pending = self.pending.saturating_sub(1);
        if let Some(id) = landed {
            if self.checkpoint_id != Some(id) {
                return CheckpointRollback::Clear {
                    preserve: self.checkpoint_id,
                };
            }
        }
        if self.pending > 0 || self.kept > 0 {
            if landed.is_none() && self.kept > 0 {
                return CheckpointRollback::Clear {
                    preserve: self.checkpoint_id,
                };
            }
            return CheckpointRollback::No;
        }
        CheckpointRollback::Clear { preserve: None }
    }
}

enum GuardTarget {
    UserCheckpoint {
        checkpoint_id: u64,
        checkpoint: Arc<dyn UserCheckpointTaint>,
        ledger: Arc<Mutex<UserCheckpointLedger>>,
    },
    AgentEffect {
        key: TurnEffectKey,
        kind: TurnEffectKind,
        recorder: Arc<dyn TurnEffectRecorder>,
    },
}

/// RAII handle for one provisional side-effect mark.
///
/// Dropping without calling `finalize` or `rollback_pre_accept` leaves the provisional
/// mark conservatively intact.
pub struct ProvisionalTaintGuard {
    target: Option<GuardTarget>,
}

impl ProvisionalTaintGuard {
    pub async fn finalize(mut self) -> Result<(), String> {
        let Some(target) = self.target.take() else {
            return Ok(());
        };
        match target {
            GuardTarget::UserCheckpoint {
                checkpoint_id,
                ledger,
                ..
            } => {
                ledger
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .keep(checkpoint_id);
                Ok(())
            }
            GuardTarget::AgentEffect {
                key,
                kind,
                recorder,
            } => recorder.finalize_accepted(&key, kind).await,
        }
    }

    pub async fn rollback_pre_accept(mut self) -> Result<(), String> {
        let Some(target) = self.target.take() else {
            return Ok(());
        };
        match target {
            GuardTarget::UserCheckpoint {
                checkpoint_id,
                checkpoint,
                ledger,
            } => {
                let rollback = ledger
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .discard_pending(Some(checkpoint_id));
                if let CheckpointRollback::Clear { preserve } = rollback {
                    checkpoint.clear_unless(preserve).await?;
                }
                Ok(())
            }
            GuardTarget::AgentEffect { key, recorder, .. } => {
                recorder.remove_provisional(&key).await
            }
        }
    }
}

impl Drop for ProvisionalTaintGuard {
    fn drop(&mut self) {
        let Some(target) = self.target.take() else {
            return;
        };
        if let GuardTarget::UserCheckpoint {
            checkpoint_id,
            ledger,
            ..
        } = target
        {
            // Keep the unresolved mark conservative so a later sibling pre-accept rollback
            // cannot erase it.
            ledger
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .keep(checkpoint_id);
        }
    }
}

/// Coordinates caller-bound taint persistence across user turns (checkpoint) and agent wakes
/// (versioned `TurnEffectRecorder`).
pub struct CallerTaintCoordinator {
    user_checkpoint: Option<Arc<dyn UserCheckpointTaint>>,
    user_ledger: Arc<Mutex<UserCheckpointLedger>>,
    effect_recorder: Arc<dyn TurnEffectRecorder>,
}

impl CallerTaintCoordinator {
    pub fn new(
        user_checkpoint: Option<Arc<dyn UserCheckpointTaint>>,
        effect_recorder: Arc<dyn TurnEffectRecorder>,
    ) -> Self {
        Self {
            user_checkpoint,
            user_ledger: Arc::new(Mutex::new(UserCheckpointLedger::default())),
            effect_recorder,
        }
    }

    pub async fn begin_effect(
        &self,
        origin: &CallerTurnOrigin,
        kind: TurnEffectKind,
    ) -> Result<ProvisionalTaintGuard, String> {
        match origin {
            CallerTurnOrigin::UserTurn { .. } => {
                let checkpoint = self
                    .user_checkpoint
                    .as_ref()
                    .ok_or_else(|| "no user checkpoint taint handler configured".to_string())?
                    .clone();
                self.user_ledger
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .charge_pending();
                match checkpoint.mark_provisional(V2_SUBAGENT_TAINT_REASON).await {
                    Ok(checkpoint_id) => Ok(ProvisionalTaintGuard {
                        target: Some(GuardTarget::UserCheckpoint {
                            checkpoint_id,
                            checkpoint,
                            ledger: Arc::clone(&self.user_ledger),
                        }),
                    }),
                    Err(err) => {
                        self.user_ledger
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .discard_pending(None);
                        Err(err)
                    }
                }
            }
            CallerTurnOrigin::AgentWake { .. } => {
                let key = origin.effect_key();
                self.effect_recorder.record_provisional(&key, kind).await?;
                Ok(ProvisionalTaintGuard {
                    target: Some(GuardTarget::AgentEffect {
                        key,
                        kind,
                        recorder: Arc::clone(&self.effect_recorder),
                    }),
                })
            }
        }
    }
}

/// In-memory `TurnEffectRecorder` used by Task 5 unit tests (Task 6 provides the persistent store).
#[derive(Default)]
pub struct InMemoryTurnEffectRecorder {
    records: Mutex<BTreeMap<(String, String, String), TurnEffectRecord>>,
    fail_next_record: Mutex<Option<String>>,
    fail_next_finalize: Mutex<Option<String>>,
    fail_next_remove: Mutex<Option<String>>,
}

impl InMemoryTurnEffectRecorder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn inject_record_failure(&self, message: impl Into<String>) {
        *self.fail_next_record.lock().unwrap_or_else(|p| p.into_inner()) = Some(message.into());
    }

    pub fn inject_finalize_failure(&self, message: impl Into<String>) {
        *self
            .fail_next_finalize
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(message.into());
    }

    pub fn inject_remove_failure(&self, message: impl Into<String>) {
        *self.fail_next_remove.lock().unwrap_or_else(|p| p.into_inner()) = Some(message.into());
    }

    pub fn get(&self, key: &TurnEffectKey) -> Option<TurnEffectRecord> {
        self.records
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&(
                key.session_id.clone(),
                key.turn_id.clone(),
                key.tool_call_id.clone(),
            ))
            .cloned()
    }

    pub fn records_for_session(&self, session_id: &str) -> Vec<TurnEffectRecord> {
        self.records
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .filter(|rec| rec.session_id == session_id)
            .cloned()
            .collect()
    }

    pub fn all_records(&self) -> Vec<TurnEffectRecord> {
        self.records
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .cloned()
            .collect()
    }
}

#[async_trait]
impl TurnEffectRecorder for InMemoryTurnEffectRecorder {
    async fn record_provisional(
        &self,
        key: &TurnEffectKey,
        kind: TurnEffectKind,
    ) -> Result<(), String> {
        if let Some(err) = self
            .fail_next_record
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            return Err(err);
        }
        let mut records = self.records.lock().unwrap_or_else(|p| p.into_inner());
        let map_key = (
            key.session_id.clone(),
            key.turn_id.clone(),
            key.tool_call_id.clone(),
        );
        if let Some(existing) = records.get(&map_key) {
            if existing.state == TurnEffectState::Accepted {
                return Ok(());
            }
        }
        records.insert(
            map_key,
            TurnEffectRecord {
                session_id: key.session_id.clone(),
                turn_id: key.turn_id.clone(),
                tool_call_id: key.tool_call_id.clone(),
                kind,
                state: TurnEffectState::Provisional,
            },
        );
        Ok(())
    }

    async fn finalize_accepted(
        &self,
        key: &TurnEffectKey,
        kind: TurnEffectKind,
    ) -> Result<(), String> {
        if let Some(err) = self
            .fail_next_finalize
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            return Err(err);
        }
        let mut records = self.records.lock().unwrap_or_else(|p| p.into_inner());
        let map_key = (
            key.session_id.clone(),
            key.turn_id.clone(),
            key.tool_call_id.clone(),
        );
        records.insert(
            map_key,
            TurnEffectRecord {
                session_id: key.session_id.clone(),
                turn_id: key.turn_id.clone(),
                tool_call_id: key.tool_call_id.clone(),
                kind,
                state: TurnEffectState::Accepted,
            },
        );
        Ok(())
    }

    async fn remove_provisional(&self, key: &TurnEffectKey) -> Result<(), String> {
        if let Some(err) = self
            .fail_next_remove
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            return Err(err);
        }
        let mut records = self.records.lock().unwrap_or_else(|p| p.into_inner());
        let map_key = (
            key.session_id.clone(),
            key.turn_id.clone(),
            key.tool_call_id.clone(),
        );
        if let Some(existing) = records.get(&map_key) {
            if existing.state == TurnEffectState::Provisional {
                records.remove(&map_key);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    struct MockUserCheckpoint {
        open_id: Mutex<Option<u64>>,
        tainted_points: Mutex<Vec<u64>>,
        calls: AtomicU64,
    }

    impl MockUserCheckpoint {
        fn new(initial_open: Option<u64>) -> Self {
            Self {
                open_id: Mutex::new(initial_open),
                tainted_points: Mutex::new(Vec::new()),
                calls: AtomicU64::new(0),
            }
        }

        fn is_tainted(&self, id: u64) -> bool {
            self.tainted_points.lock().unwrap().contains(&id)
        }
    }

    #[async_trait]
    impl UserCheckpointTaint for MockUserCheckpoint {
        async fn mark_provisional(&self, _reason: &str) -> Result<u64, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let id = self
                .open_id
                .lock()
                .unwrap()
                .ok_or_else(|| "no open parent checkpoint".to_string())?;
            let mut tainted = self.tainted_points.lock().unwrap();
            if !tainted.contains(&id) {
                tainted.push(id);
            }
            Ok(id)
        }

        async fn clear_unless(&self, preserve: Option<u64>) -> Result<(), String> {
            let Some(id) = *self.open_id.lock().unwrap() else {
                return Ok(());
            };
            if preserve == Some(id) {
                return Ok(());
            }
            self.tainted_points.lock().unwrap().retain(|&p| p != id);
            Ok(())
        }
    }

    #[tokio::test]
    async fn caller_taint_in_memory_recorder_tracks_provisional_acceptance_rollback_and_storage_failure(
    ) {
        let user_cp = Arc::new(MockUserCheckpoint::new(Some(1)));
        let recorder = Arc::new(InMemoryTurnEffectRecorder::new());
        let coord = CallerTaintCoordinator::new(Some(user_cp.clone()), recorder.clone());

        // 1. User turn binds at dispatch, marks originating user checkpoint (1), and does not write to TurnEffectRecorder.
        let root_session = CallerTaintSession::new("sess-root".into());
        root_session.note_turn_started("user-prompt-1", true);
        let u_origin = root_session.bind_dispatch_origin(Some("user-prompt-1"), "c-root-1", false);
        assert!(u_origin.is_user_turn());
        let u_guard = coord
            .begin_effect(&u_origin, TurnEffectKind::SpawnAgent)
            .await
            .unwrap();
        assert!(user_cp.is_tainted(1));
        u_guard.finalize().await.unwrap();
        assert!(user_cp.is_tainted(1));
        assert!(recorder.all_records().is_empty());

        // Pre-accept failure on user checkpoint 2 clears checkpoint 2 when no other calls remain,
        // while keeping checkpoint 1 intact.
        *user_cp.open_id.lock().unwrap() = Some(2);
        root_session.note_turn_finished("user-prompt-1");
        root_session.note_turn_started("user-prompt-2", true);
        let u2_origin =
            root_session.bind_dispatch_origin(Some("user-prompt-2"), "c-root-2", false);
        let u2_guard = coord
            .begin_effect(&u2_origin, TurnEffectKind::SendAgentMessage)
            .await
            .unwrap();
        assert!(user_cp.is_tainted(2));
        u2_guard.rollback_pre_accept().await.unwrap();
        assert!(!user_cp.is_tainted(2));
        assert!(user_cp.is_tainted(1));

        // 2. Root prompt ends; child agent wake runs nested calls in its own initiating session.
        *user_cp.open_id.lock().unwrap() = None;
        let calls_before_child = user_cp.calls.load(Ordering::SeqCst);
        let child_session = CallerTaintSession::new("sess-child".into());
        child_session.note_turn_started("wake-1", false);
        let c1_origin = child_session.bind_dispatch_origin(Some("wake-1"), "c-child-1", true);
        assert!(!c1_origin.is_user_turn());
        let c2_origin = child_session.bind_dispatch_origin(Some("wake-1"), "c-child-2", true);
        let c3_origin = child_session.bind_dispatch_origin(Some("wake-1"), "c-child-3", true);

        // Provisional marks appear before acceptance; agent wake creates NO user rewind point.
        let g1 = coord
            .begin_effect(&c1_origin, TurnEffectKind::SpawnAgent)
            .await
            .unwrap();
        let g2 = coord
            .begin_effect(&c2_origin, TurnEffectKind::SendAgentMessage)
            .await
            .unwrap();
        let g3 = coord
            .begin_effect(&c3_origin, TurnEffectKind::InterruptAgent)
            .await
            .unwrap();
        assert_eq!(user_cp.calls.load(Ordering::SeqCst), calls_before_child);
        assert_eq!(
            recorder.get(&c1_origin.effect_key()).unwrap().state,
            TurnEffectState::Provisional
        );

        // Finalize c1, rollback c2 pre-accept -> ONLY c2 removed, c1 stays Accepted, c3 stays Provisional.
        g1.finalize().await.unwrap();
        g2.rollback_pre_accept().await.unwrap();
        assert_eq!(
            recorder.get(&c1_origin.effect_key()).unwrap().state,
            TurnEffectState::Accepted
        );
        assert!(recorder.get(&c2_origin.effect_key()).is_none());
        assert_eq!(
            recorder.get(&c3_origin.effect_key()).unwrap().state,
            TurnEffectState::Provisional
        );

        // Storage failure on remove_provisional keeps c3's unresolved mark conservatively!
        recorder.inject_remove_failure("disk full");
        let err = g3.rollback_pre_accept().await.unwrap_err();
        assert!(err.contains("disk full"));
        assert_eq!(
            recorder.get(&c3_origin.effect_key()).unwrap().state,
            TurnEffectState::Provisional
        );

        // Storage failure on finalize_accepted also keeps provisional mark conservatively.
        let c4_origin = child_session.bind_dispatch_origin(Some("wake-1"), "c-child-4", false);
        let g4 = coord
            .begin_effect(&c4_origin, TurnEffectKind::SpawnAgent)
            .await
            .unwrap();
        recorder.inject_finalize_failure("io error");
        assert!(g4.finalize().await.is_err());
        assert_eq!(
            recorder.get(&c4_origin.effect_key()).unwrap().state,
            TurnEffectState::Provisional
        );

        // Attempting remove_provisional on an already Accepted record does not erase it.
        recorder
            .remove_provisional(&c1_origin.effect_key())
            .await
            .unwrap();
        assert_eq!(
            recorder.get(&c1_origin.effect_key()).unwrap().state,
            TurnEffectState::Accepted
        );

        // Nested call origin stays bound to wake-1 even after child turn finishes.
        child_session.note_turn_finished("wake-1");
        let resolved_later = child_session.origin_for_call(Some("wake-1"), "c-child-1", true);
        assert_eq!(resolved_later, c1_origin);
        assert_eq!(recorder.records_for_session("sess-child").len(), 3);
    }
}
