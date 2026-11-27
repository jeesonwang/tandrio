use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

use crate::session::SessionCommand;

pub const SUBAGENT_TAINT_REASON: &str = "subagent activity";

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
    async fn mark_provisional(&self, reason: &str) -> Result<(u64, u64), String>;

    async fn clear_unless(
        &self,
        target: Option<u64>,
        preserve: Option<u64>,
        max_epoch: Option<u64>,
    ) -> Result<(), String>;

    async fn on_accepted(&self, _checkpoint_id: u64) {}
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
    async fn mark_provisional(&self, reason: &str) -> Result<(u64, u64), String> {
        let (tx, rx) = oneshot::channel();
        let epoch_out = Arc::new(std::sync::atomic::AtomicU64::new(0));
        self.cmd_tx
            .send(SessionCommand::MarkSubagentTaint {
                reason: reason.to_string(),
                rollback: false,
                target_checkpoint: None,
                preserve: None,
                max_epoch: None,
                epoch_out: Some(Arc::clone(&epoch_out)),
                respond_to: tx,
            })
            .map_err(|_| "session actor closed".to_string())?;
        let id = rx.await.map_err(|_| "session actor closed".to_string())??;
        Ok((id, epoch_out.load(std::sync::atomic::Ordering::SeqCst)))
    }

    async fn clear_unless(
        &self,
        target: Option<u64>,
        preserve: Option<u64>,
        max_epoch: Option<u64>,
    ) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::MarkSubagentTaint {
                reason: String::new(),
                rollback: true,
                target_checkpoint: target,
                preserve,
                max_epoch,
                epoch_out: None,
                respond_to: tx,
            })
            .map_err(|_| "session actor closed".to_string())?;
        let _ = rx.await.map_err(|_| "session actor closed".to_string())??;
        Ok(())
    }

    async fn on_accepted(&self, checkpoint_id: u64) {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::PersistAcceptedBackgroundWakeTaint {
                checkpoint_id,
                respond_to: tx,
            })
            .is_ok()
        {
            let _ = rx.await;
        }
    }
}

/// Binds each dispatched tool call to its originating session and turn mode (`UserTurn` vs `AgentWake`),
/// ensuring nested or delayed calls record against the exact turn that dispatched them even after
/// the root prompt ends.
pub struct CallerTaintSession {
    session_id: String,
    is_root: bool,
    turn_is_user: Mutex<HashMap<String, bool>>,
    call_origins: Mutex<HashMap<(String, String), CallerTurnOrigin>>,
}

impl CallerTaintSession {
    pub fn new(session_id: String) -> Self {
        Self::with_root(session_id, false)
    }

    pub fn new_root(session_id: String) -> Self {
        Self::with_root(session_id, true)
    }

