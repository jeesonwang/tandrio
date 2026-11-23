//! Public history projection excludes provider state and internal context.

mod packed_terminal;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::ProtocolFlavor;
use base64::Engine;
use serde_json::{json, Value};

/// Test-only. Production never calls this, so appends succeed.
#[doc(hidden)]
pub fn fail_next_journal_appends(session: &Path, count: usize) {
    journal_append_faults()
        .lock()
        .expect("journal append faults")
        .insert(session.to_path_buf(), count);
    neutral_journal_faults()
        .lock()
        .expect("neutral journal faults")
        .insert(session.to_path_buf(), (0, count));
}

/// Fault only the prepared row carrying this text; unrelated startup rows drain.
#[doc(hidden)]
pub fn fail_journal_appends_with_text(session: &Path, text: String, count: usize) {
    let mut faults = text_journal_faults().lock().expect("text journal faults");
    if count == 0 {
        faults.remove(session);
    } else {
        faults.insert(session.to_path_buf(), (text, count));
    }
}
fn text_journal_faults() -> &'static Mutex<HashMap<PathBuf, (String, usize)>> {
    static FAULTS: OnceLock<Mutex<HashMap<PathBuf, (String, usize)>>> = OnceLock::new();
    FAULTS.get_or_init(|| Mutex::new(HashMap::new()))
}
fn take_text_journal_fault(session: &Path, payload: &Value) -> bool {
    fn contains(value: &Value, text: &str) -> bool {
        match value {
            Value::String(s) => s.contains(text),
            Value::Array(values) => values.iter().any(|v| contains(v, text)),
            Value::Object(values) => values.values().any(|v| contains(v, text)),
            _ => false,
        }
    }
    let mut faults = text_journal_faults().lock().expect("text journal faults");
    let Some((text, remaining)) = faults.get_mut(session) else {
        return false;
    };
    if !contains(payload, text) {
        return false;
    }
    *remaining -= 1;
    if *remaining == 0 {
        faults.remove(session);
    }
    true
}

fn neutral_journal_faults() -> &'static Mutex<HashMap<PathBuf, (usize, usize)>> {
    static FAULTS: OnceLock<Mutex<HashMap<PathBuf, (usize, usize)>>> = OnceLock::new();
    FAULTS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn consume_neutral_journal_fault(session: &Path) -> bool {
    let mut faults = neutral_journal_faults()
        .lock()
        .expect("neutral journal faults");
    let Some((skip, left)) = faults.get_mut(session) else {
        return false;
    };
    if *skip > 0 {
        *skip -= 1;
        return false;
    }
    if *left == 0 {
        faults.remove(session);
        return false;
    }
    *left -= 1;
    if *left == 0 {
        faults.remove(session);
    }
    true
}

#[cfg(test)]
pub(crate) fn fail_neutral_append_after(session: &Path, successful: usize) {
    neutral_journal_faults()
        .lock()
        .expect("neutral journal faults")
        .insert(session.to_path_buf(), (successful, 1));
}

/// Test seam. The next fallback assistant commits fail instead of being skipped.
pub fn fail_next_fallback_commits(session: &Path, count: usize) {
    fallback_commit_faults()
        .lock()
        .expect("fallback commit faults")
        .insert(session.to_path_buf(), count);
}

fn fallback_commit_faults() -> &'static Mutex<HashMap<PathBuf, usize>> {
    static FAULTS: OnceLock<Mutex<HashMap<PathBuf, usize>>> = OnceLock::new();
    FAULTS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn consume_fallback_commit_fault(session: &Path) -> bool {
    take_fault(fallback_commit_faults(), session)
}

fn journal_append_faults() -> &'static Mutex<HashMap<PathBuf, usize>> {
    static FAULTS: OnceLock<Mutex<HashMap<PathBuf, usize>>> = OnceLock::new();
    FAULTS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn consume_journal_append_fault(session: &Path) -> bool {
    take_journal_append_fault(session)
}

/// Fully prepared before notify; moving this owner into the queue cannot fail.
pub(crate) struct PreparedRow {
    id: String,
    kind: protocol::DisplayKind,
    source: protocol::DisplaySource,
    payload: Value,
    _hold: protocol::ContentReservation,
    workspace: std::sync::Arc<Mutex<chat::ProjectionAppendWorkspace>>,
}

pub(crate) struct PublicRowContext<'a> {
    pub session: &'a Path,
    pub epoch: u64,
    pub flavor: ProtocolFlavor,
    pub turn_id: &'a str,
    pub display_id: Option<&'a str>,
    pub before_assistant: Option<u64>,
    pub source: Option<&'a protocol::DisplaySource>,
}

pub(crate) struct JournalQueue {
    budget: std::sync::Arc<protocol::ContentBudget>,
    rows: Mutex<std::collections::VecDeque<PreparedRow>>,
    workspace: Mutex<std::sync::Weak<Mutex<chat::ProjectionAppendWorkspace>>>,
    damaged: std::sync::atomic::AtomicBool,
}

impl JournalQueue {
    pub(crate) fn new(budget: std::sync::Arc<protocol::ContentBudget>) -> Self {
        Self {
            budget,
            rows: Mutex::new(std::collections::VecDeque::new()),
            workspace: Mutex::new(std::sync::Weak::new()),
            damaged: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub(crate) fn reserve<T: serde::Serialize + ?Sized>(
        &self,
        value: &T,
    ) -> crate::AcpResult<protocol::ContentReservation> {
        self.budget
            .try_reserve(
                1,
                chat::projection_value_bound(value, self.budget.snapshot().max_bytes)
                    .saturating_add(2048),
            )
            .map_err(|_| {
                crate::ProtocolError::internal("history projection content budget exhausted")
            })
    }

    fn prepare_workspace(
        &self,
        session: &Path,
        id: &str,
        kind: protocol::DisplayKind,
        source: &protocol::DisplaySource,
        payload: &Value,
    ) -> chat::ChatResult<std::sync::Arc<Mutex<chat::ProjectionAppendWorkspace>>> {
        let mut shared = self.workspace.lock().expect("append workspace");
        let workspace = chat::ProjectionJournal::open(session).and_then(|journal| {
            let prepare = if payload["acpPublic"] == 2 {
                chat::ProjectionJournal::prepare_packed_terminal_append
            } else {
                chat::ProjectionJournal::prepare_public_append
            };
            prepare(
                &journal,
                id,
                kind,
                source,
                payload,
                &self.budget,
                shared.upgrade(),
            )
        })?;
        *shared = std::sync::Arc::downgrade(&workspace);
        Ok(workspace)
    }

    pub(crate) fn prepare_child(
        &self,
        session: &Path,
        payload: Value,
        hold: protocol::ContentReservation,
    ) -> crate::AcpResult<PreparedRow> {
        let id = chat::ProjectionJournal::public_append_id();
        let kind = protocol::DisplayKind::ChildSession;
        let source = protocol::DisplaySource {
            owner: crate::factory::execution_owner(
                session
                    .file_stem()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default(),
            ),
            history_epoch: 0,
        };
        let workspace = self
            .prepare_workspace(session, &id, kind, &source, &payload)
            .map_err(workspace_error)?;
        Ok(PreparedRow {
            id,
            kind,
            source,
            payload,
            _hold: hold,
            workspace,
        })
    }

    pub(crate) fn prepare_neutral(
        &self,
        session: &Path,
        epoch: u64,
        body: &Value,
    ) -> crate::AcpResult<PreparedRow> {
        // This is an independent retained JSON allocation, paid before cloning.
        let hold = self.reserve(body)?;
        let id = chat::ProjectionJournal::public_append_id();
        let kind = protocol::DisplayKind::Compaction;
        let source = protocol::DisplaySource {
            owner: crate::factory::execution_owner(
                session
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default(),
            ),
            history_epoch: epoch,
        };
        let payload = json!({"neutralCompaction": body});
        let workspace = self
            .prepare_workspace(session, &id, kind, &source, &payload)
            .map_err(workspace_error)?;
        Ok(PreparedRow {
            id,
            kind,
            source,
            payload,
            _hold: hold,
            workspace,
        })
    }

    pub(crate) fn prepare_public(
        &self,
        context: PublicRowContext<'_>,
        update: &Value,
    ) -> crate::AcpResult<Option<PreparedRow>> {
        let PublicRowContext {
            session,
            epoch,
            flavor,
            turn_id,
            display_id,
            before_assistant,
            source: frozen_source,
        } = context;
        let kind = update["sessionUpdate"].as_str().unwrap_or("");
        if matches!(
            kind,
            "notice"
                | "state_update"
                | "usage_update"
                | "config_option_update"
                | "current_mode_update"
                | "available_commands_update"
                | "session_info_update"
        ) {
            return Ok(None);
        }
        let hold = self.reserve(&(update, turn_id, display_id, frozen_source))?;
        let display_kind = match kind {
            "user_message" | "user_message_chunk" => protocol::DisplayKind::User,
            "agent_message" | "agent_message_chunk" | "agent_message_chunk_update" => {
                protocol::DisplayKind::Assistant
            }
            "agent_thought" | "agent_thought_chunk" => protocol::DisplayKind::Thought,
            "plan" | "plan_update" => protocol::DisplayKind::Plan,
            "compaction_update" | "compaction_summary_chunk" => protocol::DisplayKind::Compaction,
            _ => protocol::DisplayKind::Tool,
        };
        let source = frozen_source.cloned().unwrap_or_else(|| {
            let mut owner = crate::factory::execution_owner(
                session
                    .file_stem()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default(),
            );
            owner.turn_id = (!turn_id.is_empty()).then(|| turn_id.to_string());
            protocol::DisplaySource {
                owner,
                history_epoch: epoch,
            }
        });
        let mut public_update = update.clone();
        if kind == "user_message" {
            public_update["content"] = json!([]);
        } else if kind == "user_message_chunk" {
            public_update["content"] = text("");
        }
        #[cfg(target_os = "macos")]
        let packed = kind == "terminal_update"
            && flavor == ProtocolFlavor::V2
            && packed_terminal::pack(&mut public_update, &self.budget);
        #[cfg(not(target_os = "macos"))]
        let packed = false;
        let acp_public = if packed { 2 } else { 1 };
        let id = chat::ProjectionJournal::public_append_id();
        let mut payload = json!({"acpPublic":acp_public,"flavor":flavor.version(),"displayId":display_id,"beforeAssistantOrdinal":before_assistant,"update":public_update});
        let prepared = self.prepare_workspace(session, &id, display_kind, &source, &payload);
        let workspace =
            if packed && matches!(prepared, Err(chat::ChatError::ContentBudgetExceeded)) {
                // The original row already owns its full value budget. Compression
                // may decline if its header cannot be prepaid in the append workspace.
                payload["acpPublic"] = json!(1);
                let data = &mut payload["update"]["output"]["data"];
                *data = Value::Null;
                *data = update["output"]["data"].clone();
                self.prepare_workspace(session, &id, display_kind, &source, &payload)
            } else {
                prepared
            }
            .map_err(workspace_error)?;
        Ok(Some(PreparedRow {
            id,
            kind: display_kind,
            source,
            payload,
            _hold: hold,
            workspace,
        }))
    }

    pub(crate) fn commit(&self, row: PreparedRow) {
        self.rows.lock().expect("journal queue").push_back(row);
    }

    pub(crate) fn append_prepared(
        &self,
        session: &Path,
        row: &PreparedRow,
    ) -> crate::AcpResult<()> {
        if consume_journal_append_fault(session) || take_text_journal_fault(session, &row.payload) {
            return Err(crate::ProtocolError::internal(
                "injected history projection failure",
            ));
        }
        chat::ProjectionJournal::open(session)
            .and_then(|journal| {
                let append = if row.payload["acpPublic"] == 2 {
                    chat::ProjectionJournal::append_packed_terminal_once_prepared
                } else {
                    chat::ProjectionJournal::append_public_once_prepared
                };
                append(
                    &journal,
                    &row.id,
                    row.kind,
                    &row.source,
                    &row.payload,
                    &row.workspace,
                )
            })
            .map_err(|error| {
                let damaged = match &error {
                    chat::ChatError::Json(error) => !error.is_io(),
                    chat::ChatError::UnsupportedSchema { .. } => true,
                    chat::ChatError::PersistenceFailed(message) => {
                        message == "projection journal damaged"
                    }
                    _ => false,
                };
                if damaged {
                    self.damaged
                        .store(true, std::sync::atomic::Ordering::Release);
                }
                crate::ProtocolError::internal("history projection persistence failed")
            })
    }

    pub(crate) fn is_damaged(&self) -> bool {
        self.damaged.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Never consume a failed row or refund its retained content.
    pub(crate) fn flush(&self, session: &Path) -> bool {
        let mut rows = self.rows.lock().expect("journal queue");
        while let Some(row) = rows.front() {
            if self.append_prepared(session, row).is_err() {
                return false;
            }
            rows.pop_front();
        }
        true
    }
}

fn workspace_error(_: chat::ChatError) -> crate::ProtocolError {
    crate::ProtocolError::internal("history append workspace budget exhausted")
}

fn take_journal_append_fault(session: &Path) -> bool {
    take_fault(journal_append_faults(), session)
}

fn take_fault(faults: &Mutex<HashMap<PathBuf, usize>>, session: &Path) -> bool {
    let mut faults = faults.lock().expect("journal append faults");
    let Some(left) = faults.get_mut(session) else {
        return false;
    };
    if *left == 0 {
        faults.remove(session);
        return false;
    }
    *left -= 1;
    if *left == 0 {
        faults.remove(session);
    }
    true
}

/// Internal association only: `turn_id` is never part of a wire update.
pub(crate) struct ReplayRecord {
    pub turn_id: Option<String>,
    pub update: Value,
    pub covered_items: Option<usize>,
    pub native: Option<Value>,
    pub display_id: Option<String>,
    pub before_assistant: Option<u64>,
}

pub(crate) fn plan_identity(
    session: &std::path::Path,
    epoch: u64,
    budget: &std::sync::Arc<protocol::ContentBudget>,
) -> crate::AcpResult<String> {
    let id = session
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    chat::ProjectionJournal::open(session)
        .and_then(|journal| {
            journal.legacy_id_reserved(
                "active-plan",
                protocol::DisplayKind::Plan,
                protocol::DisplaySource {
                    owner: crate::factory::execution_owner(id),
                    history_epoch: epoch,
                },
                budget,
            )
        })
        .map_err(|error| match error {
            chat::ChatError::ContentBudgetExceeded => {
                crate::ProtocolError::internal("history projection content budget exceeded")
            }
            _ => crate::ProtocolError::internal("plan identity persistence failed"),
        })
}

#[cfg(test)]
pub(crate) fn append(
    session: &std::path::Path,
    epoch: u64,
    flavor: ProtocolFlavor,
    turn_id: &str,
    display_id: Option<&str>,
    update: &Value,
) -> crate::AcpResult<()> {
    append_at_position(session, epoch, flavor, turn_id, display_id, update, None)
}

#[cfg(test)]
pub(crate) fn append_at_position(
    session: &std::path::Path,
    epoch: u64,
    flavor: ProtocolFlavor,
    turn_id: &str,
    display_id: Option<&str>,
    update: &Value,
    before_assistant: Option<u64>,
) -> crate::AcpResult<()> {
    let kind = update["sessionUpdate"].as_str().unwrap_or("");
    if matches!(
        kind,
        "notice"
            | "state_update"
            | "usage_update"
            | "config_option_update"
            | "current_mode_update"
            | "available_commands_update"
            | "session_info_update"
    ) {
        return Ok(());
    }
    let display_kind = match kind {
        "user_message" | "user_message_chunk" => protocol::DisplayKind::User,
        "agent_message" | "agent_message_chunk" | "agent_message_chunk_update" => {
            protocol::DisplayKind::Assistant
        }
        "agent_thought" | "agent_thought_chunk" => protocol::DisplayKind::Thought,
        "plan" | "plan_update" => protocol::DisplayKind::Plan,
        "compaction_update" | "compaction_summary_chunk" => protocol::DisplayKind::Compaction,
        _ => protocol::DisplayKind::Tool,
    };
    let journal = chat::ProjectionJournal::open(session)
        .map_err(|_| crate::ProtocolError::internal("history projection unavailable"))?;
    let id = session
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let mut owner = crate::factory::execution_owner(id);
    owner.turn_id = (!turn_id.is_empty()).then(|| turn_id.to_string());
    // Exact user blocks already live in ClientContentStore. Keep only the
    // ordering marker here; replay restores the raw blocks from that store.
    let mut public_update = update.clone();
    if kind == "user_message" {
        public_update["content"] = json!([]);
    } else if kind == "user_message_chunk" {
        public_update["content"] = text("");
    }
    if take_journal_append_fault(session) {
        return Err(crate::ProtocolError::internal(
            "injected history projection failure",
        ));
    }
    journal
        .append_public(
            display_kind,
            protocol::DisplaySource {
                owner,
                history_epoch: epoch,
            },
            json!({"acpPublic":1,"flavor":flavor.version(),"displayId":display_id,"beforeAssistantOrdinal":before_assistant,"update":public_update}),
        )
        .map(|_| ())
        .map_err(|_| crate::ProtocolError::internal("history projection persistence failed"))
}

#[cfg(all(test, target_os = "macos"))]
#[tokio::test]
async fn packed_terminal_roundtrips_actual_replay() {
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("session.jsonl");
    let budget = protocol::ContentBudget::new(100, 4 * 1024 * 1024);
    let queue = JournalQueue::new(Arc::clone(&budget));
    let raw = [0, 255, 12, 78, 0].repeat(1000);
    let original = json!({
        "sessionUpdate":"terminal_update",
        "terminalId":"terminal-probe",
        "output":{
            "data":base64::engine::general_purpose::STANDARD.encode(raw),
            "truncated":true
        }
    });
    let row = queue
        .prepare_public(
            PublicRowContext {
                session: &session,
                epoch: 0,
                flavor: ProtocolFlavor::V2,
                turn_id: "turn-probe",
                display_id: None,
                before_assistant: None,
                source: None,
            },
            &original,
        )
        .unwrap()
        .unwrap();
    assert_eq!(row.payload["acpPublic"], 2);
    assert!(row.payload["update"]["output"]["data"].is_object());
    assert!(original["output"]["data"].is_string());
    queue.append_prepared(&session, &row).unwrap();
    let (_, cap) = chat::projection_replay_bound(&session, usize::MAX).unwrap();
    let replay_from =
        |flavor, budget| snapshot_budgeted(&session, 0, flavor, cap, dir.path(), Some(budget));
    // Fund the measured stored rows and read scratch, leaving no space
    // for their much larger decoded terminal output.
    let (stored, stored_hold) = chat::ProjectionJournal::open(&session)
        .unwrap()
        .snapshot_bounded_with_packing_reserved(cap, &budget)
        .await
        .unwrap();
    assert_eq!(stored.len(), 1);
    let compact_read_peak = stored_hold.bytes() + 8192;
    drop((stored, stored_hold));
    let too_small = protocol::ContentBudget::new(100, compact_read_peak);
    assert!(replay_from(ProtocolFlavor::V2, Arc::clone(&too_small))
        .await
        .is_err());
    assert_eq!(too_small.snapshot().bytes, 0);
    let (replay, holds) = replay_from(ProtocolFlavor::V2, Arc::clone(&budget))
        .await
        .unwrap();
    assert_eq!(replay.len(), 1);
    assert_eq!(replay[0].update, original);
    assert_eq!(holds.len(), 2);
    let (v1, v1_holds) = replay_from(ProtocolFlavor::V1, Arc::clone(&budget))
        .await
        .unwrap();
    let mut has_bytes = false;
    let mut has_original = false;
    for record in v1 {
        let resource = &record.update["content"]["resource"];
        match resource["mimeType"].as_str() {
            Some("application/octet-stream") => {
                assert_eq!(resource["blob"], original["output"]["data"]);
                has_bytes = true;
            }
            Some("application/json") => {
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(resource["blob"].as_str().unwrap())
                    .unwrap();
                assert_eq!(serde_json::from_slice::<Value>(&decoded).unwrap(), original);
                has_original = true;
            }
            _ => {}
        }
    }
    assert!(has_bytes && has_original);
    drop(v1_holds);

    let mut unsuitable_budget = original.clone();
    let empty = protocol::ContentBudget::new(0, 0);
    assert!(!packed_terminal::pack(&mut unsuitable_budget, &empty));
    assert_eq!(unsuitable_budget, original);
    let mut bad = row.payload["update"].clone();
    bad["output"]["data"]["size"] = json!(5001);
    assert!(packed_terminal::unpack(&mut bad, &budget).is_err());
    let mut bad = row.payload["update"].clone();
    let mut appended = base64::engine::general_purpose::STANDARD
        .decode(bad["output"]["data"]["data"].as_str().unwrap())
        .unwrap();
    appended.push(0);
    bad["output"]["data"]["data"] =
        json!(base64::engine::general_purpose::STANDARD.encode(appended));
    assert!(packed_terminal::unpack(&mut bad, &budget).is_err());
    drop((replay, holds, row, queue));
    assert_eq!(budget.snapshot().bytes, 0);
}

#[cfg(test)]
pub(crate) async fn snapshot(
    session: &std::path::Path,
    epoch: u64,
    flavor: ProtocolFlavor,
) -> crate::AcpResult<Vec<ReplayRecord>> {
    let (_, cap) = chat::projection_replay_bound(session, usize::MAX)
        .map_err(|_| crate::ProtocolError::internal("history projection unavailable"))?;
    snapshot_bounded(session, epoch, flavor, cap, std::path::Path::new("/")).await
}

#[cfg(test)]
pub(crate) async fn snapshot_bounded(
    session: &std::path::Path,
    epoch: u64,
    flavor: ProtocolFlavor,
    cap: u64,
    cwd: &std::path::Path,
) -> crate::AcpResult<Vec<ReplayRecord>> {
    let (records, _) = snapshot_budgeted(session, epoch, flavor, cap, cwd, None).await?;
    Ok(records)
}

pub(crate) async fn snapshot_budgeted(
    session: &std::path::Path,
    epoch: u64,
    flavor: ProtocolFlavor,
    cap: u64,
    cwd: &std::path::Path,
    budget: Option<std::sync::Arc<protocol::ContentBudget>>,
) -> crate::AcpResult<(Vec<ReplayRecord>, Vec<protocol::ContentReservation>)> {
    fn projection_error(error: chat::ChatError) -> crate::ProtocolError {
        match error {
            chat::ChatError::ContentBudgetExceeded => {
                crate::ProtocolError::internal("history replay content budget exceeded")
            }
            _ => crate::ProtocolError::internal("history projection damaged"),
        }
    }
    let journal = chat::ProjectionJournal::open(session)
        .map_err(|_| crate::ProtocolError::internal("history projection unavailable"))?;
    let mut state = CrossProjection::with_cwd(cwd.to_path_buf());
    state.budget = budget;
    let rows = if let Some(budget) = &state.budget {
        let (rows, hold) = journal
            .snapshot_bounded_with_packing_reserved(cap, budget)
            .await
            .map_err(projection_error)?;
        if hold.bytes() != 0 {
            state.reservations.push(hold);
        }
        rows
    } else {
        journal
            .snapshot_bounded_with_packing(cap)
            .await
            .map_err(projection_error)?
    };
    let mut updates = Vec::new();
    let mut previous_turn = None;
    for (mut row, packing_enabled) in rows {
        if row.source.history_epoch != epoch {
            continue;
        }
        let packed = packing_enabled && row.payload["acpPublic"] == 2;
        if packed {
            if row.payload["flavor"] != ProtocolFlavor::V2.version()
                || row.payload.get("neutralCompaction").is_some()
                || row.payload.get("nativeProjection").is_some()
                || row.payload["acpTurnComplete"] == 1
            {
                return Err(crate::ProtocolError::internal(
                    "invalid packed terminal projection",
                ));
            }
            let budget = state.budget.as_ref().ok_or_else(|| {
                crate::ProtocolError::internal("packed projection requires funded replay")
            })?;
            let hold = packed_terminal::unpack(&mut row.payload["update"], budget)?;
            state.reservations.push(hold);
        }
        if let Some(neutral) = row.payload.get("neutralCompaction") {
            for update in crate::observability::neutral_compaction(neutral) {
                updates.push(ReplayRecord {
                    turn_id: row.source.owner.turn_id.clone(),
                    update,
                    covered_items: None,
                    native: None,
                    display_id: None,
                    before_assistant: None,
                });
            }
            continue;
        }
        if row.payload.get("nativeProjection").is_some() {
            updates.push(ReplayRecord {
                turn_id: row.source.owner.turn_id.clone(),
                update: Value::Null,
                covered_items: None,
                native: Some(row.payload["nativeProjection"].clone()),
                before_assistant: None,
                display_id: None,
            });
            continue;
        }
        if row.payload["acpPublic"] != 1 && !packed {
            continue;
        }
        if previous_turn != row.source.owner.turn_id {
            updates.extend(state.flush()?.into_iter().map(|update| ReplayRecord {
                turn_id: previous_turn.clone(),
                covered_items: None,
                native: None,
                before_assistant: None,
                display_id: None,
                update,
            }));
            previous_turn = row.source.owner.turn_id.clone();
        }
        let update = &row.payload["update"];
        if row.payload["acpTurnComplete"] == 1 {
            updates.extend(state.flush()?.into_iter().map(|update| ReplayRecord {
                turn_id: row.source.owner.turn_id.clone(),
                update,
                covered_items: None,
                native: None,
                before_assistant: None,
                display_id: None,
            }));
            updates.push(ReplayRecord {
                turn_id: row.source.owner.turn_id.clone(),
                update: Value::Null,
                covered_items: row.payload["nativeItems"].as_u64().map(|n| n as usize),
                native: None,
                before_assistant: None,
                display_id: None,
            });
            continue;
        }
        updates.extend(
            state
                .flush_before(update)?
                .into_iter()
                .map(|update| ReplayRecord {
                    turn_id: row.source.owner.turn_id.clone(),
                    update,
                    covered_items: None,
                    native: None,
                    before_assistant: None,
                    display_id: None,
                }),
        );
        let mut converted = Vec::new();
        if row.payload["flavor"] == flavor.version() {
            converted.push(update.clone());
        } else {
            let id = row.payload["displayId"]
                .as_str()
                .or(row.source.owner.turn_id.as_deref())
                .unwrap_or(&row.id);
            converted = state.convert(update, flavor, id)?;
        }
        updates.extend(converted.into_iter().map(|update| ReplayRecord {
            turn_id: row.source.owner.turn_id.clone(),
            covered_items: None,
            native: None,
            before_assistant: row.payload["beforeAssistantOrdinal"].as_u64(),
            display_id: if matches!(
                update["sessionUpdate"].as_str(),
                Some("plan" | "plan_update")
            ) {
                Some(row.id.clone())
            } else {
                row.payload["displayId"]
                    .as_str()
                    .or(update["messageId"].as_str())
                    .map(str::to_string)
            },
            update,
        }));
    }
    updates.extend(state.flush()?.into_iter().map(|update| ReplayRecord {
        turn_id: previous_turn.clone(),
        covered_items: None,
        native: None,
        before_assistant: None,
        display_id: None,
        update,
    }));
    Ok((updates, state.reservations))
}

#[derive(Default)]
pub(crate) struct CrossProjection {
    budget: Option<std::sync::Arc<protocol::ContentBudget>>,
    reservations: Vec<protocol::ContentReservation>,
    cwd: std::path::PathBuf,
    messages: std::collections::HashSet<String>,
    tools: std::collections::HashSet<String>,
    content: std::collections::HashMap<String, Vec<Value>>,
    pending: Vec<String>,
    terminals: std::collections::HashMap<String, String>,
    transcripts: std::collections::HashMap<String, Vec<Value>>,
}
impl CrossProjection {
    fn flush_before(&mut self, update: &Value) -> crate::AcpResult<Vec<Value>> {
        let call = match update["sessionUpdate"].as_str() {
            Some("tool_call_content_chunk") => update["toolCallId"].as_str(),
            Some("terminal_update" | "terminal_output_chunk") => update["terminalId"]
                .as_str()
                .and_then(|id| self.terminals.get(id))
                .map(String::as_str),
            _ => None,
        };
        if !self.pending.is_empty()
            && (self.pending.len() != 1 || call != self.pending.first().map(String::as_str))
        {
            self.flush()
        } else {
            Ok(Vec::new())
        }
    }
    fn mark_pending(&mut self, call: String) {
        if !self.pending.contains(&call) {
            self.pending.push(call);
        }
    }
    pub(crate) fn with_cwd(cwd: std::path::PathBuf) -> Self {
        Self {
            cwd,
            ..Default::default()
        }
    }
    fn replacement_content(&mut self, call: &str) -> crate::AcpResult<Vec<Value>> {
        if let Some(budget) = &self.budget {
            let bound = chat::projection_allocation_bound(
                &(&self.content.get(call), &self.transcripts.get(call)),
                budget.snapshot().max_bytes,
            );
            self.reservations
                .push(budget.try_reserve(1, bound).map_err(|_| {
                    crate::ProtocolError::internal("history replay content budget exceeded")
                })?);
        }
        let mut content = self.content.get(call).cloned().unwrap_or_default();
        content.extend(self.transcripts.get(call).cloned().unwrap_or_default());
        Ok(content)
    }
    pub(crate) fn flush(&mut self) -> crate::AcpResult<Vec<Value>> {
        let mut updates = Vec::new();
        for call in std::mem::take(&mut self.pending) {
            let content = self.replacement_content(&call)?;
            updates.push(
                json!({"sessionUpdate":"tool_call_update","toolCallId":call,"content":content}),
            );
        }
        Ok(updates)
    }
    pub(crate) fn convert(
        &mut self,
        update: &Value,
        target: ProtocolFlavor,
        id: &str,
    ) -> crate::AcpResult<Vec<Value>> {
        let kind = update["sessionUpdate"].as_str().unwrap_or_default();
        match kind {
            "user_message" | "agent_message" | "agent_thought" => {
                let role = if kind == "user_message" {
                    "user"
                } else if kind == "agent_thought" {
                    "thought"
                } else {
                    "agent"
                };
                let blocks = update["content"].as_array().cloned().unwrap_or_default();
                Ok(message(
                    target,
                    role,
                    update["messageId"].as_str().unwrap_or(id),
                    blocks,
                ))
            }
            "user_message_chunk" | "agent_message_chunk" | "agent_thought_chunk" => {
                if target == ProtocolFlavor::V1 {
                    return Ok(vec![update.clone()]);
                }
                let role = if kind == "user_message_chunk" {
                    "user"
                } else if kind == "agent_thought_chunk" {
                    "thought"
                } else {
                    "agent"
                };
                if self.messages.insert(id.to_string()) {
                    Ok(message(target, role, id, vec![update["content"].clone()]))
                } else {
                    Ok(vec![
                        json!({"sessionUpdate":kind,"messageId":id,"content":update["content"]}),
                    ])
                }
            }
            "tool_call" | "tool_call_update" => {
                let mut value = update.clone();
                let object = value.as_object_mut().ok_or_else(|| {
                    crate::ProtocolError::internal("invalid persisted tool update")
                })?;
                let call = update["toolCallId"].as_str().unwrap_or_default();
                let name = if target == ProtocolFlavor::V2 {
                    "tool_call_update"
                } else if self.tools.insert(call.to_string()) {
                    "tool_call"
                } else {
                    "tool_call_update"
                };
                object.insert("sessionUpdate".into(), json!(name));
                if name == "tool_call" {
                    object.entry("title").or_insert(json!("Historical tool"));
                    object.entry("kind").or_insert(json!("other"));
                    object.entry("status").or_insert(json!("pending"));
                }
                if let Some(content) = update["content"].as_array() {
                    if target == ProtocolFlavor::V1 {
                        for item in content {
                            if item["type"] == "terminal" {
                                if let Some(terminal) = item["terminalId"].as_str() {
                                    self.terminals
                                        .insert(terminal.to_string(), call.to_string());
                                }
                            }
                        }
                    }
                    let content = convert_tool_content(content, target, &self.cwd);
                    if !self.transcripts.contains_key(call) {
                        self.pending.retain(|pending| pending != call);
                    }
                    self.content.insert(call.to_string(), content.clone());
                    let content = if self.transcripts.contains_key(call) {
                        self.replacement_content(call)?
                    } else {
                        content
                    };
                    object.insert("content".into(), Value::Array(content));
                }
                Ok(vec![value])
            }
            "tool_call_content_chunk" => {
                let call = update["toolCallId"].as_str().unwrap_or_default();
                let items = self.content.entry(call.to_string()).or_default();
                items.extend(convert_tool_content(
                    &[update["content"].clone()],
                    target,
                    &self.cwd,
                ));
                self.mark_pending(call.to_string());
                Ok(Vec::new())
            }
            "plan" => Ok(vec![
                json!({"sessionUpdate":"plan_update","plan":{"type":"items","planId":id,"entries":update["entries"]}}),
            ]),
            "plan_update" => {
                if target == ProtocolFlavor::V2 {
                    return Ok(vec![update.clone()]);
                }
                if update["plan"]["type"] == "items" {
                    let mut entries = update["plan"]["entries"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    for entry in &mut entries {
                        if entry["status"] == "cancelled" {
                            entry["status"] = json!("pending");
                        }
                    }
                    Ok(vec![json!({"sessionUpdate":"plan","entries":entries})])
                } else {
                    let content = if update["plan"]["type"] == "markdown" {
                        format!(
                            "Historical plan view (markdown):\n{}",
                            update["plan"]["content"].as_str().unwrap_or_default()
                        )
                    } else {
                        format!(
                            "Historical plan file reference: {}",
                            update["plan"]["uri"].as_str().unwrap_or_default()
                        )
                    };
                    Ok(vec![
                        json!({"sessionUpdate":"plan","entries":[{"content":content,"priority":"medium","status":"pending"}]}),
                    ])
                }
            }
            "terminal_update" | "terminal_output_chunk" => {
                if target == ProtocolFlavor::V2 {
                    return Ok(vec![update.clone()]);
                }
                let terminal = update["terminalId"].as_str().unwrap_or_default();
                let data = if kind == "terminal_output_chunk" {
                    update["data"].as_str()
                } else {
                    update["output"]["data"].as_str()
                };
                let mut blocks = vec![text(if kind == "terminal_output_chunk" {
                    "Historical terminal transcript: append bytes"
                } else {
                    "Historical terminal transcript: replacement snapshot / state"
                })];
                if let Some(data) = data {
                    blocks.push(json!({"type":"resource","resource":{"uri":format!("acp-history:terminal/{id}/bytes"),"mimeType":"application/octet-stream","blob":data}}));
                }
                blocks.push(opaque_history(update, id));
                if let Some(call) = self.terminals.get(terminal).cloned() {
                    self.transcripts.entry(call.clone()).or_default().extend(
                        blocks
                            .into_iter()
                            .map(|content| json!({"type":"content","content":content})),
                    );
                    self.mark_pending(call);
                    Ok(Vec::new())
                } else {
                    Ok(message(target, "agent", id, blocks))
                }
            }
            "compaction_update" | "compaction_summary_chunk" => Ok(vec![update.clone()]),
            _ => Ok(message(
                target,
                "agent",
                id,
                vec![
                    text("Historical update retained as an opaque attachment"),
                    opaque_history(update, id),
                ],
            )),
        }
    }
}

fn opaque_history(update: &Value, id: &str) -> Value {
    json!({"type":"resource","resource":{"uri":format!("acp-history:update/{id}"),"mimeType":"application/json","blob":base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(update).unwrap_or_default())}})
}

fn convert_tool_content(
    content: &[Value],
    target: ProtocolFlavor,
    cwd: &std::path::Path,
) -> Vec<Value> {
    let mut result = Vec::new();
    for item in content {
        if target == ProtocolFlavor::V1 && item["type"] == "terminal" {
            continue;
        }
        if item["type"] != "diff" {
            result.push(item.clone());
            continue;
        }
        if target == ProtocolFlavor::V2 && item.get("changes").is_none() {
            let source_path = std::path::Path::new(item["path"].as_str().unwrap_or_default());
            let absolute = if source_path.is_absolute() {
                source_path.to_path_buf()
            } else {
                cwd.join(source_path)
            };
            let path = absolute.to_string_lossy();
            let old = item["oldText"].as_str();
            let new = item["newText"].as_str().unwrap_or_default();
            let mut patch = format!(
                "diff --git a/{path} b/{path}\n--- {}\n+++ b/{path}\n@@ -1,{} +1,{} @@\n",
                if old.is_some() {
                    format!("a/{path}")
                } else {
                    "/dev/null".into()
                },
                old.unwrap_or_default().lines().count(),
                new.lines().count()
            );
            for line in old.unwrap_or_default().lines() {
                patch.push('-');
                patch.push_str(line);
                patch.push('\n');
            }
            for line in new.lines() {
                patch.push('+');
                patch.push_str(line);
                patch.push('\n');
            }
            result.push(json!({"type":"diff","changes":[{"operation":if old.is_some(){"modify"}else{"add"},"path":path,"fileType":"text"}],"patch":{"format":"git_patch","text":patch}}));
        } else if target == ProtocolFlavor::V1 && item.get("changes").is_some() {
            let patch = item["patch"]["text"].as_str().unwrap_or_default();
            let sections: Vec<_> = patch
                .split("diff --git ")
                .filter(|part| !part.is_empty())
                .collect();
            if let Some(changes) = item["changes"].as_array() {
                for (index, change) in changes.iter().enumerate() {
                    let path = change
                        .get("path")
                        .or_else(|| change.get("newPath"))
                        .cloned()
                        .unwrap_or(Value::String("unknown".into()));
                    let mut old = String::new();
                    let mut new = String::new();
                    for line in sections.get(index).copied().unwrap_or_default().lines() {
                        if line.starts_with("---") || line.starts_with("+++") {
                            continue;
                        }
                        if let Some(text) = line.strip_prefix('-') {
                            old.push_str(text);
                            old.push('\n');
                        } else if let Some(text) = line.strip_prefix('+') {
                            new.push_str(text);
                            new.push('\n');
                        } else if let Some(text) = line.strip_prefix(' ') {
                            old.push_str(text);
                            old.push('\n');
                            new.push_str(text);
                            new.push('\n');
                        }
                    }
                    result.push(json!({"type":"diff","path":path,"oldText":old,"newText":new}));
                }
            }
            if !patch.is_empty() {
                result.push(json!({"type":"content","content":text(patch)}));
            }
        } else {
            result.push(item.clone());
        }
    }
    result
}

pub(crate) fn message(
    flavor: ProtocolFlavor,
    kind: &str,
    id: &str,
    blocks: Vec<Value>,
) -> Vec<Value> {
    match flavor {
        ProtocolFlavor::V1 => blocks.into_iter().map(|content| json!({"sessionUpdate":match kind {"user"=>"user_message_chunk","thought"=>"agent_thought_chunk",_=>"agent_message_chunk"},"content":content,"messageId":id})).collect(),
        ProtocolFlavor::V2 => vec![json!({"sessionUpdate":match kind {"user"=>"user_message","thought"=>"agent_thought",_=>"agent_message"},"messageId":id,"content":blocks})],
    }
}

pub(crate) fn text(text: &str) -> Value {
    json!({"type":"text","text":text})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn journal_queue_keeps_failed_suffix_and_reservations_until_retry() {
        struct ClearTextFault(PathBuf);
        impl Drop for ClearTextFault {
            fn drop(&mut self) {
                fail_journal_appends_with_text(&self.0, String::new(), 0);
            }
        }

        let home = tempfile::tempdir().expect("temporary session");
        let session = home.path().join("queue-prefix.jsonl");
        let budget = protocol::ContentBudget::new(32, 4 * 1024 * 1024);
        let baseline = budget.snapshot();
        let journal = chat::ProjectionJournal::open(&session).expect("journal");
        let queue = JournalQueue::new(budget.clone());
        let markers = ["queue-first", "queue-second-fault", "queue-third"];
        let mut ids = Vec::new();
        let mut holds = Vec::new();

        for marker in markers {
            let update = json!({"sessionUpdate":"agent_message_chunk","content":text(marker)});
            let row = queue
                .prepare_public(
                    PublicRowContext {
                        session: &session,
                        epoch: 0,
                        flavor: ProtocolFlavor::V1,
                        turn_id: "queue-prefix-turn",
                        display_id: Some("queue-prefix-display"),
                        before_assistant: None,
                        source: None,
                    },
                    &update,
                )
                .expect("prepare paid row")
                .expect("ordinary public update is journalled");
            assert!(row._hold.belongs_to(&budget));
            ids.push(row.id.clone());
            holds.push((row._hold.items(), row._hold.bytes()));
            queue.commit(row);
        }
        assert_eq!(
            ids.iter().collect::<std::collections::HashSet<_>>().len(),
            3
        );
        assert!(holds.iter().all(|(items, bytes)| *items > 0 && *bytes > 0));

        let (workspace_owner, scanner_before) = {
            let rows = queue.rows.lock().expect("journal queue");
            assert_eq!(rows.len(), 3);
            let owner = std::sync::Arc::clone(&rows[0].workspace);
            for row in rows.iter() {
                assert!(std::sync::Arc::ptr_eq(&row.workspace, &owner));
            }
            assert_eq!(
                rows.iter().map(|row| row.id.clone()).collect::<Vec<_>>(),
                ids
            );
            let reserved = owner.lock().expect("append workspace").reserved_bytes();
            (owner, reserved)
        };
        let before = budget.snapshot();
        let workspace_items = before
            .items
            .checked_sub(holds.iter().map(|(items, _)| items).sum::<usize>())
            .expect("row items belong to the measured budget");
        assert!(workspace_items > baseline.items);
        assert_eq!(
            before.bytes,
            baseline.bytes + holds.iter().map(|(_, bytes)| bytes).sum::<usize>() + scanner_before
        );

        fail_journal_appends_with_text(&session, markers[1].to_string(), 1);
        let _fault_reset = ClearTextFault(session.clone());
        assert!(!queue.flush(&session), "the second row must fail once");
        assert!(
            !text_journal_faults()
                .lock()
                .expect("text journal faults")
                .contains_key(&session),
            "the targeted fault must actually be consumed"
        );

        let first_snapshot = journal.snapshot().await.expect("first snapshot");
        assert_eq!(first_snapshot.len(), 1);
        assert_eq!(first_snapshot[0].id, ids[0]);
        assert_eq!(
            first_snapshot[0].payload["update"]["content"]["text"],
            markers[0]
        );

        let scanner_after = {
            let rows = queue.rows.lock().expect("journal queue");
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].id, ids[1]);
            assert_eq!(rows[1].id, ids[2]);
            assert_eq!((rows[0]._hold.items(), rows[0]._hold.bytes()), holds[1]);
            assert_eq!((rows[1]._hold.items(), rows[1]._hold.bytes()), holds[2]);
            assert!(rows[0]._hold.belongs_to(&budget));
            assert!(rows[1]._hold.belongs_to(&budget));
            for row in rows.iter() {
                assert!(std::sync::Arc::ptr_eq(&row.workspace, &workspace_owner));
            }
            let reserved = rows[0]
                .workspace
                .lock()
                .expect("append workspace")
                .reserved_bytes();
            reserved
        };
        let after_failure = budget.snapshot();
        assert_eq!(after_failure.items + holds[0].0, before.items);
        assert_eq!(
            after_failure.bytes,
            baseline.bytes + holds[1].1 + holds[2].1 + scanner_after
        );

        assert!(
            queue.flush(&session),
            "the retained suffix must be retryable"
        );
        assert!(queue.rows.lock().expect("journal queue").is_empty());
        let completed = journal.snapshot().await.expect("completed snapshot");
        assert_eq!(
            completed
                .iter()
                .map(|row| row.id.clone())
                .collect::<Vec<_>>(),
            ids
        );
        for (row, marker) in completed.iter().zip(markers) {
            assert_eq!(row.payload["update"]["content"]["text"], marker);
        }
        assert!(queue.flush(&session), "an empty retry remains successful");
        assert_eq!(
            journal.snapshot().await.expect("repeat snapshot"),
            completed
        );
        let retained_bytes = workspace_owner
            .lock()
            .expect("external scanner owner")
            .reserved_bytes();
        let after_queue = budget.snapshot();
        assert!(retained_bytes > 0);
        assert_eq!(after_queue.items, workspace_items);
        assert_eq!(after_queue.bytes, baseline.bytes + retained_bytes);
        drop(queue);
        assert_eq!(budget.snapshot(), after_queue);
        drop(workspace_owner);
        let after_owner = budget.snapshot();
        assert_eq!(after_owner.items, baseline.items);
        assert_eq!(after_owner.bytes, baseline.bytes);
    }
    #[tokio::test]
    async fn interleaved_tool_chunks_flush_in_source_order_before_later_content() {
        let home = tempfile::tempdir().unwrap();
        let session = home.path().join("session.jsonl");
        for update in [
            json!({"sessionUpdate":"tool_call_update","toolCallId":"z","title":"Z"}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"a","title":"A"}),
            json!({"sessionUpdate":"tool_call_content_chunk","toolCallId":"z","content":{"type":"content","content":text("z-first")}}),
            json!({"sessionUpdate":"tool_call_content_chunk","toolCallId":"a","content":{"type":"content","content":text("a-middle")}}),
            json!({"sessionUpdate":"tool_call_content_chunk","toolCallId":"z","content":{"type":"content","content":text("z-last")}}),
            json!({"sessionUpdate":"agent_message","messageId":"later","content":[text("later-message")]}),
        ] {
            append(&session, 0, ProtocolFlavor::V2, "turn", None, &update).unwrap();
        }
        let updates = snapshot(&session, 0, ProtocolFlavor::V1).await.unwrap();
        let chunks = updates
            .iter()
            .filter_map(|record| {
                record.update["content"].as_array().map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item["content"]["text"].as_str())
                        .next_back()
                        .unwrap_or_default()
                        .to_string()
                })
            })
            .collect::<Vec<_>>();
        assert_eq!(chunks, vec!["z-first", "a-middle", "z-last"]);
        let mut client = std::collections::HashMap::new();
        for record in &updates {
            if let Some(content) = record.update["content"].as_array() {
                client.insert(
                    record.update["toolCallId"].as_str().unwrap().to_string(),
                    content.clone(),
                );
            }
        }
        let final_z = client["z"]
            .iter()
            .filter_map(|item| item["content"]["text"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            final_z,
            vec!["z-first", "z-last"],
            "v1 content replaces the complete previous tool content"
        );
        assert_eq!(
            updates.last().unwrap().update["content"]["text"],
            "later-message"
        );
    }
    #[tokio::test]
    async fn replacement_fold_keeps_terminal_bytes_across_interleaved_flushes() {
        let home = tempfile::tempdir().unwrap();
        let session = home.path().join("session.jsonl");
        let first = base64::engine::general_purpose::STANDARD.encode([0, 255, 128]);
        let last = base64::engine::general_purpose::STANDARD.encode([254, 0, 10]);
        for update in [
            json!({"sessionUpdate":"tool_call_update","toolCallId":"z","title":"terminal","content":[{"type":"terminal","terminalId":"term"}]}),
            json!({"sessionUpdate":"terminal_update","terminalId":"term","output":{"data":first}}),
            json!({"sessionUpdate":"agent_message","messageId":"between","content":[text("between")]}),
            json!({"sessionUpdate":"terminal_output_chunk","terminalId":"term","data":last}),
            json!({"sessionUpdate":"plan_update","plan":{"type":"markdown","planId":"p","content":"plan"}}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"z","status":"completed","content":[{"type":"content","content":text("final source content")}]}),
        ] {
            append(&session, 0, ProtocolFlavor::V2, "turn", None, &update).unwrap();
        }
        let replay = snapshot(&session, 0, ProtocolFlavor::V1).await.unwrap();
        let mut final_content = vec![];
        let mut terminal_before_message = false;
        for record in replay {
            let known: agent_client_protocol::schema::v1::SessionUpdate =
                serde_json::from_value(record.update.clone()).unwrap();
            if record.update["toolCallId"] == "z" {
                assert!(matches!(
                    known,
                    agent_client_protocol::schema::v1::SessionUpdate::ToolCall(_)
                        | agent_client_protocol::schema::v1::SessionUpdate::ToolCallUpdate(_)
                ));
                if let Some(content) = record.update["content"].as_array() {
                    final_content = content.clone();
                }
            }
            if record.update["sessionUpdate"] == "agent_message_chunk" {
                terminal_before_message = final_content
                    .iter()
                    .any(|item| item["content"]["resource"]["blob"] == first);
            }
        }
        assert!(terminal_before_message);
        let blobs = final_content
            .iter()
            .filter_map(|item| item["content"]["resource"]["blob"].as_str())
            .collect::<Vec<_>>();
        assert!(
            blobs.contains(&first.as_str()) && blobs.contains(&last.as_str()),
            "replacement fold must keep all binary transcript segments: {final_content:?}"
        );
        assert!(final_content
            .iter()
            .any(|item| item["content"]["text"] == "final source content"));
    }

    #[test]
    fn cumulative_replacement_copies_reserve_before_cloning_and_return_budget() {
        let budget = protocol::ContentBudget::new(32, 12000);
        {
            let mut cross = CrossProjection {
                budget: Some(budget.clone()),
                ..Default::default()
            };
            cross.content.insert(
                "z".into(),
                vec![json!({"type":"content","content":text(&"x".repeat(1000))})],
            );
            cross.mark_pending("z".into());
            assert!(cross.flush().is_ok());
            let reserved = budget.snapshot().bytes;
            assert!(reserved > 0);
            cross.mark_pending("z".into());
            let _ = cross.flush();
            cross.mark_pending("z".into());
            assert!(
                cross.flush().is_err(),
                "repeated cumulative copies cannot evade shared budget"
            );
        }
        assert_eq!(budget.snapshot().bytes, 0);
    }
    #[tokio::test]
    async fn terminal_plan_and_future_history_use_known_v1_attachments_without_execution() {
        let home = tempfile::tempdir().unwrap();
        let session = home.path().join("session.jsonl");
        let snapshot = base64::engine::general_purpose::STANDARD.encode([0, 255, 27, 128]);
        let chunk = base64::engine::general_purpose::STANDARD.encode([254, 10, 0]);
        let records = vec![
            json!({"sessionUpdate":"tool_call_update","toolCallId":"tool","title":"bash","content":[{"type":"terminal","terminalId":"closed-terminal"}]}),
            json!({"sessionUpdate":"terminal_update","terminalId":"closed-terminal","output":{"data":snapshot}}),
            json!({"sessionUpdate":"terminal_output_chunk","terminalId":"closed-terminal","data":chunk}),
            json!({"sessionUpdate":"plan_update","plan":{"type":"markdown","planId":"stable-plan","content":"# Historical **plan**"}}),
            json!({"sessionUpdate":"plan_update","plan":{"type":"file","planId":"stable-plan","uri":"file:///never-read-private-plan.md"}}),
            json!({"sessionUpdate":"_future_update","payload":{"retain":"opaque"}}),
        ];
        for update in &records {
            append(&session, 0, ProtocolFlavor::V2, "turn", None, update).unwrap();
        }
        let native = snapshot_bounded(
            &session,
            0,
            ProtocolFlavor::V2,
            chat::projection_replay_bound(&session, usize::MAX)
                .unwrap()
                .1,
            std::path::Path::new("/"),
        )
        .await
        .unwrap();
        assert_eq!(
            native
                .iter()
                .map(|record| record.update.clone())
                .collect::<Vec<_>>(),
            records
        );
        let replay = snapshot_bounded(
            &session,
            0,
            ProtocolFlavor::V1,
            chat::projection_replay_bound(&session, usize::MAX)
                .unwrap()
                .1,
            std::path::Path::new("/"),
        )
        .await
        .unwrap();
        let mut blobs = Vec::new();
        let mut opaque = Vec::new();
        let mut plan_count = 0;
        for record in replay {
            fn collect(value: &Value, opaque: &mut Vec<Value>) {
                if value["mimeType"] == "application/json" {
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(value["blob"].as_str().unwrap())
                        .unwrap();
                    opaque.push(serde_json::from_slice(&bytes).unwrap());
                }
                match value {
                    Value::Object(map) => {
                        for value in map.values() {
                            collect(value, opaque);
                        }
                    }
                    Value::Array(items) => {
                        for value in items {
                            collect(value, opaque);
                        }
                    }
                    _ => {}
                }
            }
            collect(&record.update, &mut opaque);
            let typed: agent_client_protocol::schema::v1::SessionUpdate =
                serde_json::from_value(record.update.clone()).unwrap();
            match typed {
                agent_client_protocol::schema::v1::SessionUpdate::ToolCall(_)
                | agent_client_protocol::schema::v1::SessionUpdate::ToolCallUpdate(_)
                | agent_client_protocol::schema::v1::SessionUpdate::AgentMessageChunk(_) => {}
                agent_client_protocol::schema::v1::SessionUpdate::Plan(_) => plan_count += 1,
                _ => panic!("unexpected target variant"),
            }
            assert!(!record.update.to_string().contains("\"type\":\"terminal\""));
            if let Some(contents) = record.update["content"].as_array() {
                for item in contents {
                    if item["content"]["resource"]["mimeType"] == "application/octet-stream" {
                        blobs.push(
                            item["content"]["resource"]["blob"]
                                .as_str()
                                .unwrap()
                                .to_string(),
                        );
                    }
                }
            }
        }
        assert_eq!(plan_count, 2);
        let order = snapshot_bounded(
            &session,
            0,
            ProtocolFlavor::V1,
            chat::projection_replay_bound(&session, usize::MAX)
                .unwrap()
                .1,
            std::path::Path::new("/"),
        )
        .await
        .unwrap();
        let transcript = order
            .iter()
            .position(|row| row.update.to_string().contains("application/octet-stream"))
            .unwrap();
        let plan = order
            .iter()
            .position(|row| row.update["sessionUpdate"] == "plan")
            .unwrap();
        assert!(transcript < plan, "terminal bytes must precede later plans");
        assert!(opaque.contains(records.last().unwrap()));
        assert_eq!(blobs, vec![snapshot, chunk]);
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&blobs[0])
                .unwrap(),
            [0, 255, 27, 128]
        );
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&blobs[1])
                .unwrap(),
            [254, 10, 0]
        );
    }
    #[tokio::test]
    async fn v2_tool_chunks_coalesce_once_for_v1_without_losing_final_content() {
        let home = tempfile::tempdir().unwrap();
        let session = home.path().join("session.jsonl");
        for update in [
            json!({"sessionUpdate":"tool_call_update","toolCallId":"stable","title":"Tool"}),
            json!({"sessionUpdate":"tool_call_content_chunk","toolCallId":"stable","content":{"type":"content","content":text("first")}}),
            json!({"sessionUpdate":"tool_call_content_chunk","toolCallId":"stable","content":{"type":"content","content":text("second")}}),
        ] {
            append(&session, 0, ProtocolFlavor::V2, "turn", None, &update).unwrap();
        }
        let updates = snapshot(&session, 0, ProtocolFlavor::V1).await.unwrap();
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0].update["sessionUpdate"], "tool_call");
        assert_eq!(updates[1].update["content"].as_array().unwrap().len(), 2);
        assert_eq!(updates[1].update["content"][0]["content"]["text"], "first");
        assert_eq!(updates[1].update["content"][1]["content"]["text"], "second");
        for update in updates {
            let typed = serde_json::from_value::<agent_client_protocol::schema::v1::SessionUpdate>(
                update.update,
            )
            .unwrap();
            assert!(matches!(
                typed,
                agent_client_protocol::schema::v1::SessionUpdate::ToolCall(_)
                    | agent_client_protocol::schema::v1::SessionUpdate::ToolCallUpdate(_)
            ));
        }
    }
    #[tokio::test]
    async fn split_v1_chunks_reuse_persisted_display_identity_after_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        for text in ["first", "second"] {
            append(
                &session,
                0,
                ProtocolFlavor::V1,
                "turn",
                Some("assistant-stable"),
                &json!({"sessionUpdate":"agent_message_chunk","content":super::text(text)}),
            )
            .unwrap();
        }
        let updates = snapshot(&session, 0, ProtocolFlavor::V2).await.unwrap();
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0].update["sessionUpdate"], "agent_message");
        assert_eq!(updates[1].update["sessionUpdate"], "agent_message_chunk");
        assert!(updates
            .iter()
            .all(|u| u.update["messageId"] == "assistant-stable"));
        for update in updates {
            serde_json::from_value::<agent_client_protocol::schema::v2::SessionUpdate>(
                update.update,
            )
            .unwrap();
        }
    }
    #[test]
    fn cross_protocol_diff_content_uses_each_wire_schema_and_absolute_paths() {
        let mut cross = CrossProjection::with_cwd("/workspace".into());
        let input = json!({"sessionUpdate":"tool_call","toolCallId":"tool-stable","title":"edit","kind":"edit","status":"completed","content":[{"type":"diff","path":"src/main.rs","oldText":"old\n","newText":"new\n"}]});
        let converted = cross
            .convert(&input, ProtocolFlavor::V2, "display")
            .unwrap()
            .remove(0);
        let typed: agent_client_protocol::schema::v2::SessionUpdate =
            serde_json::from_value(converted.clone()).unwrap();
        assert!(matches!(
            &typed,
            agent_client_protocol::schema::v2::SessionUpdate::ToolCallUpdate(_)
        ));
        let wire = serde_json::to_value(typed).unwrap();
        assert_eq!(
            wire["content"][0]["changes"][0]["path"],
            "/workspace/src/main.rs"
        );
        assert_eq!(wire["content"][0]["patch"]["format"], "git_patch");
        let reverse = CrossProjection::default()
            .convert(&converted, ProtocolFlavor::V1, "display")
            .unwrap()
            .remove(0);
        let typed: agent_client_protocol::schema::v1::SessionUpdate =
            serde_json::from_value(reverse).unwrap();
        let wire = serde_json::to_value(typed).unwrap();
        assert_eq!(wire["content"][0]["path"], "/workspace/src/main.rs");
        assert_eq!(wire["content"][0]["oldText"], "old\n");
        assert_eq!(wire["content"][0]["newText"], "new\n");
    }
    #[tokio::test]
    async fn projection_epochs_filter_notices_and_preserve_compaction_across_versions() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        append(
            &session,
            0,
            ProtocolFlavor::V1,
            "",
            None,
            &json!({"sessionUpdate":"agent_message_chunk","content":text("obsolete")}),
        )
        .unwrap();
        append(
            &session,
            1,
            ProtocolFlavor::V1,
            "",
            None,
            &json!({"sessionUpdate":"notice","title":"transient"}),
        )
        .unwrap();
        let compact = json!({"sessionUpdate":"compaction_update","compactionId":"compact-stable","status":"completed"});
        append(&session, 1, ProtocolFlavor::V1, "", None, &compact).unwrap();
        let summary = json!({"sessionUpdate":"compaction_summary_chunk","compactionId":"compact-stable","content":text("safe-summary")});
        append(&session, 1, ProtocolFlavor::V1, "", None, &summary).unwrap();
        assert_eq!(
            snapshot(&session, 1, ProtocolFlavor::V2)
                .await
                .unwrap()
                .into_iter()
                .map(|row| row.update)
                .collect::<Vec<_>>(),
            vec![compact, summary]
        );
    }
}