    fn with_root(session_id: String, is_root: bool) -> Self {
        Self {
            session_id,
            is_root,
            turn_is_user: Mutex::new(HashMap::new()),
            call_origins: Mutex::new(HashMap::new()),
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn is_root(&self) -> bool {
        self.is_root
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

    pub fn take_call_origin(
        &self,
        turn_id: Option<&str>,
        call_id: &str,
    ) -> Option<CallerTurnOrigin> {
        let tid = turn_id.unwrap_or_default().to_string();
        self.call_origins
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&(tid, call_id.to_string()))
    }
}

#[derive(Default)]
struct CheckpointCounters {
    pending: usize,
    kept: usize,
    max_epoch: u64,
}

#[derive(Default)]
struct UserCheckpointLedger {
    checkpoints: BTreeMap<u64, CheckpointCounters>,
    inflight_unassigned: usize,
    deferred_clears: Vec<(u64, u64)>,
}

enum CheckpointRollback {
    No,
    Clear {
        target: Option<u64>,
        preserve: Option<u64>,
        max_epoch: Option<u64>,
    },
}

impl UserCheckpointLedger {
    fn begin_unassigned(&mut self) {
        self.inflight_unassigned += 1;
    }

    fn bind_pending(&mut self, id: u64, epoch: u64) -> CheckpointRollback {
        self.inflight_unassigned = self.inflight_unassigned.saturating_sub(1);
        let deferred_max = self
            .deferred_clears
            .iter()
            .filter(|&&(c, _)| c == id)
            .map(|&(_, e)| e)
            .max()
            .unwrap_or(0);
        self.deferred_clears.retain(|&(c, _)| c > id);
        let entry = self.checkpoints.entry(id).or_default();
        entry.pending += 1;
        entry.max_epoch = entry.max_epoch.max(epoch).max(deferred_max);
        if self.inflight_unassigned > 0 || self.deferred_clears.is_empty() {
            return CheckpointRollback::No;
        }
        let pending_clears: Vec<(u64, u64)> = self.deferred_clears.drain(..).collect();
        let target_clear = pending_clears
            .iter()
            .filter(|(c, _)| !self.checkpoints.contains_key(c))
            .copied()
            .max_by_key(|&(c, e)| (c, e));
        if let Some((target_id, max_epoch)) = target_clear {
            return CheckpointRollback::Clear {
                target: Some(target_id),
                preserve: self.checkpoints.keys().next_back().copied(),
                max_epoch: Some(max_epoch),
            };
        }
        CheckpointRollback::No
    }

    fn discard_unassigned(&mut self) -> CheckpointRollback {
        self.inflight_unassigned = self.inflight_unassigned.saturating_sub(1);
        if self.inflight_unassigned > 0 || self.deferred_clears.is_empty() {
            return CheckpointRollback::No;
        }
        let pending_clears: Vec<(u64, u64)> = self.deferred_clears.drain(..).collect();
        let target_clear = pending_clears
            .iter()
            .filter(|(id, _)| !self.checkpoints.contains_key(id))
            .copied()
            .max_by_key(|&(id, epoch)| (id, epoch));
        if let Some((target_id, max_epoch)) = target_clear {
            return CheckpointRollback::Clear {
                target: Some(target_id),
                preserve: self.checkpoints.keys().next_back().copied(),
                max_epoch: Some(max_epoch),
            };
        }
        CheckpointRollback::No
    }

    fn keep(&mut self, id: u64) {
        let entry = self.checkpoints.entry(id).or_default();
        entry.pending = entry.pending.saturating_sub(1);
        entry.kept += 1;
    }

    fn discard_pending(&mut self, id: u64, epoch: u64) -> CheckpointRollback {
        let Some(entry) = self.checkpoints.get_mut(&id) else {
            return CheckpointRollback::No;
        };
        entry.pending = entry.pending.saturating_sub(1);
        let clear_epoch = entry.max_epoch.max(epoch);
        if entry.pending == 0 && entry.kept == 0 {
            self.checkpoints.remove(&id);
        } else {
            return CheckpointRollback::No;
        }
        if self.inflight_unassigned > 0 {
            self.deferred_clears.push((id, clear_epoch));
            return CheckpointRollback::No;
        }
        self.deferred_clears.retain(|&(c, _)| c != id);
        CheckpointRollback::Clear {
            target: Some(id),
            preserve: self.checkpoints.keys().next_back().copied(),
            max_epoch: Some(clear_epoch),
        }
    }
}

enum GuardTarget {
    UserCheckpoint {
        checkpoint_id: u64,
        epoch: u64,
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
                checkpoint,
                ledger,
                ..
            } => {
                ledger
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .keep(checkpoint_id);
                checkpoint.on_accepted(checkpoint_id).await;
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
                epoch,
                checkpoint,
                ledger,
            } => {
                let rollback = ledger
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .discard_pending(checkpoint_id, epoch);
                if let CheckpointRollback::Clear {
                    target,
                    preserve,
                    max_epoch,
                } = rollback
                {
                    checkpoint.clear_unless(target, preserve, max_epoch).await?;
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

/// RAII guard tracking an in-flight `mark_provisional` call before a checkpoint id is assigned.
struct UnassignedPreGuard {
    ledger: Arc<Mutex<UserCheckpointLedger>>,
    checkpoint: Arc<dyn UserCheckpointTaint>,
    active: bool,
}

impl UnassignedPreGuard {
    fn new(
        ledger: Arc<Mutex<UserCheckpointLedger>>,
        checkpoint: Arc<dyn UserCheckpointTaint>,
    ) -> Self {
        Self {
            ledger,
            checkpoint,
            active: true,
        }
    }

    fn into_provisional_guard(
        mut self,
        checkpoint_id: u64,
        epoch: u64,
    ) -> (ProvisionalTaintGuard, CheckpointRollback) {
        let rollback = self
            .ledger
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .bind_pending(checkpoint_id, epoch);
        self.active = false;
        (
            ProvisionalTaintGuard {
                target: Some(GuardTarget::UserCheckpoint {
                    checkpoint_id,
                    epoch,
                    checkpoint: Arc::clone(&self.checkpoint),
                    ledger: Arc::clone(&self.ledger),
                }),
            },
            rollback,
        )
    }

    fn release_unassigned(mut self) -> CheckpointRollback {
        self.take_unassigned_rollback()
    }

    fn take_unassigned_rollback(&mut self) -> CheckpointRollback {
        if !self.active {
            return CheckpointRollback::No;
        }
        self.active = false;
        self.ledger
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .discard_unassigned()
    }
}

impl Drop for UnassignedPreGuard {
    fn drop(&mut self) {
        if let CheckpointRollback::Clear {
            target,
            preserve,
            max_epoch,
        } = self.take_unassigned_rollback()
        {
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                let checkpoint = Arc::clone(&self.checkpoint);
                rt.spawn(async move {
                    let _ = checkpoint.clear_unless(target, preserve, max_epoch).await;
                });
            }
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
                    .begin_unassigned();
                let pre_guard =
                    UnassignedPreGuard::new(Arc::clone(&self.user_ledger), Arc::clone(&checkpoint));
                match checkpoint.mark_provisional(SUBAGENT_TAINT_REASON).await {
                    Ok((checkpoint_id, epoch)) => {
                        let (guard, rollback) =
                            pre_guard.into_provisional_guard(checkpoint_id, epoch);
                        if let CheckpointRollback::Clear {
                            target,
                            preserve,
                            max_epoch,
                        } = rollback
                        {
                            let _ = checkpoint.clear_unless(target, preserve, max_epoch).await;
                        }
                        Ok(guard)
                    }
                    Err(err) => {
                        let rollback = pre_guard.release_unassigned();
                        if let CheckpointRollback::Clear {
                            target,
                            preserve,
                            max_epoch,
                        } = rollback
                        {
                            let _ = checkpoint.clear_unless(target, preserve, max_epoch).await;
                        }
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
        *self
            .fail_next_record
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(message.into());
    }

    pub fn inject_finalize_failure(&self, message: impl Into<String>) {
        *self
            .fail_next_finalize
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(message.into());
    }

    pub fn inject_remove_failure(&self, message: impl Into<String>) {
        *self
            .fail_next_remove
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(message.into());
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
        async fn mark_provisional(&self, _reason: &str) -> Result<(u64, u64), String> {
            let epoch = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let id = self
                .open_id
                .lock()
                .unwrap()
                .ok_or_else(|| "no open parent checkpoint".to_string())?;
            let mut tainted = self.tainted_points.lock().unwrap();
            if !tainted.contains(&id) {
                tainted.push(id);
            }
            Ok((id, epoch))
        }

        async fn clear_unless(
            &self,
            target: Option<u64>,
            preserve: Option<u64>,
            max_epoch: Option<u64>,
        ) -> Result<(), String> {
            let Some(id) = *self.open_id.lock().unwrap() else {
                return Ok(());
            };
            if target.is_some_and(|t| t != id) || preserve == Some(id) {
                return Ok(());
            }
            if max_epoch.is_some_and(|e| self.calls.load(Ordering::SeqCst) > e) {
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
        let u2_origin = root_session.bind_dispatch_origin(Some("user-prompt-2"), "c-root-2", false);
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

    #[tokio::test]
    async fn user_checkpoint_concurrent_calls_pre_accept_rollback_preserves_sibling_taint() {
        use tokio::sync::Notify;

        struct GatedUserCheckpoint {
            open_id: Mutex<Option<u64>>,
            tainted_points: Mutex<Vec<u64>>,
            gate_second: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
            calls: AtomicU64,
        }

        impl GatedUserCheckpoint {
            fn new(open_id: u64) -> Self {
                Self {
                    open_id: Mutex::new(Some(open_id)),
                    tainted_points: Mutex::new(Vec::new()),
                    gate_second: Mutex::new(None),
                    calls: AtomicU64::new(0),
                }
            }

            fn is_tainted(&self, id: u64) -> bool {
                self.tainted_points.lock().unwrap().contains(&id)
            }
        }

        #[async_trait]
        impl UserCheckpointTaint for GatedUserCheckpoint {
            async fn mark_provisional(&self, _reason: &str) -> Result<(u64, u64), String> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                let id = {
                    let guard = self.open_id.lock().unwrap();
                    guard.ok_or_else(|| "no open parent checkpoint".to_string())?
                };
                if n > 0 {
                    let gate = self.gate_second.lock().unwrap().take();
                    if let Some((started, release)) = gate {
                        started.notify_one();
                        release.notified().await;
                    }
                }
                let mut tainted = self.tainted_points.lock().unwrap();
                if !tainted.contains(&id) {
                    tainted.push(id);
                }
                Ok((id, n + 1))
            }

            async fn clear_unless(
                &self,
                target: Option<u64>,
                preserve: Option<u64>,
                max_epoch: Option<u64>,
            ) -> Result<(), String> {
                let Some(id) = *self.open_id.lock().unwrap() else {
                    return Ok(());
                };
                if target.is_some_and(|t| t != id) || preserve == Some(id) {
                    return Ok(());
                }
                if max_epoch.is_some_and(|e| self.calls.load(Ordering::SeqCst) > e) {
                    return Ok(());
                }
                self.tainted_points.lock().unwrap().retain(|&p| p != id);
                Ok(())
            }
        }

        let recorder = Arc::new(InMemoryTurnEffectRecorder::new());
        let user_cp = Arc::new(GatedUserCheckpoint::new(10));
        let coord = Arc::new(CallerTaintCoordinator::new(
            Some(user_cp.clone()),
            recorder.clone(),
        ));
        let session = CallerTaintSession::new("sess-root".into());
        session.note_turn_started("u-10", true);

        // Case A: Concurrent calls on checkpoint 10 when an earlier checkpoint (e.g. none/different) existed
        // and both are pending: rolling back c1 must NOT clear c2's taint.
        let o1 = session.bind_dispatch_origin(Some("u-10"), "c1", false);
        let o2 = session.bind_dispatch_origin(Some("u-10"), "c2", false);
        let g1 = coord
            .begin_effect(&o1, TurnEffectKind::SpawnAgent)
            .await
            .unwrap();
        let g2 = coord
            .begin_effect(&o2, TurnEffectKind::SendAgentMessage)
            .await
            .unwrap();
        assert!(user_cp.is_tainted(10));

        g1.rollback_pre_accept().await.unwrap();
        assert!(
            user_cp.is_tainted(10),
            "rolling back c1 while sibling c2 is still pending must keep checkpoint 10 tainted"
        );
        g2.finalize().await.unwrap();
        assert!(user_cp.is_tainted(10));

        // Case B: Sibling conservatively dropped (unresolved mark kept) -> rollback of another call still preserves taint.
        *user_cp.open_id.lock().unwrap() = Some(11);
        session.note_turn_started("u-11", true);
        let o3 = session.bind_dispatch_origin(Some("u-11"), "c3", false);
        let o4 = session.bind_dispatch_origin(Some("u-11"), "c4", false);
        let g3 = coord
            .begin_effect(&o3, TurnEffectKind::SpawnAgent)
            .await
            .unwrap();
        let g4 = coord
            .begin_effect(&o4, TurnEffectKind::InterruptAgent)
            .await
            .unwrap();
        drop(g4); // conservative Drop moves pending -> kept
        g3.rollback_pre_accept().await.unwrap();
        assert!(
            user_cp.is_tainted(11),
            "conservative drop of sibling must preserve checkpoint 11 across pre-accept rollback"
        );

        // Case C: Concurrent mark_provisional in flight on checkpoint 12 while sibling rolls back ->
        // checkpoint 12 stays tainted once in-flight call resolves, and clears only when both roll back.
        *user_cp.open_id.lock().unwrap() = Some(12);
        session.note_turn_started("u-12", true);
        let o5 = session.bind_dispatch_origin(Some("u-12"), "c5", false);
        let o6 = session.bind_dispatch_origin(Some("u-12"), "c6", false);
        let g5 = coord
            .begin_effect(&o5, TurnEffectKind::SpawnAgent)
            .await
            .unwrap();

        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        *user_cp.gate_second.lock().unwrap() = Some((started.clone(), release.clone()));
        let coord_bg = Arc::clone(&coord);
        let o6_bg = o6.clone();
        let g6_task = tokio::spawn(async move {
            coord_bg
                .begin_effect(&o6_bg, TurnEffectKind::SendAgentMessage)
                .await
        });
        started.notified().await;

        // c5 rolls back while c6 is still awaiting mark_provisional!
        g5.rollback_pre_accept().await.unwrap();
        release.notify_one();
        let g6 = g6_task.await.unwrap().unwrap();
        assert!(
            user_cp.is_tainted(12),
            "in-flight sibling on checkpoint 12 must keep checkpoint 12 tainted"
        );

        // Once c6 also rolls back pre-accept, checkpoint 12 clears cleanly while 10 & 11 stay intact.
        g6.rollback_pre_accept().await.unwrap();
        assert!(!user_cp.is_tainted(12));
        assert!(user_cp.is_tainted(10));
        assert!(user_cp.is_tainted(11));
    }

    #[tokio::test]
    async fn dropping_begin_effect_mid_mark_provisional_clears_inflight_unassigned_and_unblocks_discard_pending(
    ) {
        use tokio::sync::Notify;

        struct BlockingCheckpoint {
            open_id: u64,
            tainted_points: Mutex<Vec<u64>>,
            block_next: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
        }

        #[async_trait]
        impl UserCheckpointTaint for BlockingCheckpoint {
            async fn mark_provisional(&self, _reason: &str) -> Result<(u64, u64), String> {
                let gate = self.block_next.lock().unwrap().take();
                if let Some((started, release)) = gate {
                    started.notify_one();
                    release.notified().await;
                }
                let mut tainted = self.tainted_points.lock().unwrap();
                if !tainted.contains(&self.open_id) {
                    tainted.push(self.open_id);
                }
                Ok((self.open_id, 1))
            }

            async fn clear_unless(
                &self,
                target: Option<u64>,
                preserve: Option<u64>,
                _max_epoch: Option<u64>,
            ) -> Result<(), String> {
                if target.is_some_and(|t| t != self.open_id) || preserve == Some(self.open_id) {
                    return Ok(());
                }
                self.tainted_points
                    .lock()
                    .unwrap()
                    .retain(|&p| p != self.open_id);
                Ok(())
            }
        }

        let recorder = Arc::new(InMemoryTurnEffectRecorder::new());
        let user_cp = Arc::new(BlockingCheckpoint {
            open_id: 42,
            tainted_points: Mutex::new(Vec::new()),
            block_next: Mutex::new(None),
        });
        let coord = Arc::new(CallerTaintCoordinator::new(Some(user_cp.clone()), recorder));
        let session = CallerTaintSession::new("sess-root".into());
        session.note_turn_started("u-42", true);

        // First call binds checkpoint 42 cleanly.
        let o1 = session.bind_dispatch_origin(Some("u-42"), "c1", false);
        let g1 = coord
            .begin_effect(&o1, TurnEffectKind::SpawnAgent)
            .await
            .unwrap();

        // Second call suspends mid-`mark_provisional(...).await`, then its Future is dropped!
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        *user_cp.block_next.lock().unwrap() = Some((started.clone(), release.clone()));
        let o2 = session.bind_dispatch_origin(Some("u-42"), "c2", false);
        {
            let mut fut = Box::pin(coord.begin_effect(&o2, TurnEffectKind::SendAgentMessage));
            tokio::select! {
                _ = &mut fut => panic!("blocked begin_effect should not complete before release"),
                _ = started.notified() => {}
            }
            // Dropping `fut` here simulates cancellation/abort mid-`mark_provisional`.
        }

        assert_eq!(
            coord.user_ledger.lock().unwrap().inflight_unassigned,
            0,
            "dropping begin_effect mid-mark_provisional must decrement inflight_unassigned"
        );

        // Rolling back sibling g1 must now unblock `discard_pending` and clear checkpoint 42.
        g1.rollback_pre_accept().await.unwrap();
        assert!(
            !user_cp.tainted_points.lock().unwrap().contains(&42),
            "sibling rollback_pre_accept must clear checkpoint 42 once dropped call released inflight_unassigned"
        );

        // Reverse order: sibling rolls back while another call is suspended, then suspended future drops.
        let o3 = session.bind_dispatch_origin(Some("u-42"), "c3", false);
        let g3 = coord
            .begin_effect(&o3, TurnEffectKind::SpawnAgent)
            .await
            .unwrap();
        let started2 = Arc::new(Notify::new());
        let release2 = Arc::new(Notify::new());
        *user_cp.block_next.lock().unwrap() = Some((started2.clone(), release2.clone()));
        let o4 = session.bind_dispatch_origin(Some("u-42"), "c4", false);
        {
            let mut fut2 = Box::pin(coord.begin_effect(&o4, TurnEffectKind::SendAgentMessage));
            tokio::select! {
                _ = &mut fut2 => panic!("blocked begin_effect should not complete before release"),
                _ = started2.notified() => {}
            }
            g3.rollback_pre_accept().await.unwrap();
            assert!(
                user_cp.tainted_points.lock().unwrap().contains(&42),
                "while c4 is in flight, clear stays deferred"
            );
        }
        tokio::task::yield_now().await;
        assert_eq!(coord.user_ledger.lock().unwrap().inflight_unassigned, 0);
        assert!(
            !user_cp.tainted_points.lock().unwrap().contains(&42),
            "dropping c4 mid-mark_provisional must run the deferred clear"
        );
    }

    #[tokio::test]
    async fn stale_epoch_clear_cannot_erase_newer_concurrent_mark_or_finalize() {
        let recorder = Arc::new(InMemoryTurnEffectRecorder::new());
        let user_cp = Arc::new(MockUserCheckpoint::new(Some(99)));
        let coord = Arc::new(CallerTaintCoordinator::new(Some(user_cp.clone()), recorder));
        let session = CallerTaintSession::new("sess-root".into());
        session.note_turn_started("u-99", true);

        let o1 = session.bind_dispatch_origin(Some("u-99"), "c1", false);
        let g1 = coord
            .begin_effect(&o1, TurnEffectKind::SpawnAgent)
            .await
            .unwrap();
        let o2 = session.bind_dispatch_origin(Some("u-99"), "c2", false);
        let g2 = coord
            .begin_effect(&o2, TurnEffectKind::SendAgentMessage)
            .await
            .unwrap();

        g2.finalize().await.unwrap();
        // Rolling back c1 must preserve kept c2 AND pass max_epoch = 1 (older than c2's epoch = 2).
        g1.rollback_pre_accept().await.unwrap();
        assert!(user_cp.is_tainted(99));

        // Even an explicit stale clear_unless(None, None, Some(1)) must NOT erase epoch 2!
        user_cp.clear_unless(None, None, Some(1)).await.unwrap();
        assert!(
            user_cp.is_tainted(99),
            "stale clear with max_epoch=1 must not erase newer epoch 2 mark"
        );
        user_cp.clear_unless(None, None, Some(2)).await.unwrap();
        assert!(!user_cp.is_tainted(99));
    }

    #[tokio::test]
    async fn out_of_order_sibling_discard_pending_clears_max_epoch_without_leak() {
        let recorder = Arc::new(InMemoryTurnEffectRecorder::new());
        let user_cp = Arc::new(MockUserCheckpoint::new(Some(55)));
        let coord = Arc::new(CallerTaintCoordinator::new(Some(user_cp.clone()), recorder));
        let session = CallerTaintSession::new("sess-root".into());
        session.note_turn_started("u-55", true);

        let o_a = session.bind_dispatch_origin(Some("u-55"), "c-a", false);
        let g_a = coord
            .begin_effect(&o_a, TurnEffectKind::SpawnAgent)
            .await
            .unwrap();
        let o_b = session.bind_dispatch_origin(Some("u-55"), "c-b", false);
        let g_b = coord
            .begin_effect(&o_b, TurnEffectKind::SendAgentMessage)
            .await
            .unwrap();

        // Newer sibling B (epoch=2) rolls back before older sibling A (epoch=1).
        g_b.rollback_pre_accept().await.unwrap();
        assert!(user_cp.is_tainted(55));
        assert!(coord
            .user_ledger
            .lock()
            .unwrap()
            .checkpoints
            .contains_key(&55));

        // Older sibling A now rolls back: max_epoch (2) must be used and checkpoint removed.
        g_a.rollback_pre_accept().await.unwrap();
        assert!(
            !user_cp.is_tainted(55),
            "taint must clear with max_epoch=2 when sibling B rolled back before A"
        );
        assert!(
            !coord
                .user_ledger
                .lock()
                .unwrap()
                .checkpoints
                .contains_key(&55),
            "checkpoint entry must not leak after last pre-accept sibling rolls back"
        );
    }

    #[tokio::test]
    async fn cross_prompt_delayed_clear_cannot_erase_new_prompt_subagent_taint() {
        let dir = tempfile::tempdir().unwrap();
        let rewind = Arc::new(crate::session::RewindState::new(
            dir.path().join("cross-prompt.jsonl"),
        ));
        let recorder = Arc::new(InMemoryTurnEffectRecorder::new());
        let checkpoint_adapter = Arc::new(RewindCheckpointAdapter(Arc::clone(&rewind)));
        let coord = Arc::new(CallerTaintCoordinator::new(
            Some(checkpoint_adapter.clone()),
            recorder,
        ));
        let session = CallerTaintSession::new("sess-root".into());

        // Prompt 10 marks checkpoint 10 -> epoch 1, rolls back with target=10, max_epoch=1.
        rewind.begin_prompt(10);
        session.note_turn_started("u-10", true);
        let o10 = session.bind_dispatch_origin(Some("u-10"), "c-10", false);
        let g10 = coord
            .begin_effect(&o10, TurnEffectKind::SpawnAgent)
            .await
            .unwrap();
        g10.rollback_pre_accept().await.unwrap();

        // Prompt 11 opens and accepts a subagent effect (epoch becomes 2 > 1, target=11).
        rewind.begin_prompt(11);
        session.note_turn_started("u-11", true);
        let o11 = session.bind_dispatch_origin(Some("u-11"), "c-11", false);
        let g11 = coord
            .begin_effect(&o11, TurnEffectKind::SendAgentMessage)
            .await
            .unwrap();
        g11.finalize().await.unwrap();

        // A delayed clear from prompt 10 (target=Some(10), preserve=None, max_epoch=Some(1) or even larger)
        // must never erase prompt 11's accepted taint.
        checkpoint_adapter
            .clear_unless(Some(10), None, Some(100))
            .await
            .unwrap();
        assert!(
            rewind.range_has_subagent(&[], 11),
            "delayed clear targeting prompt 10 must never erase prompt 11 taint"
        );
        // Even an untargeted stale clear with max_epoch=1 must not erase prompt 11 (epoch 2).
        checkpoint_adapter
            .clear_unless(None, None, Some(1))
            .await
            .unwrap();
        assert!(
            rewind.range_has_subagent(&[], 11),
            "cross-prompt monotonic epoch=2 must resist stale max_epoch=1 clear"
        );
    }

    #[test]
    fn bind_pending_folds_deferred_clear_epoch_for_same_checkpoint() {
        let mut ledger = UserCheckpointLedger::default();
        ledger.begin_unassigned();
        ledger.begin_unassigned();
        ledger.bind_pending(10, 2);
        assert!(matches!(
            ledger.discard_pending(10, 2),
            CheckpointRollback::No
        ));

        ledger.bind_pending(10, 1);
        match ledger.discard_pending(10, 1) {
            CheckpointRollback::Clear {
                target: Some(10),
                max_epoch: Some(max_e),
                ..
            } => assert_eq!(max_e, 2),
            _ => panic!("expected Clear for checkpoint 10 with folded max_epoch=2"),
        }
    }

    #[test]
    fn bind_pending_flushes_cross_prompt_deferred_clears_when_inflight_reaches_zero() {
        let mut ledger = UserCheckpointLedger::default();
        ledger.begin_unassigned();
        ledger.begin_unassigned();
        // Prompt 11 binds first and rolls back while prompt 10's unassigned call is still in-flight.
        assert!(matches!(ledger.bind_pending(11, 2), CheckpointRollback::No));
        assert!(matches!(
            ledger.discard_pending(11, 2),
            CheckpointRollback::No
        ));

        // When prompt 10 finally binds, inflight_unassigned reaches 0 and must flush checkpoint 11 clear.
        match ledger.bind_pending(10, 1) {
            CheckpointRollback::Clear {
                target: Some(11),
                preserve: Some(10),
                max_epoch: Some(2),
            } => {}
            _ => {
                panic!("expected Clear for deferred checkpoint 11 when inflight_unassigned hits 0")
            }
        }
    }

    struct RewindCheckpointAdapter(Arc<crate::session::RewindState>);

    #[async_trait]
    impl UserCheckpointTaint for RewindCheckpointAdapter {
        async fn mark_provisional(&self, reason: &str) -> Result<(u64, u64), String> {
            self.0.mark_open_subagent_with_epoch(reason)
        }

        async fn clear_unless(
            &self,
            target: Option<u64>,
            preserve: Option<u64>,
            max_epoch: Option<u64>,
        ) -> Result<(), String> {
            self.0
                .clear_open_subagent_taint_unless_epoch(target, preserve, max_epoch);
            Ok(())
        }
    }
}
