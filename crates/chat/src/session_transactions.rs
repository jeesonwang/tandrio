//! Durable deletion intent and prepare/publish boundaries for session copies.
use crate::{
    ChatError, ChatResult, SessionCatalog, SessionDescriptor, SessionStorageLayout,
    SessionWriteLease,
};
use protocol::{ConversationItem, ImageRef};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Owns the actual stable writer locks until cleanup and intent retirement finish.
pub struct DeleteGuard {
    path: PathBuf,
    _root: std::sync::Arc<SessionWriteLease>,
    children: Option<Vec<SessionWriteLease>>,
}
impl std::fmt::Debug for DeleteGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeleteGuard")
            .field("path", &self.path)
            .field("descendant_count", &self.children.as_ref().map(Vec::len))
            .finish()
    }
}
impl DeleteGuard {
    /// Prepare deletion of the exact history selected by a filesystem picker.
    /// The history may predate the session catalog.
    pub fn prepare_at_path(path: &Path) -> ChatResult<Self> {
        Self::prepare_existing_at_path(path)?
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound).into())
    }

    fn prepare_existing_at_path(path: &Path) -> ChatResult<Option<Self>> {
        let id = history_filename_id(path)?;
        let lease = SessionWriteLease::acquire(path)?;
        match validate_source(path, id, true) {
            Err(ChatError::Io(error))
                if error.kind() == std::io::ErrorKind::NotFound
                    && !session_deletion_pending(path) =>
            {
                return Ok(None);
            }
            other => other?,
        }
        Self::prepare_locked(lease, id).map(Some)
    }

    fn prepare_locked(lease: SessionWriteLease, id: &str) -> ChatResult<Self> {
        let path = lease.session_path();
        let children = lock_descendant_writers(path)?;
        write_intent(path, "delete", id)?;
        Ok(Self::with_descendant_locks(lease, children))
    }

    fn with_descendant_locks(lease: SessionWriteLease, children: Vec<SessionWriteLease>) -> Self {
        Self {
            path: lease.session_path().to_path_buf(),
            _root: std::sync::Arc::new(lease),
            children: Some(children),
        }
    }

    pub(crate) fn from_writer(root: std::sync::Arc<SessionWriteLease>) -> Self {
        Self {
            path: root.session_path().to_path_buf(),
            _root: root,
            children: None,
        }
    }
    /// Call after resident descendants have joined; root recovery remains fenced.
    pub fn lock_descendants(&mut self) -> ChatResult<()> {
        if self.children.is_none() {
            self.children = Some(lock_descendant_writers(&self.path)?);
        }
        Ok(())
    }
    pub async fn finish(&mut self) -> ChatResult<()> {
        self.lock_descendants()?;
        finish_delete(&self.path).await
    }
}

fn history_filename_id(path: &Path) -> ChatResult<&str> {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".jsonl"))
        .filter(|id| Uuid::parse_str(id).is_ok())
        .ok_or_else(|| invalid("invalid session history path"))
}

/// Delete the history at an exact path. An already-deleted history returns
/// `false` after checking for an unfinished transaction under the writer lock.
pub async fn delete_history_at_path(path: PathBuf) -> ChatResult<bool> {
    finish_prepared_delete(move || DeleteGuard::prepare_existing_at_path(&path)).await
}

/// Retry delete intents in the history directory. A live writer is left alone,
/// and one failed transaction does not prevent trying the remaining entries.
pub async fn recover_history_deletions(dir: &Path) -> ChatResult<()> {
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut first_error = None;
    while let Some(entry) = entries.next_entry().await? {
        if !entry
            .file_name()
            .to_string_lossy()
            .ends_with(".delete-intent")
        {
            continue;
        }
        if let Err(error) = recover_delete_intent(entry.path(), None).await {
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

async fn recover_delete_intent(marker: PathBuf, namespace: Option<String>) -> ChatResult<bool> {
    finish_prepared_delete(move || prepare_delete_recovery(&marker, namespace.as_deref())).await
}

async fn finish_prepared_delete(
    prepare: impl FnOnce() -> ChatResult<Option<DeleteGuard>> + Send + 'static,
) -> ChatResult<bool> {
    let prepared = tokio::task::spawn_blocking(prepare)
        .await
        .map_err(|error| ChatError::PersistenceFailed(error.to_string()))??;
    match prepared {
        Some(mut guard) => {
            guard.finish().await?;
            Ok(true)
        }
        None => Ok(false),
    }
}

fn prepare_delete_recovery(
    marker: &Path,
    namespace: Option<&str>,
) -> ChatResult<Option<DeleteGuard>> {
    let path = marker.with_extension("");
    let id = history_filename_id(&path)?;
    if marker != intent_path(&path, "delete") {
        return Err(invalid("invalid session transaction identity"));
    }
    let lease = match SessionWriteLease::acquire(&path) {
        Ok(lease) => lease,
        Err(ChatError::WriterActive) => return Ok(None),
        Err(error) => return Err(error),
    };
    // The earlier directory read may be stale if a concurrent delete has
    // already retired the intent. Only the marker read under the lock counts.
    let intent = match read_intent(marker) {
        Ok(intent) => intent,
        Err(ChatError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None)
        }
        Err(error) => return Err(error),
    };
    if namespace.is_some_and(|ns| intent.namespace.as_deref() != Some(ns)) {
        return Ok(None);
    }
    if intent.version != 1 || intent.kind != "delete" || intent.session_id != id {
        return Err(invalid("invalid session transaction identity"));
    }
    let children = match lock_descendant_writers(&path) {
        Ok(children) => children,
        Err(ChatError::WriterActive) => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(Some(DeleteGuard::with_descendant_locks(lease, children)))
}

async fn finish_delete(path: &Path) -> ChatResult<()> {
    crate::persist::remove_session_artifacts(path).await?;
    sync_parent(path)?;
    retire_intent(path, "delete")
}

pub struct ForkedSession {
    pub id: String,
    pub path: PathBuf,
    pub display_ids: BTreeMap<String, String>,
    pub child_ids: BTreeMap<String, String>,
    pub identity_map: BTreeMap<ForkIdentityKey, String>,
    pub native_sessions: Vec<ForkNativeIdentity>,
    _content: Option<protocol::ContentReservation>,
}
/// Identity strings only have meaning inside their owner and kind domain.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ForkIdentityKey {
    pub history_path: PathBuf,
    pub session: String,
    pub executor: Option<String>,
    pub epoch: u64,
    pub turn: Option<String>,
    pub kind: ForkIdentityKind,
    pub display_kind: Option<String>,
    pub id: String,
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ForkIdentityKind {
    Display,
    Turn,
    Child,
    NativeSession,
    ManagerAgent,
    Executor,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ForkNativeIdentity {
    pub source_path: PathBuf,
    pub target_path: PathBuf,
    pub source_native: String,
    pub target_native: String,
    pub source_parent: Option<String>,
    pub target_parent: Option<String>,
    pub source_agent: Option<String>,
    pub target_agent: Option<String>,
}
/// Typed, bounded fork identity data. The transaction writer owns its disk shape.
pub struct ForkIdentityManifest {
    pub identity_map: BTreeMap<ForkIdentityKey, String>,
    pub native_sessions: Vec<ForkNativeIdentity>,
    _reservation: Option<protocol::ContentReservation>,
}
impl SessionTransactions {
    pub fn read_fork_identities(
        path: &Path,
        budget: Option<std::sync::Arc<protocol::ContentBudget>>,
    ) -> ChatResult<Option<ForkIdentityManifest>> {
        let manifest = fork_identity_path(path);
        match std::fs::symlink_metadata(&manifest) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
            Ok(meta) if !meta.is_file() || meta.file_type().is_symlink() => {
                return Err(invalid("unsafe fork identity manifest"))
            }
            _ => {}
        }
        let (bytes, reservation) = Self::read_owned_file_reserved(&manifest, budget.as_ref())?;
        #[derive(Deserialize)]
        struct Stored {
            version: u32,
            #[serde(rename = "nativeSessions")]
            native_sessions: Vec<ForkNativeIdentity>,
            identities: Vec<(ForkIdentityKey, String)>,
        }
        let data: Stored = serde_json::from_slice(&bytes)?;
        if data.version != 1
            || !data
                .native_sessions
                .iter()
                .any(|n| n.target_path == path && n.target_parent.is_none())
        {
            return Err(invalid("invalid fork identity version or owner"));
        }
        let mut identity_map = BTreeMap::new();
        for (key, value) in data.identities {
            if identity_map.insert(key, value).is_some() {
                return Err(invalid("duplicate fork identity"));
            }
        }
        Ok(Some(ForkIdentityManifest {
            identity_map,
            native_sessions: data.native_sessions,
            _reservation: reservation,
        }))
    }
}

/// Resolve the transaction manifest that published this transcript. Copied
/// descendants share the manifest of the root that owns the transaction.
fn fork_manifest_for_history(
    path: &Path,
    budget: Option<std::sync::Arc<protocol::ContentBudget>>,
) -> ChatResult<Option<ForkIdentityManifest>> {
    let mut owner = path.to_owned();
    loop {
        if let Some(manifest) = SessionTransactions::read_fork_identities(&owner, budget.clone())? {
            return Ok(Some(manifest));
        }
        let Some(parent) = owner.parent() else {
            return Ok(None);
        };
        let Some(dir) = parent.parent().filter(|p| p.ends_with("subagents")) else {
            return Ok(None);
        };
        let Some(root) = dir.parent() else {
            return Ok(None);
        };
        let Some(id) = parent.file_name() else {
            return Ok(None);
        };
        owner = root.join(id).with_extension("jsonl");
    }
}

/// Old /fork builds copied mailbox and observation state but remapped the
/// history sender and recipient. Use the transaction's path-scoped identities,
/// never the message text or the absence of a receipt, to recognize those rows.
pub(crate) fn migrate_fork_notices(
    path: &Path,
    items: &[ConversationItem],
    archive: &[ConversationItem],
    book: &mut crate::usage::NoticeBook,
    budget: Option<std::sync::Arc<protocol::ContentBudget>>,
) -> ChatResult<bool> {
    let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
        return Ok(false);
    };
    let reports = archive.iter().chain(items).filter_map(|item| match item {
        ConversationItem::AgentMessage(row) if row.background_tasks.is_some() => Some(row),
        _ => None,
    });
    if !reports.clone().any(|row| !book.is_inherited_result(row))
        && !book
            .pending_results
            .values()
            .any(|m| m.recipient_session_id != id)
        && !book
            .result_receipts
            .values()
            .any(|m| m.recipient_session_id != id)
        && !book
            .observations
            .as_ref()
            .is_some_and(|b| b.submissions.values().any(|s| s.anchor.session_id != id))
    {
        return Ok(false);
    }
    let Some(manifest) = fork_manifest_for_history(path, budget)? else {
        return Ok(false);
    };
    let mut candidates = manifest
        .native_sessions
        .iter()
        .filter(|n| n.target_path == path && n.target_native == id);
    let Some(node) = candidates.next() else {
        return Ok(false);
    };
    if candidates.next().is_some() || node.source_native == id {
        return Err(invalid("ambiguous fork identity"));
    }
    let senders: BTreeMap<_, _> = manifest
        .identity_map
        .iter()
        .filter_map(|(key, mapped)| {
            (key.kind == ForkIdentityKind::ManagerAgent
                && key.history_path == node.source_path
                && key.session == node.source_native
                && key.id != *mapped)
                .then_some((mapped.as_str(), key.id.as_str()))
        })
        .collect();
    let mut changed = false;
    for row in reports {
        let Some(sender) = senders.get(row.sender_session_id.as_str()) else {
            continue;
        };
        // A mapped child can have sent new mail since the fork. Require
        // the original sender-bound id or an exact source receipt as well.
        let copied = row
            .message_id
            .starts_with(&format!("turn-result:{sender}:"))
            || book
                .result_receipts
                .get(&row.message_id)
                .is_some_and(|receipt| {
                    receipt.recipient_session_id == node.source_native
                        && receipt.sender_session_id == *sender
                        && receipt.notice_seq == row.notice_seq
                });
        if row.recipient_session_id == id && copied {
            changed |= book.mark_inherited_result(row);
        }
    }
    // A pending body can outlive the visible row after compaction. Clear only
    // the source's copies, retaining work submitted after the fork.
    let before = (book.pending_results.len(), book.result_receipts.len());
    book.pending_results
        .retain(|_, row| row.recipient_session_id != node.source_native);
    book.result_receipts
        .retain(|_, receipt| receipt.recipient_session_id != node.source_native);
    changed |= before != (book.pending_results.len(), book.result_receipts.len());
    if let Some(obs) = &mut book.observations {
        let count = obs.submissions.len();
        obs.submissions
            .retain(|_, s| s.anchor.session_id != node.source_native);
        changed |= count != obs.submissions.len();
        if changed && obs.submissions.is_empty() {
            book.observations = None;
        }
    }
    Ok(changed)
}

struct ForkCopyPlan {
    epochs: BTreeMap<PathBuf, u64>,
    agents: BTreeMap<(PathBuf, String), (String, BTreeMap<String, String>)>,
    nodes: BTreeMap<PathBuf, ForkNativeIdentity>,
    turns: BTreeMap<PathBuf, BTreeMap<String, String>>,
    budget: Option<std::sync::Arc<protocol::ContentBudget>>,
    _projection_turns: Option<protocol::ContentReservation>,
    projection_output: std::sync::Mutex<Option<protocol::ContentReservation>>,
}
impl ForkCopyPlan {
    fn new(
        source: &Path,
        target: &Path,
        tree: &protocol::ForkTree,
        budget: Option<std::sync::Arc<protocol::ContentBudget>>,
    ) -> ChatResult<Self> {
        fn add(
            nodes: &mut BTreeMap<PathBuf, ForkNativeIdentity>,
            source: &Path,
            target: &Path,
            parent: Option<(&str, &str, &str)>,
            tree: &protocol::ForkTree,
        ) -> ChatResult<()> {
            let old = source
                .file_stem()
                .and_then(|v| v.to_str())
                .ok_or_else(|| invalid("invalid source native id"))?
                .to_string();
            let new = target
                .file_stem()
                .and_then(|v| v.to_str())
                .ok_or_else(|| invalid("invalid target native id"))?
                .to_string();
            if nodes.contains_key(source) {
                return Err(invalid("duplicate or cyclic child history"));
            }
            nodes.insert(
                source.into(),
                ForkNativeIdentity {
                    source_path: source.into(),
                    target_path: target.into(),
                    source_native: old.clone(),
                    target_native: new.clone(),
                    source_parent: parent.map(|p| p.0.into()),
                    target_parent: parent.map(|p| p.1.into()),
                    source_agent: parent.map(|p| p.2.into()),
                    target_agent: parent.map(|_| Uuid::now_v7().simple().to_string()),
                },
            );
            for child in &tree.children {
                if child.parent_native_id != old {
                    return Err(invalid("child direct parent mismatch"));
                }
                let child_target = target
                    .parent()
                    .ok_or_else(|| invalid("missing target parent"))?
                    .join("subagents")
                    .join(&new)
                    .join(format!("{}.jsonl", new_child_id()));
                add(
                    nodes,
                    &child.history.path,
                    &child_target,
                    Some((&old, &new, &child.agent_id)),
                    &child.descendants,
                )?;
            }
            Ok(())
        }
        let mut nodes = BTreeMap::new();
        add(&mut nodes, source, target, None, tree)?;
        let mut turns = BTreeMap::<PathBuf, BTreeMap<String, String>>::new();
        let mut epochs = BTreeMap::new();
        let mut projection_turns = budget
            .as_ref()
            .map(|budget| {
                budget
                    .try_reserve(0, 0)
                    .map_err(|_| ChatError::ContentBudgetExceeded)
            })
            .transpose()?;
        for path in nodes.keys() {
            let epoch = crate::usage::read_meta(&crate::usage::meta_path_for(path))?
                .map_or(0, |meta| meta.history_epoch);
            epochs.insert(path.clone(), epoch);
            let own = turns.entry(path.clone()).or_default();
            let snapshot = crate::ProjectionJournal::open(path)?
                .transaction_snapshot_with_budget(budget.as_ref())?;
            for line in snapshot.lines {
                let source = match line {
                    crate::projection::JournalLine::Reserve { source, .. }
                    | crate::projection::JournalLine::Record { source, .. } => source,
                    _ => continue,
                };
                if source.history_epoch == epoch {
                    if let Some(turn) = source.owner.turn_id {
                        if let std::collections::btree_map::Entry::Vacant(entry) = own.entry(turn) {
                            if let (Some(budget), Some(hold)) = (&budget, &mut projection_turns) {
                                // The key moves out of the snapshot and can be
                                // cloned into the child-agent plan. Pay both
                                // keys, values and two sparse map nodes first.
                                let bytes = entry
                                    .key()
                                    .capacity()
                                    .saturating_mul(2)
                                    .saturating_add(2048);
                                let mut extra = budget
                                    .try_reserve(0, bytes)
                                    .map_err(|_| ChatError::ContentBudgetExceeded)?;
                                hold.merge_same_owner(&mut extra)
                                    .map_err(|_| ChatError::ContentBudgetExceeded)?;
                            }
                            entry.insert(new_display_id());
                        }
                    }
                }
            }
        }
        fn metadata_turns(
            tree: &protocol::ForkTree,
            turns: &mut BTreeMap<PathBuf, BTreeMap<String, String>>,
        ) {
            for child in &tree.children {
                let own = turns.entry(child.history.path.clone()).or_default();
                if let Some(id) = child.metadata.submission_id() {
                    own.entry(id.into()).or_insert_with(new_display_id);
                }
                for item in &child.history.items {
                    if let ConversationItem::User(user) = item {
                        if let Some(meta) = &user.client_message {
                            own.entry(meta.message_id.clone())
                                .or_insert_with(new_display_id);
                        }
                    }
                }
                metadata_turns(&child.descendants, turns);
            }
        }
        metadata_turns(tree, &mut turns);
        let mut agents = BTreeMap::new();
        fn agent_entries(
            parent: &Path,
            tree: &protocol::ForkTree,
            nodes: &BTreeMap<PathBuf, ForkNativeIdentity>,
            turns: &BTreeMap<PathBuf, BTreeMap<String, String>>,
            agents: &mut ForkAgentEntries,
        ) -> ChatResult<()> {
            let native = parent
                .file_stem()
                .and_then(|s| s.to_str())
                .ok_or_else(|| invalid("invalid native parent"))?;
            for child in &tree.children {
                let mapped = nodes[&child.history.path]
                    .target_agent
                    .clone()
                    .ok_or_else(|| invalid("missing manager id"))?;
                if agents
                    .insert(
                        (parent.into(), child.agent_id.clone()),
                        (mapped, turns[&child.history.path].clone()),
                    )
                    .is_some()
                {
                    return Err(invalid("duplicate manager child"));
                }
                agent_entries(
                    &child.history.path,
                    &child.descendants,
                    nodes,
                    turns,
                    agents,
                )?;
            }
            for child in &tree.interrupted {
                if child.parent_native_id != native {
                    return Err(invalid("interrupted child parent mismatch"));
                }
                let mut turns = BTreeMap::new();
                if let Some(id) = child.metadata.submission_id() {
                    turns.insert(id.into(), new_display_id());
                }
                if agents
                    .insert(
                        (parent.into(), child.agent_id.clone()),
                        (Uuid::now_v7().simple().to_string(), turns),
                    )
                    .is_some()
                {
                    return Err(invalid("duplicate manager child"));
                }
            }
            Ok(())
        }
        agent_entries(source, tree, &nodes, &turns, &mut agents)?;
        Ok(Self {
            nodes,
            turns,
            budget,
            agents,
            epochs,
            _projection_turns: projection_turns,
            projection_output: std::sync::Mutex::new(None),
        })
    }
    fn retain_projection_output(&self, mut work: protocol::ContentReservation) -> ChatResult<()> {
        let mut credit = self
            .projection_output
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(existing) = &mut *credit {
            existing
                .merge_same_owner(&mut work)
                .map_err(|_| ChatError::ContentBudgetExceeded)?;
        } else {
            *credit = Some(work);
        }
        Ok(())
    }

    fn take_output_credit(
        &self,
        budget: &std::sync::Arc<protocol::ContentBudget>,
        bytes: usize,
    ) -> ChatResult<protocol::ContentReservation> {
        let existing = self
            .projection_output
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        let Some(mut hold) = existing else {
            return budget
                .try_reserve(0, bytes)
                .map_err(|_| ChatError::ContentBudgetExceeded);
        };
        if hold.bytes() < bytes {
            let mut extra = budget
                .try_reserve(0, bytes - hold.bytes())
                .map_err(|_| ChatError::ContentBudgetExceeded)?;
            hold.merge_same_owner(&mut extra)
                .map_err(|_| ChatError::ContentBudgetExceeded)?;
        } else {
            drop(
                hold.split(0, hold.bytes() - bytes)
                    .map_err(|_| ChatError::ContentBudgetExceeded)?,
            );
        }
        Ok(hold)
    }

    fn agent(&self, parent: &Path, id: &str) -> Option<String> {
        self.agents
            .get(&(parent.into(), id.into()))
            .map(|(id, _)| id.clone())
    }
    fn executor(&self, owner: &Path, id: &str) -> ChatResult<Option<String>> {
        let root = self
            .nodes
            .get(owner)
            .ok_or_else(|| invalid("missing copy owner"))?;
        if id == root.source_native {
            return Ok(Some(root.target_native.clone()));
        }
        let matches = self
            .nodes
            .values()
            .filter(|n| {
                n.source_native == id && n.source_path.starts_with(owner.parent().unwrap_or(owner))
            })
            .collect::<Vec<_>>();
        if matches.len() > 1 {
            return Err(invalid("ambiguous native executor ownership"));
        }
        Ok(matches.first().map(|n| n.target_native.clone()))
    }
}
#[derive(Clone)]
pub struct SessionTransactions {
    pub(crate) layout: SessionStorageLayout,
    tandrio_dir: Option<PathBuf>,
    namespace: Option<String>,
    budget: Option<std::sync::Arc<protocol::ContentBudget>>,
}
#[derive(Serialize, Deserialize)]
struct Intent {
    version: u32,
    kind: String,
    session_id: String,
    #[serde(default)]
    namespace: Option<String>,
}
impl SessionTransactions {
    /// Charge before parsing. The fixed-buffer bound covers decoded strings,
    /// journal remapping, native clones and serialization buffers concurrently.
    pub fn reserve_fork_file(
        path: &Path,
        budget: &Option<std::sync::Arc<protocol::ContentBudget>>,
    ) -> ChatResult<Option<protocol::ContentReservation>> {
        let Some(budget) = budget else {
            return Ok(None);
        };
        let mut file = open_regular(path)?;
        let mut counter = crate::projection::AllocationCounter::new(budget.snapshot().max_bytes);
        let mut buffer = [0u8; 8192];
        loop {
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            counter
                .write_all(&buffer[..n])
                .map_err(|_| ChatError::ContentBudgetExceeded)?;
        }
        let bytes = counter
            .bound()
            .checked_mul(8)
            .and_then(|n| n.checked_add(65536))
            .ok_or(ChatError::ContentBudgetExceeded)?;
        budget
            .try_reserve(0, bytes)
            .map(Some)
            .map_err(|_| ChatError::ContentBudgetExceeded)
    }
    pub fn reserve_fork_history(
        path: &Path,
        budget: &Option<std::sync::Arc<protocol::ContentBudget>>,
    ) -> ChatResult<Vec<protocol::ContentReservation>> {
        let mut guards = Vec::new();
        for artifact in [
            path.to_path_buf(),
            // Projection rows are funded from the actual bytes at both fork
            // reads, rather than keeping a second raw-file parse reservation.
            identity_path(path),
            crate::usage::meta_path_for(path),
            crate::persist::rewind_history_path(path),
        ] {
            match Self::reserve_fork_file(&artifact, budget) {
                Ok(Some(guard)) => guards.push(guard),
                Ok(None) => {}
                Err(ChatError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(guards)
    }
    /// Open one regular owned artifact without following links or waiting on
    /// special files. Callers must bound and reserve their own reads/decoding.
    pub fn open_owned_regular(path: &Path) -> ChatResult<std::fs::File> {
        open_regular(path)
    }

    /// Scan and reserve before allocation, then read the same no-follow fd with
    /// an exact byte ceiling. Growth after preflight cannot exceed its credit.
    pub fn read_owned_file_reserved(
        path: &Path,
        budget: Option<&std::sync::Arc<protocol::ContentBudget>>,
    ) -> ChatResult<(Vec<u8>, Option<protocol::ContentReservation>)> {
        Self::read_owned_file_reserved_after_scan(path, budget, || {})
    }

    fn read_owned_file_reserved_after_scan(
        path: &Path,
        budget: Option<&std::sync::Arc<protocol::ContentBudget>>,
        after_scan: impl FnOnce(),
    ) -> ChatResult<(Vec<u8>, Option<protocol::ContentReservation>)> {
        use std::io::{Seek, SeekFrom};
        let mut file = open_regular(path)?;
        let original = file.metadata()?;
        let limit = budget
            .map(|b| b.snapshot().max_bytes)
            .unwrap_or(protocol::CONNECTION_CONTENT_BYTES);
        let mut counter = crate::projection::AllocationCounter::new(limit);
        let mut buffer = [0u8; 8192];
        let mut length = 0u64;
        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            length = length
                .checked_add(count as u64)
                .ok_or(ChatError::ContentBudgetExceeded)?;
            if length > limit as u64 {
                return Err(ChatError::ContentBudgetExceeded);
            }
            counter
                .write_all(&buffer[..count])
                .map_err(|_| ChatError::ContentBudgetExceeded)?;
        }
        let bound = counter
            .bound()
            .checked_mul(8)
            .and_then(|b| b.checked_add(65536))
            .ok_or(ChatError::ContentBudgetExceeded)?;
        let hold = budget
            .map(|b| {
                b.try_reserve(0, bound)
                    .map_err(|_| ChatError::ContentBudgetExceeded)
            })
            .transpose()?;
        after_scan();
        file.seek(SeekFrom::Start(0))?;
        let mut bytes = Vec::new();
        (&mut file)
            .take(length.saturating_add(1))
            .read_to_end(&mut bytes)?;
        let current = file.metadata()?;
        if bytes.len() as u64 != length
            || original.len() != current.len()
            || original.modified().ok() != current.modified().ok()
        {
            return Err(invalid("history changed during bounded read"));
        }
        Ok((bytes, hold))
    }

    pub fn read_owned_file(path: &Path) -> ChatResult<Vec<u8>> {
        const MAX_OWNED_FILE_BYTES: usize = 64 * 1024 * 1024;
        let file = open_regular(path)?;
        crate::persist::read_opened_regular_bounded(file, MAX_OWNED_FILE_BYTES).map_err(|err| {
            if err.kind() == std::io::ErrorKind::InvalidData {
                ChatError::ContentBudgetExceeded
            } else {
                ChatError::Io(err)
            }
        })
    }
    pub fn target(workspace: protocol::WorkspaceIdentity) -> SessionDescriptor {
        SessionDescriptor {
            session_id: Uuid::now_v7().to_string(),
            workspace,
            title: None,
            updated_at: String::new(),
        }
    }
    pub fn new(layout: SessionStorageLayout) -> Self {
        Self {
            layout,
            tandrio_dir: None,
            namespace: None,
            budget: None,
        }
    }
    pub fn new_in_tandrio_dir(tandrio_dir: PathBuf) -> Self {
        Self {
            layout: SessionStorageLayout {
                root: tandrio_dir.clone(),
            },
            tandrio_dir: Some(tandrio_dir),
            namespace: None,
            budget: None,
        }
    }
    fn catalog(&self) -> SessionCatalog {
        match &self.tandrio_dir {
            Some(dir) => SessionCatalog::new_in_tandrio_dir(dir.clone()),
            None => SessionCatalog::new(self.layout.clone()),
        }
    }
    fn session_dir_for(&self, workspace: &protocol::WorkspaceIdentity) -> ChatResult<PathBuf> {
        match &self.tandrio_dir {
            Some(dir) => Ok(dir
                .join("sessions")
                .join(crate::session_id::workspace_hash(workspace)?)),
            None => self.layout.session_dir(workspace),
        }
    }
    pub fn with_budget(mut self, budget: std::sync::Arc<protocol::ContentBudget>) -> Self {
        self.budget = Some(budget);
        self
    }
    pub fn content_budget(&self) -> Option<std::sync::Arc<protocol::ContentBudget>> {
        self.budget.clone()
    }
    pub fn in_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = Some(namespace.into());
        self
    }
    pub fn resolve_path(&self, id: &str) -> ChatResult<PathBuf> {
        self.resolve(id)
    }
    fn resolve(&self, id: &str) -> ChatResult<PathBuf> {
        valid_id(id)?;
        let catalog = self.catalog();
        let snapshot = match &self.namespace {
            Some(namespace) => catalog.snapshot_namespace(namespace)?,
            None => catalog.snapshot(None)?,
        };
        let mut offset = 0;
        loop {
            let page = catalog.page(&snapshot.snapshot_id, offset)?;
            for item in &page.items {
                if item.session_id == id {
                    return Ok(self
                        .session_dir_for(&item.workspace)?
                        .join(format!("{id}.jsonl")));
                }
            }
            offset += page.items.len();
            if offset >= page.total {
                break;
            }
        }
        // A failed deletion may have already removed its manifest/JSONL. Its intent
        // remains in the bounded state namespace and is the retry authority.
        for dir in self.session_dirs()? {
            let path = dir.join(format!("{id}.jsonl"));
            if read_intent(&intent_path(&path, "delete")).is_ok_and(|intent| {
                intent.session_id == id
                    && intent.kind == "delete"
                    && self
                        .namespace
                        .as_ref()
                        .is_none_or(|ns| intent.namespace.as_ref() == Some(ns))
            }) {
                return Ok(path);
            }
        }
        Err(ChatError::PersistenceFailed("unknown session".into()))
    }
    /// Prepare deletion of a nonresident session. A foreign or resident writer
    /// must fail before an intent is written. Resident actor-owned preparation
    /// needs a separately proven owner API; this method cannot bypass its lease.
    pub fn prepare_delete(&self, id: &str) -> ChatResult<DeleteGuard> {
        let (_, lease) = self.lock_source(id, true)?;
        DeleteGuard::prepare_locked(lease, id)
    }
    pub async fn delete(&self, id: &str) -> ChatResult<()> {
        self.prepare_delete(id)?.finish().await
    }
    pub async fn fork(&self, source: &str, target: SessionDescriptor) -> ChatResult<ForkedSession> {
        let (path, _lease) = self.lock_source(source, false)?;
        let _content = Self::reserve_fork_history(&path, &self.budget)?;
        let transcript = crate::persist::read_jsonl_transcript(&path)?;
        self.fork_prefix(
            &path,
            transcript.items,
            transcript.skipped_raw_lines,
            target,
        )
        .await
    }
    /// Consume the root owner acquired before child enumeration. The lease and
    /// allocation guards remain owned until the whole transaction finishes.
    pub async fn fork_frozen(
        &self,
        history: protocol::FrozenHistory,
        target: SessionDescriptor,
        children: protocol::ForkTree,
    ) -> ChatResult<ForkedSession> {
        let protocol::FrozenHistory {
            path,
            items,
            raw_lines,
            hold,
        } = history;
        let _hold = hold;
        self.fork_prefix_tree(&path, items, raw_lines, target, children)
            .await
    }
    pub fn freeze_disk_history(
        path: &Path,
        budget: Option<std::sync::Arc<protocol::ContentBudget>>,
    ) -> ChatResult<protocol::FrozenHistory> {
        let lease = SessionWriteLease::acquire(path)?;
        check_session_admission(path)?;
        let content = Self::reserve_fork_history(path, &budget)?;
        let transcript = crate::persist::read_jsonl_transcript(path)?;
        Ok(protocol::FrozenHistory {
            path: path.to_path_buf(),
            items: transcript.items,
            raw_lines: transcript.skipped_raw_lines,
            hold: Box::new((lease, content)),
        })
    }
    fn lock_source(
        &self,
        id: &str,
        deletion_retry: bool,
    ) -> ChatResult<(PathBuf, SessionWriteLease)> {
        let path = self.resolve(id)?;
        #[cfg(test)]
        fault::source_resolved(&path)?;
        let lease = SessionWriteLease::acquire(&path)?;
        self.revalidate_source(id, &path, deletion_retry)?;
        Ok((path, lease))
    }
    // A catalog path resolved before acquiring the lease is only provisional.
    // Re-read authority under the lease before writes, including retry intents.
    fn revalidate_source(&self, id: &str, path: &Path, deletion_retry: bool) -> ChatResult<()> {
        if self.resolve(id)? != path {
            return Err(invalid("session authority changed"));
        }
        validate_source(path, id, deletion_retry)
    }
    /// Called by the source chat actor after flushing its own writer. It already
    /// owns the source lease, so this path must never try to acquire it twice.
    pub(crate) async fn fork_prefix(
        &self,
        source: &Path,
        items: Vec<ConversationItem>,
        raw_lines: Vec<Vec<u8>>,
        target: SessionDescriptor,
    ) -> ChatResult<ForkedSession> {
        self.fork_prefix_tree(
            source,
            items,
            raw_lines,
            target,
            protocol::ForkTree::default(),
        )
        .await
    }
    pub(crate) async fn fork_prefix_tree(
        &self,
        source: &Path,
        items: Vec<ConversationItem>,
        raw_lines: Vec<Vec<u8>>,
        target: SessionDescriptor,
        children: protocol::ForkTree,
    ) -> ChatResult<ForkedSession> {
        self.fork_prefix_tree_with_creation_source(source, items, raw_lines, target, children, None)
            .await
    }

    pub(crate) async fn fork_prefix_tree_with_creation_source(
        &self,
        source: &Path,
        mut items: Vec<ConversationItem>,
        raw_lines: Vec<Vec<u8>>,
        target: SessionDescriptor,
        children: protocol::ForkTree,
        creation_source: Option<protocol::SessionCreationSource>,
    ) -> ChatResult<ForkedSession> {
        let source_id = source
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| invalid("invalid source identity"))?;
        self.revalidate_source(source_id, source, false)?;
        valid_id(&target.session_id)?;
        validate_complete_tree(source, &children)?;
        let target_dir = self.session_dir_for(&target.workspace)?;
        crate::persist::ensure_private_session_dir(&target_dir)?;
        let path = target_dir.join(format!("{}.jsonl", target.session_id));
        if path.exists() || intent_path(&path, "fork").exists() {
            return Err(ChatError::PersistenceFailed(
                "fork target already exists".into(),
            ));
        }
        let _target_lease = SessionWriteLease::acquire(&path)?;
        // Recheck while owning the stable target anchor, including incomplete copies.
        if path.exists() || intent_path(&path, "fork").exists() || stage_path(&path).exists() {
            return Err(invalid("fork target already exists"));
        }
        if source == path || session_deletion_pending(source) {
            return Err(invalid("source is being deleted"));
        }
        let plan = ForkCopyPlan::new(source, &path, &children, self.budget.clone())?;
        write_intent_scoped(
            &path,
            "fork",
            &target.session_id,
            Some(target.workspace.namespace().to_string()),
        )?;
        let stage = stage_path(&path);
        crate::persist::ensure_private_session_dir(&stage)?;
        let staged = stage.join(
            path.file_name()
                .ok_or_else(|| invalid("invalid fork destination"))?,
        );
        let mut identity_map = BTreeMap::new();
        let mut display_ids = BTreeMap::new();
        let mut child_ids = BTreeMap::new();
        let mut published = false;
        let mut output_content = None;
        let prepared = async {
            (display_ids, child_ids, identity_map) = prepare_history_copy_with_creation_source(
                HistoryCopyPaths { source, staged: &staged, path: &path },
                ForkIds { source_id, target_id: &target.session_id },
                &target.workspace, &mut items, &raw_lines, &plan, creation_source,
            ).await?;
            prepare_children(&children,&staged,&path,&target.workspace,&mut child_ids,&mut identity_map,&plan).await?;
            if let Some(budget)=&self.budget {
                let mut bytes=0usize;
                for (key,value) in &identity_map {bytes=bytes.saturating_add(crate::projection::allocation_bound(&(key,value),budget.snapshot().max_bytes));}
                for node in plan.nodes.values(){bytes=bytes.saturating_add(crate::projection::allocation_bound(node,budget.snapshot().max_bytes));}
                for (key,value) in display_ids.iter().chain(child_ids.iter()) {bytes=bytes.saturating_add(crate::projection::allocation_bound(&(key,value),budget.snapshot().max_bytes));}
                output_content=Some(plan.take_output_credit(budget,bytes)?);
            }
            let native_sessions=plan.nodes.values().cloned().collect::<Vec<_>>();
            let manifest=serde_json::json!({"version":1,"nativeSessions":native_sessions,"identities":identity_map.iter().collect::<Vec<_>>()});
            write_private_file(&fork_identity_path(&staged),&serde_json::to_vec(&manifest)?)?;
            sync_directory(&stage)?;
            // Sidecars move first; the JSONL is the sole publication marker. A
            // crash before final JSONL publication is an unpublished copy.
            let mut entries = std::fs::read_dir(&stage)?.collect::<Result<Vec<_>, _>>()?;
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                if entry.path() == staged {
                    continue;
                }
                if entry.file_name()=="subagents" {
                    let owned=entry.path().join(&target.session_id);
                    let parent=target_dir.join("subagents");
                    if std::fs::symlink_metadata(&parent).is_ok_and(|meta|meta.file_type().is_symlink()||!meta.is_dir()){return Err(invalid("unsafe child publication directory"));}
                    crate::persist::ensure_private_session_dir(&parent)?;
                    std::fs::rename(owned,parent.join(&target.session_id))?;
                    std::fs::remove_dir(entry.path())?;
                    sync_directory(&parent)?;
                } else { std::fs::rename(entry.path(), target_dir.join(entry.file_name()))?; }
            }
            // Persist sidecar directory entries before exposing the sole JSONL
            // publication marker. Hard-link creation cannot overwrite a target
            // that appeared after the initial check.
            sync_directory(&target_dir)?;
            #[cfg(test)]
            fault::before_publication(&path).await?;
            std::fs::hard_link(&staged, &path)?;
            published = true;
            #[cfg(test)]
            fault::checkpoint(&path, fault::Point::AfterPublication).await?;
            std::fs::remove_file(&staged)?;
            #[cfg(test)]
            fault::hit(&path, fault::Point::PublicationSync)?;
            sync_directory(&target_dir)?;
            Ok::<(), ChatError>(())
        }
        .await;
        match prepared {
            Ok(()) => {
                let finalized = (|| -> ChatResult<()> {
                    #[cfg(test)]
                    fault::hit(&path, fault::Point::StagingCleanup)?;
                    remove_stage(&stage)?;
                    sync_directory(&target_dir)?;
                    retire_intent(&path, "fork")
                })();
                finalized.map_err(|error| {
                    ChatError::ForkCommittedNeedsRecovery(format!(
                        "fork {} committed; finalization needs recovery: {error}",
                        target.session_id
                    ))
                })?;
                Ok(ForkedSession {
                    _content: output_content,
                    id: target.session_id,
                    path,
                    display_ids,
                    child_ids,
                    identity_map,
                    native_sessions: plan.nodes.values().cloned().collect(),
                })
            }
            Err(error) if published => {
                // Publication happened. Keep its intent and bytes for recovery;
                // callers must not report this as a definitely uncommitted copy.
                Err(ChatError::ForkCommittedNeedsRecovery(format!(
                    "fork {} committed; durability needs recovery: {error}",
                    target.session_id
                )))
            }
            Err(error) if path.exists() => {
                // No publication was performed by this transaction. Never erase
                // a final file that appeared in spite of our cooperating lease.
                Err(ChatError::ForkTargetPresent(format!(
                    "fork target changed without this transaction publishing; recovery required: {error}"
                )))
            }
            Err(error) => {
                // Keep the intent whenever any artifact or stage cleanup is
                // unconfirmed. A later recovery must be able to find this copy.
                match cleanup_unpublished(&path).await {
                    Ok(()) => Err(error),
                    Err(cleanup) => Err(invalid(&format!(
                        "fork preparation failed: {error}; cleanup requires recovery: {cleanup}"
                    ))),
                }
            }
        }
    }
    /// Resume intents left by process loss. Live writers retain ownership and
    /// leave their intent for a later recovery attempt.
    pub async fn recover(&self) -> ChatResult<usize> {
        let mut recovered = 0;
        for dir in self.session_dirs()? {
            for entry in std::fs::read_dir(&dir)? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                match entry.file_type() {
                    Ok(kind) if kind.is_file() => {}
                    Ok(_) => continue,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error.into()),
                }
                if name.ends_with(".delete-intent") {
                    recovered += usize::from(
                        recover_delete_intent(entry.path(), self.namespace.clone()).await?,
                    );
                    continue;
                }
                if !name.ends_with(".fork-intent") {
                    continue;
                }
                let intent = read_intent(&entry.path())?;
                if self
                    .namespace
                    .as_ref()
                    .is_some_and(|ns| intent.namespace.as_ref() != Some(ns))
                {
                    continue;
                }
                if intent.version != 1 {
                    return Err(invalid("unknown session transaction version"));
                }
                valid_id(&intent.session_id)?;
                let path = dir.join(format!("{}.jsonl", intent.session_id));
                if entry.path() != intent_path(&path, &intent.kind) {
                    return Err(invalid("invalid session transaction identity"));
                }
                let _lease = match SessionWriteLease::acquire(&path) {
                    Ok(lease) => lease,
                    Err(ChatError::WriterActive) => continue,
                    Err(error) => return Err(error),
                };
                match intent.kind.as_str() {
                    "fork" => {
                        if !path.exists() {
                            crate::persist::remove_session_artifacts(&path).await?;
                        }
                        remove_stage(&stage_path(&path))?;
                        sync_directory(&dir)?;
                        retire_intent(&path, "fork")?;
                    }
                    _ => return Err(invalid("unknown session transaction")),
                }
                recovered += 1;
            }
        }
        Ok(recovered)
    }
    fn session_dirs(&self) -> ChatResult<Vec<PathBuf>> {
        let root = match &self.tandrio_dir {
            Some(dir) => dir.join("sessions"),
            None => self.layout.root.join(".tandrio").join("sessions"),
        };
        let entries = match std::fs::read_dir(root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut dirs = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.len() == 16
                && name.chars().all(|ch| ch.is_ascii_hexdigit())
                && entry.file_type()?.is_dir()
            {
                dirs.push(entry.path());
            }
        }
        Ok(dirs)
    }
}
pub fn session_deletion_pending(path: &Path) -> bool {
    if intent_path(path, "delete").exists() {
        return true;
    }
    // Resolve directory aliases before following the native child layout. The
    // root's durable fence covers children while their resident writers join,
    // before DeleteGuard can take the now-vacant descendant locks.
    let mut current = path
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        .and_then(|parent| path.file_name().map(|name| parent.join(name)))
        .unwrap_or_else(|| path.to_path_buf());
    loop {
        if intent_path(&current, "delete").exists() {
            return true;
        }
        let Some(owner_dir) = current.parent() else {
            return false;
        };
        let Some(container) = owner_dir.parent() else {
            return false;
        };
        if container.file_name().is_none_or(|name| name != "subagents") {
            return false;
        }
        let (Some(parent), Some(owner)) = (container.parent(), owner_dir.file_name()) else {
            return false;
        };
        current = parent.join(owner).with_extension("jsonl");
    }
}
pub(crate) fn check_session_admission(path: &Path) -> ChatResult<()> {
    if session_deletion_pending(path) {
        return Err(invalid("session deletion is pending"));
    }
    Ok(())
}
pub(crate) fn prepare_owned_delete(lease: &SessionWriteLease) -> (ChatResult<()>, bool) {
    let path = lease.session_path();
    let mut published = false;
    let result = (|| {
        let id = path
            .file_stem()
            .and_then(|id| id.to_str())
            .ok_or_else(|| invalid("invalid session identity"))?;
        valid_id(id)?;
        write_intent_scoped_observed(path, "delete", id, None, &mut published)
    })();
    (result, published)
}
pub(crate) fn identity_path(path: &Path) -> PathBuf {
    path.with_file_name(format!(
        "{}.identity",
        path.file_name().unwrap_or_default().to_string_lossy()
    ))
}
fn invalid(message: &str) -> ChatError {
    ChatError::PersistenceFailed(message.into())
}
fn valid_id(id: &str) -> ChatResult<()> {
    if Uuid::parse_str(id).is_err() || id.len() != 36 {
        Err(invalid("invalid session id"))
    } else {
        Ok(())
    }
}

fn validate_source(path: &Path, id: &str, deletion_retry: bool) -> ChatResult<()> {
    if session_deletion_pending(path) {
        let intent = read_intent(&intent_path(path, "delete"))?;
        if !deletion_retry
            || intent.version != 1
            || intent.kind != "delete"
            || intent.session_id != id
        {
            return Err(invalid("source is being deleted"));
        }
    } else {
        open_regular(path)?;
    }
    Ok(())
}

fn intent_path(path: &Path, kind: &str) -> PathBuf {
    path.with_file_name(format!(
        "{}.{}-intent",
        path.file_name().unwrap_or_default().to_string_lossy(),
        kind
    ))
}
fn stage_path(path: &Path) -> PathBuf {
    path.with_file_name(format!(
        "{}.fork-stage",
        path.file_name().unwrap_or_default().to_string_lossy()
    ))
}
fn write_intent(path: &Path, kind: &str, id: &str) -> ChatResult<()> {
    write_intent_scoped(path, kind, id, None)
}
fn write_intent_scoped(
    path: &Path,
    kind: &str,
    id: &str,
    namespace: Option<String>,
) -> ChatResult<()> {
    write_intent_scoped_observed(path, kind, id, namespace, &mut false)
}

fn write_intent_scoped_observed(
    path: &Path,
    kind: &str,
    id: &str,
    namespace: Option<String>,
    published: &mut bool,
) -> ChatResult<()> {
    let intent = Intent {
        version: 1,
        kind: kind.into(),
        session_id: id.into(),
        namespace: namespace.or_else(|| {
            read_intent(&intent_path(path, kind))
                .ok()
                .and_then(|i| i.namespace)
                .or_else(|| crate::catalog::manifest_namespace(path))
        }),
    };
    let destination = intent_path(path, kind);
    let temp = destination.with_extension(format!("{}.tmp", Uuid::now_v7()));
    let bytes = serde_json::to_vec(&intent)?;
    write_private_file(&temp, &bytes)?;
    std::fs::rename(&temp, &destination)?;
    *published = true;
    #[cfg(test)]
    if crate::persist::fault::take_fail_parent_sync(&destination) {
        return Err(std::io::Error::other("injected parent directory sync failure").into());
    }
    sync_parent(&destination)
}
fn read_intent(path: &Path) -> ChatResult<Intent> {
    let mut file = open_regular(path)?;
    let mut bytes = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(4097)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 4096 {
        return Err(invalid("oversized session transaction"));
    }
    Ok(serde_json::from_slice(&bytes)?)
}
fn write_private_file(path: &Path, bytes: &[u8]) -> ChatResult<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}
fn open_regular(path: &Path) -> ChatResult<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("transaction source is not a regular file"));
    }
    Ok(file)
}
fn copy_references(source: &Path, target: &Path, names: &BTreeSet<String>) -> ChatResult<()> {
    if names.is_empty() {
        return Ok(());
    }
    let meta = std::fs::symlink_metadata(source)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(invalid("unsafe session attachment directory"));
    }
    crate::persist::ensure_private_session_dir(target)?;
    for name in names {
        if Path::new(name).components().count() != 1
            || !matches!(
                Path::new(name).components().next(),
                Some(std::path::Component::Normal(_))
            )
        {
            return Err(invalid("invalid attachment reference"));
        }
        let mut input = open_regular(&source.join(name))?;
        let output = target.join(name);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = options.open(output)?;
        std::io::copy(&mut input, &mut file)?;
        file.sync_all()?;
    }
    sync_directory(target)
}
fn sync_directory(path: &Path) -> ChatResult<()> {
    std::fs::File::open(path)?.sync_all()?;
    Ok(())
}
fn sync_parent(path: &Path) -> ChatResult<()> {
    sync_directory(
        path.parent()
            .ok_or_else(|| invalid("missing state parent"))?,
    )
}
fn remove_if_present(path: &Path) -> ChatResult<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn new_display_id() -> String {
    format!("fork-{}", Uuid::now_v7())
}
fn new_child_id() -> String {
    Uuid::now_v7().to_string()
}

// These are schema positions, never recursive searches by key name. Unknown
// updates, future private envelopes, content blocks and _meta remain opaque.
fn update_schema(payload: &serde_json::Value, packed: bool) -> Option<(u64, &str)> {
    if packed && crate::projection::is_packed_terminal_projection(payload) {
        return Some((2, "terminal_update"));
    }
    if payload.get("acpPublic").and_then(|v| v.as_u64()) != Some(1)
        && payload.get("acpChild").and_then(|v| v.as_u64()) != Some(1)
    {
        return None;
    }
    let flavor = payload.get("flavor")?.as_u64()?;
    if !matches!(flavor, 1 | 2) {
        return None;
    }
    let kind = payload.get("update")?.get("sessionUpdate")?.as_str()?;
    let common = matches!(
        kind,
        "tool_call_update"
            | "session_message"
            | "session_message_chunk"
            | "subagent_update"
            | "compaction_update"
            | "compaction_summary_chunk"
    );
    let versioned = match flavor {
        1 => matches!(
            kind,
            "user_message_chunk"
                | "agent_message_chunk"
                | "agent_thought_chunk"
                | "tool_call"
                | "plan"
                | "plan_update"
                | "plan_removed"
        ),
        2 => matches!(
            kind,
            "user_message"
                | "user_message_chunk"
                | "agent_message"
                | "agent_thought"
                | "agent_message_chunk"
                | "agent_thought_chunk"
                | "tool_call_content_chunk"
                | "plan_update"
                | "plan_removed"
                | "terminal_update"
                | "terminal_output_chunk"
        ),
        _ => false,
    };
    (common || versioned).then_some((flavor, kind))
}
fn display_fields(flavor: u64, kind: &str) -> &'static [&'static str] {
    match kind {
        "session_message"
        | "session_message_chunk"
        | "user_message_chunk"
        | "agent_message_chunk"
        | "agent_thought_chunk" => &["messageId"],
        "user_message" | "agent_message" | "agent_thought" if flavor == 2 => &["messageId"],
        "tool_call" | "tool_call_update" | "tool_call_content_chunk" => &["toolCallId"],
        "plan_removed" => &["planId"],
        "compaction_update" | "compaction_summary_chunk" => &["compactionId"],
        "terminal_update" | "terminal_output_chunk" => &["terminalId"],
        _ => &[],
    }
}
fn child_fields(kind: &str) -> &'static [&'static str] {
    match kind {
        "subagent_update" => &["sessionId"],
        "session_message" | "session_message_chunk" => &["senderSessionId", "recipientSessionId"],
        _ => &[],
    }
}
fn neutral_compaction_id(payload: &serde_json::Value) -> Option<&str> {
    payload
        .get("neutralCompaction")
        .and_then(|body| body.get("id"))
        .and_then(|id| id.as_str())
}

fn collect_projection_ids(
    payload: &serde_json::Value,
    root: &str,
    displays: &mut BTreeMap<String, String>,
    children: &mut BTreeMap<String, String>,
    packed: bool,
) {
    if let Some(id) = neutral_compaction_id(payload) {
        displays.entry(id.into()).or_insert_with(new_display_id);
    }
    if payload["acpChildAssociation"] == 1 {
        if let Some(id) = payload["wireId"].as_str() {
            children.entry(id.into()).or_insert_with(new_child_id);
        }
        return;
    }
    if payload["acpChild"] == 1 {
        if let Some(id) = payload["sessionId"].as_str() {
            if id != root {
                children.entry(id.into()).or_insert_with(new_child_id);
            }
        }
    }
    let Some((flavor, kind)) = update_schema(payload, packed) else {
        return;
    };
    if let Some(id) = payload.get("displayId").and_then(|v| v.as_str()) {
        displays.entry(id.into()).or_insert_with(new_display_id);
    }
    let update = &payload["update"];
    for field in display_fields(flavor, kind) {
        if let Some(id) = update.get(field).and_then(|v| v.as_str()) {
            displays.entry(id.into()).or_insert_with(new_display_id);
        }
    }
    for field in child_fields(kind) {
        if let Some(id) = update.get(field).and_then(|v| v.as_str()) {
            if id != root {
                children.entry(id.into()).or_insert_with(new_child_id);
            }
        }
    }
    if kind == "plan_update"
        && matches!(
            update["plan"]["type"].as_str(),
            Some("items" | "file" | "markdown")
        )
    {
        if let Some(id) = update["plan"]["planId"].as_str() {
            displays.entry(id.into()).or_insert_with(new_display_id);
        }
    }
    if matches!(kind, "tool_call" | "tool_call_update") {
        if let Some(contents) = update["content"].as_array() {
            for content in contents {
                if content["type"] == "terminal" {
                    if let Some(id) = content["terminalId"].as_str() {
                        displays.entry(id.into()).or_insert_with(new_display_id);
                    }
                }
            }
        }
    }
}
fn rewrite_field(object: &mut serde_json::Value, field: &str, ids: &BTreeMap<String, String>) {
    if let Some(value) = object.get_mut(field) {
        if let Some(id) = value.as_str() {
            if let Some(mapped) = ids.get(id) {
                *value = serde_json::Value::String(mapped.clone());
            }
        }
    }
}
fn rewrite_projection(
    payload: &mut serde_json::Value,
    ids: &BTreeMap<String, String>,
    packed: bool,
) {
    if payload.get("neutralCompaction").is_some() {
        if let Some(body) = payload.get_mut("neutralCompaction") {
            rewrite_field(body, "id", ids);
        }
    }
    if payload["acpChildAssociation"] == 1 {
        rewrite_field(payload, "wireId", ids);
        return;
    }
    if payload["acpChild"] == 1 {
        rewrite_field(payload, "sessionId", ids);
        rewrite_field(payload, "childSessionId", ids);
    }
    let Some((flavor, kind)) = update_schema(payload, packed).map(|(f, k)| (f, k.to_string()))
    else {
        return;
    };
    rewrite_field(payload, "displayId", ids);
    let update = &mut payload["update"];
    for field in display_fields(flavor, &kind)
        .iter()
        .chain(child_fields(&kind))
    {
        rewrite_field(update, field, ids);
    }
    if kind == "plan_update"
        && matches!(
            update["plan"]["type"].as_str(),
            Some("items" | "file" | "markdown")
        )
    {
        rewrite_field(&mut update["plan"], "planId", ids);
    }
    if matches!(kind.as_str(), "tool_call" | "tool_call_update") {
        if let Some(contents) = update["content"].as_array_mut() {
            for content in contents {
                if content["type"] == "terminal" {
                    rewrite_field(content, "terminalId", ids);
                }
            }
        }
    }
    if kind == "subagent_update" {
        // The copied child is historical, never an executable with inherited
        // mutation rights. Preserve unknown future state objects verbatim.
        if update.get("capabilities").is_some_and(|v| v.is_object()) {
            update["capabilities"] = serde_json::json!({});
        }
        if matches!(
            update["state"]["state"].as_str(),
            Some("running" | "requires_action")
        ) {
            // Retain opaque metadata and extension fields on a known state.
            update["state"]["state"] = serde_json::json!("idle");
            update["state"]["stopReason"] = serde_json::json!("cancelled");
        }
    }
}
async fn cleanup_unpublished(path: &Path) -> ChatResult<()> {
    crate::persist::remove_session_artifacts(path).await?;
    remove_stage(&stage_path(path))?;
    sync_parent(path)?;
    retire_intent(path, "fork")
}
// Removing the retry authority is the last durable step. If the confirming
// directory sync fails, restore the marker rather than leaving an untracked
// uncertain transaction; restoration errors are reported explicitly.
fn retire_intent(path: &Path, kind: &str) -> ChatResult<()> {
    let destination = intent_path(path, kind);
    let intent = read_intent(&destination)?;
    remove_if_present(&destination)?;
    #[cfg(test)]
    let durable = fault::hit(path, fault::Point::IntentRetireSync).and_then(|_| sync_parent(path));
    #[cfg(not(test))]
    let durable = sync_parent(path);
    if let Err(error) = durable {
        return match write_intent_scoped(path,kind,&intent.session_id,intent.namespace.clone()) {
            Ok(())=>Err(error),
            Err(restore)=>Err(invalid(&format!("transaction intent retirement unconfirmed: {error}; intent restoration failed: {restore}")))
        };
    }
    Ok(())
}

fn remove_stage(stage: &Path) -> ChatResult<()> {
    match std::fs::symlink_metadata(stage) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
            std::fs::remove_dir_all(stage)?
        }
        Ok(_) => return Err(invalid("unsafe fork staging directory")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

#[cfg(test)]
mod fault {
    use super::*;
    use std::sync::{Arc, Mutex, OnceLock};
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(super) enum Point {
        BeforePublication,
        AfterPublication,
        PublicationSync,
        StagingCleanup,
        IntentRetireSync,
    }
    struct State {
        failures: Vec<(PathBuf, Point)>,
        invalidate: Vec<PathBuf>,
        pauses: Vec<(PathBuf, Point, Arc<Pause>)>,
    }
    fn state() -> &'static Mutex<State> {
        static STATE: OnceLock<Mutex<State>> = OnceLock::new();
        STATE.get_or_init(|| {
            Mutex::new(State {
                failures: vec![],
                invalidate: vec![],
                pauses: vec![],
            })
        })
    }
    pub(super) struct Pause {
        pub(super) reached: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    pub(super) fn fail(path: &Path, point: Point) {
        state().lock().unwrap().failures.push((path.into(), point));
    }
    pub(super) fn invalidate(path: &Path) {
        state().lock().unwrap().invalidate.push(path.into());
    }
    pub(super) fn pause(path: &Path) -> Arc<Pause> {
        pause_at(path, Point::BeforePublication)
    }
    pub(super) fn pause_at(path: &Path, point: Point) -> Arc<Pause> {
        let pause = Arc::new(Pause {
            reached: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        state()
            .lock()
            .unwrap()
            .pauses
            .push((path.into(), point, pause.clone()));
        pause
    }
    pub(super) fn source_resolved(path: &Path) -> ChatResult<()> {
        let remove = {
            let mut state = state().lock().unwrap();
            state
                .invalidate
                .iter()
                .position(|p| p == path)
                .map(|i| state.invalidate.remove(i))
                .is_some()
        };
        if remove {
            std::fs::remove_file(path)?;
        }
        Ok(())
    }
    pub(super) fn hit(path: &Path, point: Point) -> ChatResult<()> {
        let armed = {
            let mut state = state().lock().unwrap();
            state
                .failures
                .iter()
                .position(|(p, pt)| p == path && *pt == point)
                .map(|i| state.failures.remove(i))
                .is_some()
        };
        if armed {
            return Err(std::io::Error::other(format!(
                "injected transaction I/O failure: {point:?}"
            ))
            .into());
        }
        Ok(())
    }
    pub(super) async fn before_publication(path: &Path) -> ChatResult<()> {
        checkpoint(path, Point::BeforePublication).await
    }
    pub(super) async fn checkpoint(path: &Path, point: Point) -> ChatResult<()> {
        let pause = {
            let mut state = state().lock().unwrap();
            state
                .pauses
                .iter()
                .position(|(p, pt, _)| p == path && *pt == point)
                .map(|i| state.pauses.remove(i).2)
        };
        if let Some(pause) = pause {
            pause.reached.notify_one();
            pause.release.notified().await;
        }
        hit(path, point)
    }
}
#[cfg(test)]
mod transaction_boundary_tests {
    use super::*;
    async fn history() -> (
        tempfile::TempDir,
        SessionTransactions,
        String,
        PathBuf,
        SessionDescriptor,
    ) {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("work");
        std::fs::create_dir(&cwd).unwrap();
        let workspace = protocol::WorkspaceIdentity::new("test".into(), cwd, vec![]).unwrap();
        let layout = SessionStorageLayout {
            root: root.path().into(),
        };
        let (id, path) = crate::create_session(&layout, &workspace).unwrap();
        let writer = crate::ChatStateHandle::spawn(path.clone(), "system".into())
            .await
            .unwrap();
        writer.push_user_message("committed".into()).await.unwrap();
        writer.shutdown_history().await.unwrap();
        let target = SessionDescriptor {
            session_id: Uuid::now_v7().to_string(),
            workspace,
            title: None,
            updated_at: "2026-10-20T00:00:00Z".into(),
        };
        (root, SessionTransactions::new(layout), id, path, target)
    }

    #[tokio::test]
    async fn recover_finishes_a_picker_delete_for_history_without_a_catalog_entry() {
        let (_root, transactions, _id, registered, _target) = history().await;
        let legacy_path = registered.with_file_name(format!("{}.jsonl", Uuid::now_v7().simple()));
        std::fs::copy(&registered, &legacy_path).unwrap();
        let guard = DeleteGuard::prepare_at_path(&legacy_path).unwrap();
        assert!(session_deletion_pending(&legacy_path));
        drop(guard);

        assert_eq!(transactions.recover().await.unwrap(), 1);
        assert!(!legacy_path.exists());
        assert!(!session_deletion_pending(&legacy_path));
        assert!(registered.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn concurrent_picker_deletes_commit_once() {
        let (_root, _transactions, _id, path, _target) = history().await;
        let (first, second) = tokio::join!(
            delete_history_at_path(path.clone()),
            delete_history_at_path(path.clone()),
        );
        let results = [first, second];
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Ok(true)))
                .count(),
            1
        );
        assert!(results
            .iter()
            .all(|result| matches!(result, Ok(_) | Err(ChatError::WriterActive))));
        assert!(!path.exists());
        assert!(!session_deletion_pending(&path));
        assert!(!delete_history_at_path(path).await.unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn picker_recovery_leaves_a_running_delete_alone() {
        let (_root, _transactions, _id, path, _target) = history().await;
        let dir = path.parent().unwrap();
        let guard = DeleteGuard::prepare_at_path(&path).unwrap();

        recover_history_deletions(dir).await.unwrap();
        assert!(path.exists());
        assert!(session_deletion_pending(&path));
        drop(guard);

        recover_history_deletions(dir).await.unwrap();
        assert!(!path.exists());
        assert!(!session_deletion_pending(&path));
    }

    #[tokio::test]
    async fn stale_source_is_revalidated_after_acquiring_lease_before_any_intent() {
        for operation in ["prepare", "delete", "fork"] {
            let (_root, transactions, id, path, target) = history().await;
            let destination = transactions
                .layout
                .session_dir(&target.workspace)
                .unwrap()
                .join(format!("{}.jsonl", target.session_id));
            fault::invalidate(&path);
            let failed = match operation {
                "prepare" => transactions.prepare_delete(&id).is_err(),
                "delete" => transactions.delete(&id).await.is_err(),
                _ => transactions.fork(&id, target).await.is_err(),
            };
            assert!(failed, "stale {operation} source must fail");
            assert!(!intent_path(&path, "delete").exists());
            assert!(!intent_path(&destination, "fork").exists());
            assert!(!destination.exists());
        }
    }
    #[tokio::test]
    async fn durable_publication_faults_distinguish_rollback_from_committed_recovery() {
        for point in [
            fault::Point::BeforePublication,
            fault::Point::AfterPublication,
            fault::Point::PublicationSync,
            fault::Point::StagingCleanup,
            fault::Point::IntentRetireSync,
        ] {
            let (_root, transactions, id, path, target) = history().await;
            let destination = transactions
                .layout
                .session_dir(&target.workspace)
                .unwrap()
                .join(format!("{}.jsonl", target.session_id));
            fault::fail(&destination, point);
            let error = transactions.fork(&id, target).await.err().unwrap();
            let published = point != fault::Point::BeforePublication;
            assert_eq!(error.is_fork_published(), published, "{point:?}: {error}");
            assert_eq!(
                error.is_fork_confirmed_unpublished(),
                !published,
                "{point:?}: {error}"
            );
            assert_eq!(destination.exists(), published, "{point:?}: {error}");
            assert_eq!(
                intent_path(&destination, "fork").exists(),
                published,
                "{point:?}: intent follows confirmed cleanup"
            );
            if published {
                assert!(error.to_string().contains("committed"), "{error}");
                assert_eq!(transactions.recover().await.unwrap(), 1);
                let fork = crate::ChatStateHandle::load(destination.clone(), "system".into())
                    .await
                    .unwrap();
                assert!(fork
                    .items()
                    .await
                    .unwrap()
                    .iter()
                    .any(|i| matches!(i,ConversationItem::User(u) if u.content=="committed")));
                drop(fork);
            } else {
                assert_eq!(transactions.recover().await.unwrap(), 0);
            }
            assert!(!intent_path(&destination, "fork").exists());
            assert!(!stage_path(&destination).exists());
            assert!(path.exists());
        }
    }
    #[tokio::test]
    async fn dropped_prepublication_future_recovers_partial_copy_without_publishing() {
        let (_root, transactions, id, path, target) = history().await;
        let destination = transactions
            .layout
            .session_dir(&target.workspace)
            .unwrap()
            .join(format!("{}.jsonl", target.session_id));
        let pause = fault::pause(&destination);
        let worker = transactions.clone();
        let task = tokio::spawn(async move { worker.fork(&id, target).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), pause.reached.notified())
            .await
            .unwrap();
        task.abort();
        assert!(task.await.err().unwrap().is_cancelled());
        assert!(!destination.exists());
        assert!(intent_path(&destination, "fork").exists());
        assert_eq!(transactions.recover().await.unwrap(), 1);
        assert!(!stage_path(&destination).exists());
        assert!(!intent_path(&destination, "fork").exists());
        assert!(path.exists());
        let _lease = SessionWriteLease::acquire(&path).unwrap();
    }
    /// Actual second process, terminated by its parent at a transaction boundary.
    #[test]
    #[ignore = "launched by the parent transaction crash test"]
    fn crash_process_probe() {
        let Some(root) = std::env::var_os("CHAT_TXN_CRASH_ROOT") else {
            return;
        };
        let root = PathBuf::from(root);
        let source = std::env::var("CHAT_TXN_CRASH_SOURCE").unwrap();
        let target_id = std::env::var("CHAT_TXN_CRASH_TARGET").unwrap();
        let ready = PathBuf::from(std::env::var_os("CHAT_TXN_CRASH_READY").unwrap());
        let published = std::env::var_os("CHAT_TXN_CRASH_PUBLISHED").is_some();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let workspace =
                protocol::WorkspaceIdentity::new("test".into(), root.join("work"), vec![]).unwrap();
            let layout = SessionStorageLayout { root };
            let destination = layout
                .session_dir(&workspace)
                .unwrap()
                .join(format!("{target_id}.jsonl"));
            let target = SessionDescriptor {
                session_id: target_id,
                workspace,
                title: None,
                updated_at: "2026-10-20T00:00:00Z".into(),
            };
            let point = if published {
                fault::Point::AfterPublication
            } else {
                fault::Point::BeforePublication
            };
            let pause = fault::pause_at(&destination, point);
            let task = tokio::spawn(async move {
                SessionTransactions::new(layout).fork(&source, target).await
            });
            tokio::time::timeout(std::time::Duration::from_secs(5), pause.reached.notified())
                .await
                .unwrap();
            std::fs::write(ready, b"paused").unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            task.abort();
            panic!("parent did not terminate transaction process");
        });
    }
    #[tokio::test]
    async fn killed_process_recovers_before_and_after_real_publication_without_double_writer() {
        for published in [false, true] {
            let (root, transactions, id, path, target) = history().await;
            let destination = transactions
                .layout
                .session_dir(&target.workspace)
                .unwrap()
                .join(format!("{}.jsonl", target.session_id));
            let ready = root.path().join("crash.ready");
            let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
            command
                .kill_on_drop(true)
                .args([
                    "--exact",
                    "--ignored",
                    "session_transactions::transaction_boundary_tests::crash_process_probe",
                    "--test-threads=1",
                ])
                .env("CHAT_TXN_CRASH_ROOT", root.path())
                .env("CHAT_TXN_CRASH_SOURCE", id)
                .env("CHAT_TXN_CRASH_TARGET", target.session_id)
                .env("CHAT_TXN_CRASH_READY", &ready)
                .stdout(std::process::Stdio::null());
            command.env_remove("CHAT_TXN_CRASH_PUBLISHED");
            if published {
                command.env("CHAT_TXN_CRASH_PUBLISHED", "1");
            }
            let mut child = command.spawn().unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !ready.exists() {
                if std::time::Instant::now() > deadline {
                    let _ = child.kill().await;
                    panic!("crash helper did not reach boundary");
                }
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "crash helper exited early"
                );
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            assert!(matches!(
                SessionWriteLease::acquire(&path),
                Err(ChatError::WriterActive)
            ));
            assert!(matches!(
                SessionWriteLease::acquire(&destination),
                Err(ChatError::WriterActive)
            ));
            child.start_kill().unwrap();
            assert!(!child.wait().await.unwrap().success());
            assert_eq!(transactions.recover().await.unwrap(), 1);
            assert_eq!(destination.exists(), published);
            assert!(!stage_path(&destination).exists());
            assert!(!intent_path(&destination, "fork").exists());
            assert!(path.exists());
            let _source_lease = SessionWriteLease::acquire(&path).unwrap();
            if published {
                let branch = crate::ChatStateHandle::load(destination, "system".into())
                    .await
                    .unwrap();
                assert!(branch
                    .items()
                    .await
                    .unwrap()
                    .iter()
                    .any(|i| matches!(i,ConversationItem::User(u) if u.content=="committed")));
            }
        }
    }

    #[tokio::test]
    async fn deletion_retirement_sync_failure_restores_retry_authority() {
        let (_root, transactions, id, path, _target) = history().await;
        fault::fail(&path, fault::Point::IntentRetireSync);
        assert!(transactions.delete(&id).await.is_err());
        assert!(!path.exists());
        assert!(session_deletion_pending(&path));
        assert_eq!(transactions.recover().await.unwrap(), 1);
        assert!(!session_deletion_pending(&path));
    }
}

type ForkMappings = (
    BTreeMap<String, String>,
    BTreeMap<String, String>,
    BTreeMap<ForkIdentityKey, String>,
);
type ForkAgentEntries = BTreeMap<(PathBuf, String), (String, BTreeMap<String, String>)>;

struct ForkIds<'a> {
    source_id: &'a str,
    target_id: &'a str,
}

struct HistoryCopyPaths<'a> {
    source: &'a Path,
    staged: &'a Path,
    path: &'a Path,
}

#[allow(clippy::too_many_arguments)]
fn fork_journal(
    source: &Path,
    staged: &Path,
    ids: ForkIds<'_>,
    originals: &[ConversationItem],
    items: &mut [ConversationItem],
    tool_batches: &mut [Option<crate::ToolBatchRecord>],
    tool_result_bindings: &mut [Option<crate::ToolResultBinding>],
    source_namespace: Option<&str>,
    new_namespace: &str,
    orig_archive_len: usize,
    archive_len: usize,
    plan: &ForkCopyPlan,
) -> ChatResult<ForkMappings> {
    let ForkIds {
        source_id,
        target_id,
    } = ids;
    let source_path = source;
    use crate::projection::JournalLine;
    use protocol::{DisplaySource, ExecutionOwner};
    let journal = crate::ProjectionJournal::open(source)?;
    let mut snapshot = journal.transaction_snapshot_with_budget(plan.budget.as_ref())?;
    let legacy_rows = snapshot.header.packed_legacy_rows;
    // The budget bound for the actual decoded journal protects that owner.
    // Fund derived identity maps and writing separately, only while remapping.
    let remap = plan
        .budget
        .as_ref()
        .map(|budget| {
            let bound =
                crate::projection::allocation_bound(&snapshot.lines, budget.snapshot().max_bytes);
            // The serialized rows include the identity fields, but not the
            // independently cloned source path in each derived key. Allow
            // four keys per record plus three per structural field/element
            // (the counter charges 128 per delimiter), and up to three
            // display/turn/child keys per native history item.
            let path_owners = snapshot
                .lines
                .len()
                .saturating_mul(4)
                .saturating_add((bound / 128).saturating_mul(3))
                .saturating_add(items.len().saturating_mul(3))
                .saturating_add(4);
            let path_bytes = source_path.as_os_str().len().saturating_mul(path_owners);
            let bytes = bound
                .saturating_mul(4)
                .saturating_add(path_bytes)
                .saturating_add(65536);
            budget
                .try_reserve(0, bytes)
                .map_err(|_| ChatError::ContentBudgetExceeded)
        })
        .transpose()?;
    let lines = &mut snapshot.lines;
    let mut map = BTreeMap::<ForkIdentityKey, String>::new();
    let mut displays = BTreeMap::new();
    let mut children = BTreeMap::new();
    let root_source = DisplaySource {
        owner: ExecutionOwner {
            session_id: source_id.into(),
            executor_id: Some(source_id.into()),
            turn_id: None,
        },
        history_epoch: plan.epochs[source_path],
    };
    // Turn ids occur in both native client metadata and source-owner references.
    // Keep them separate from display ids even when the literal strings match.
    fn key(
        path: &Path,
        source: &DisplaySource,
        kind: ForkIdentityKind,
        id: &str,
        display_kind: &str,
    ) -> ForkIdentityKey {
        let is_display = kind == ForkIdentityKind::Display;
        let is_turn = kind == ForkIdentityKind::Turn;
        ForkIdentityKey {
            display_kind: is_display.then(|| display_kind.to_string()),
            history_path: path.into(),
            session: source.owner.session_id.clone(),
            executor: if is_display {
                if display_kind == "plan" {
                    Some(
                        source
                            .owner
                            .executor_id
                            .clone()
                            .unwrap_or_else(|| source.owner.session_id.clone()),
                    )
                } else {
                    source.owner.executor_id.clone()
                }
            } else if is_turn {
                Some(
                    source
                        .owner
                        .executor_id
                        .clone()
                        .unwrap_or_else(|| source.owner.session_id.clone()),
                )
            } else {
                None
            },
            epoch: if is_display || is_turn {
                source.history_epoch
            } else {
                0
            },
            turn: if is_display && display_kind != "plan" {
                source.owner.turn_id.clone()
            } else {
                None
            },
            kind,
            id: id.into(),
        }
    }
    fn allocate(
        plan: &ForkCopyPlan,
        path: &Path,
        map: &mut BTreeMap<ForkIdentityKey, String>,
        source: &DisplaySource,
        kind: ForkIdentityKind,
        id: &str,
        display_kind: &str,
    ) -> String {
        if kind == ForkIdentityKind::Display
            && display_kind == "user"
            && source.owner.turn_id.as_deref() == Some(id)
        {
            let value = allocate(plan, path, map, source, ForkIdentityKind::Turn, id, "");
            return map
                .entry(key(path, source, kind, id, display_kind))
                .or_insert(value)
                .clone();
        }
        if kind == ForkIdentityKind::Turn
            && source.history_epoch == plan.epochs[path]
            && source
                .owner
                .executor_id
                .as_deref()
                .is_none_or(|id| id == source.owner.session_id)
        {
            if let Some(value) = plan.turns.get(path).and_then(|turns| turns.get(id)) {
                return map
                    .entry(key(path, source, kind, id, display_kind))
                    .or_insert(value.clone())
                    .clone();
            }
        }
        map.entry(key(path, source, kind.clone(), id, display_kind))
            .or_insert_with(|| {
                if kind == ForkIdentityKind::Child {
                    new_child_id()
                } else {
                    new_display_id()
                }
            })
            .clone()
    }
    for (index, line) in lines.iter_mut().enumerate() {
        // An old v1 branch may still have its parent's wire message ID.
        // Reconcile before allocating the next branch's identities.
        line.align_v1_fork_chunk();
        let (id, source, payload, display_kind) = match &*line {
            JournalLine::Unknown(_) => continue,
            JournalLine::Reserve {
                id, source, kind, ..
            } => (id, source, None, kind),
            JournalLine::Record {
                id,
                source,
                payload,
                kind,
                ..
            } => (id, source, Some(payload), kind),
        };
        let display_kind = serde_json::to_value(display_kind)?
            .as_str()
            .unwrap_or_default()
            .to_string();
        allocate(
            plan,
            source_path,
            &mut map,
            source,
            ForkIdentityKind::Display,
            id,
            &display_kind,
        );
        if let Some(turn) = &source.owner.turn_id {
            allocate(
                plan,
                source_path,
                &mut map,
                source,
                ForkIdentityKind::Turn,
                turn,
                "",
            );
        }
        if let Some(child) = &source.owner.executor_id {
            if child != source_id {
                allocate(
                    plan,
                    source_path,
                    &mut map,
                    &root_source,
                    ForkIdentityKind::Child,
                    child,
                    "",
                );
            }
        }
        if let Some(payload) = payload {
            let mut ds = BTreeMap::new();
            let mut cs = BTreeMap::new();
            let packed = legacy_rows.is_some_and(|boundary| index >= boundary);
            collect_projection_ids(payload, source_id, &mut ds, &mut cs, packed);
            if let Some(id) = payload["nativeProjection"]["displayId"].as_str() {
                ds.insert(id.into(), String::new());
            }
            for id in ds.keys() {
                if source.owner.turn_id.as_deref() == Some(id)
                    && update_schema(payload, packed).is_some_and(|(_, kind)| {
                        matches!(
                            kind,
                            "session_message"
                                | "session_message_chunk"
                                | "user_message"
                                | "user_message_chunk"
                        )
                    })
                {
                    let turn = allocate(
                        plan,
                        source_path,
                        &mut map,
                        source,
                        ForkIdentityKind::Turn,
                        id,
                        "",
                    );
                    map.insert(
                        key(
                            source_path,
                            source,
                            ForkIdentityKind::Display,
                            id,
                            &display_kind,
                        ),
                        turn,
                    );
                } else {
                    allocate(
                        plan,
                        source_path,
                        &mut map,
                        source,
                        ForkIdentityKind::Display,
                        id,
                        &display_kind,
                    );
                }
            }
            for id in cs.keys() {
                allocate(
                    plan,
                    source_path,
                    &mut map,
                    &root_source,
                    ForkIdentityKind::Child,
                    id,
                    "",
                );
            }
        }
    }
    for (key, value) in map.iter_mut() {
        if key.kind == ForkIdentityKind::Child {
            if let Some(agent) = plan.agent(source_path, &key.id) {
                *value = agent;
            } else if let Some(native) = plan.executor(source_path, &key.id)? {
                *value = native;
            }
        }
    }
    // Validate in each original history independently, before replacing any
    // fallback-* IDs with fork-* IDs. Never infer from a fork ID or its text.
    let (archive, live) = items.split_at_mut(archive_len);
    for history in [archive, live] {
        for i in 0..history.len() {
            if protocol::RequestBuilder::is_compaction_display_copy(history, i) {
                crate::compact::mark_summary_copy(&mut history[i]);
            }
        }
    }
    for item in items.iter_mut() {
        match item {
            ConversationItem::Assistant(assistant) => {
                if let Some(display) = &mut assistant.display {
                    let old_source = display.source.clone();
                    display.id = allocate(
                        plan,
                        source_path,
                        &mut map,
                        &old_source,
                        ForkIdentityKind::Display,
                        &display.id,
                        "assistant",
                    );
                    if let Some(span) = &mut display.stream {
                        span.message_id = allocate(
                            plan,
                            source_path,
                            &mut map,
                            &old_source,
                            ForkIdentityKind::Display,
                            &span.message_id,
                            "assistant",
                        );
                    }
                    if let Some(turn) = &mut display.source.owner.turn_id {
                        *turn = allocate(
                            plan,
                            source_path,
                            &mut map,
                            &old_source,
                            ForkIdentityKind::Turn,
                            turn,
                            "",
                        );
                    }
                    if let Some(executor) = &mut display.source.owner.executor_id {
                        *executor = if let Some(native) = plan.executor(source_path, executor)? {
                            native
                        } else {
                            allocate(
                                plan,
                                source_path,
                                &mut map,
                                &root_source,
                                ForkIdentityKind::Child,
                                executor,
                                "",
                            )
                        };
                    }
                    display.source.owner.session_id = target_id.into();
                }
            }
            ConversationItem::User(user) => {
                if let Some(meta) = &mut user.client_message {
                    meta.message_id = allocate(
                        plan,
                        source_path,
                        &mut map,
                        &root_source,
                        ForkIdentityKind::Turn,
                        &meta.message_id,
                        "",
                    );
                }
            }
            ConversationItem::AgentMessage(msg) => {
                let old = msg.sender_session_id.clone();
                let remap_known = |sid: &str| -> Option<String> {
                    if sid == source_id {
                        return Some(target_id.to_string());
                    }
                    if let Some(agent) = plan.agent(source_path, sid) {
                        return Some(agent);
                    }
                    plan.nodes.values().find_map(|node| {
                        if node.source_agent.as_deref() == Some(sid) {
                            node.target_agent.clone()
                        } else if node.source_native == sid {
                            Some(node.target_native.clone())
                        } else {
                            None
                        }
                    })
                };
                if let Some(turn_id) = msg.turn_id.as_mut() {
                    if let Some((_, turns)) = plan.agents.get(&(source_path.into(), old.clone())) {
                        if let Some(turn) = turns.get(turn_id.as_str()) {
                            *turn_id = turn.clone();
                        }
                    }
                }
                msg.sender_session_id = remap_known(&old).unwrap_or_else(|| {
                    allocate(
                        plan,
                        source_path,
                        &mut map,
                        &root_source,
                        ForkIdentityKind::Child,
                        &old,
                        "",
                    )
                });
                map.insert(
                    key(
                        source_path,
                        &root_source,
                        ForkIdentityKind::ManagerAgent,
                        &old,
                        "",
                    ),
                    msg.sender_session_id.clone(),
                );
                if let Some(remapped_recipient) = remap_known(&msg.recipient_session_id) {
                    msg.recipient_session_id = remapped_recipient;
                }
            }
            _ => {}
        }
    }
    let mut batch_id_map = BTreeMap::<String, String>::new();
    // A migrated rewind archive can contain other allocators whose sequences
    // overlap the live one. Keep their copies out of the new live allocator.
    let source_prefix = source_namespace.map(|ns| format!("b:{ns}:"));
    let archive_namespace = Uuid::now_v7().simple();
    let mut remapped_entry_ids = BTreeMap::<(String, String), String>::new();
    for batch in tool_batches.iter_mut().flatten() {
        let mut owner = root_source.clone();
        owner.history_epoch = batch.history_epoch;
        owner.owner.executor_id = Some(batch.executor_id.clone());
        owner.owner.turn_id = Some(batch.turn_id.clone());

        let old_batch_id = batch.batch_id.clone();
        let ordinal = batch_id_map.len() + 1;
        batch.batch_id = batch_id_map
            .entry(old_batch_id.clone())
            .or_insert_with(|| {
                match source_prefix
                    .as_ref()
                    .and_then(|prefix| old_batch_id.strip_prefix(prefix))
                {
                    Some(sequence) => format!("b:{new_namespace}:{sequence}"),
                    None => format!("b:{archive_namespace}:{ordinal}"),
                }
            })
            .clone();

        batch.executor_id = if let Some(native) = plan.executor(source_path, &batch.executor_id)? {
            native
        } else {
            allocate(
                plan,
                source_path,
                &mut map,
                &root_source,
                ForkIdentityKind::Child,
                &batch.executor_id,
                "",
            )
        };
        batch.turn_id = allocate(
            plan,
            source_path,
            &mut map,
            &owner,
            ForkIdentityKind::Turn,
            &batch.turn_id,
            "",
        );
        for entry in &mut batch.entries {
            if let Some(display_id) = &mut entry.display_id {
                let mapped = allocate(
                    plan,
                    source_path,
                    &mut map,
                    &owner,
                    ForkIdentityKind::Display,
                    display_id,
                    "tool",
                );
                // Offsets can differ between the archived and compacted
                // windows. Both have already validated the same display ID.
                remapped_entry_ids
                    .insert((old_batch_id.clone(), display_id.clone()), mapped.clone());
                *display_id = mapped;
            }
        }
    }
    for binding in tool_result_bindings.iter_mut().flatten() {
        let old_batch_id = binding.batch_id.clone();
        binding.batch_id = batch_id_map
            .get(&old_batch_id)
            .cloned()
            .ok_or_else(|| invalid("tool result binding references unknown batch on fork"))?;
        binding.display_id = remapped_entry_ids
            .get(&(old_batch_id, binding.display_id.clone()))
            .cloned()
            .ok_or_else(|| invalid("tool result binding references unknown entry on fork"))?;
    }
    // .identity is an independent producer journal. Preserve unknown lines and
    // provider call correlations, changing only its documented identity fields.
    let mut identity_bytes = Vec::new();
    match open_regular(&identity_path(source)) {
        Ok(file) => {
            const MAX_IDENTITY_FILE_BYTES: usize = 16 * 1024 * 1024;
            let raw_bytes =
                crate::persist::read_opened_regular_bounded(file, MAX_IDENTITY_FILE_BYTES)
                    .map_err(|err| {
                        if err.kind() == std::io::ErrorKind::InvalidData {
                            ChatError::ContentBudgetExceeded
                        } else {
                            ChatError::Io(err)
                        }
                    })?;
            let raw = String::from_utf8(raw_bytes).map_err(|err| invalid(&err.to_string()))?;
            for line in raw.split_inclusive('\n') {
                let Ok(mut value) = serde_json::from_str::<serde_json::Value>(line) else {
                    identity_bytes.extend_from_slice(line.as_bytes());
                    continue;
                };
                if matches!(
                    value["kind"].as_str(),
                    Some(
                        "tool"
                            | "user"
                            | "assistant"
                            | "thought"
                            | "plan"
                            | "compaction"
                            | "child"
                            | "terminal"
                    )
                ) {
                    if let (Some(turn), Some(id)) =
                        (value["turn_id"].as_str(), value["display_id"].as_str())
                    {
                        let display_kind = match value["kind"].as_str().unwrap_or_default() {
                            "child" => "child_session",
                            kind => kind,
                        }
                        .to_string();
                        let mut owner = root_source.clone();
                        owner.owner.turn_id = Some(turn.into());
                        // Reuse the exact reserved source including its epoch.
                        let matching = map
                            .keys()
                            .filter(|k| {
                                k.kind == ForkIdentityKind::Display
                                    && k.display_kind.as_deref() == Some(display_kind.as_str())
                                    && k.session == source_id
                                    && k.executor.as_deref() == Some(source_id)
                                    && k.turn.as_deref() == Some(turn)
                                    && k.id == id
                            })
                            .cloned()
                            .collect::<Vec<_>>();
                        if matching.len() > 1 {
                            return Err(invalid("ambiguous producer identity epoch"));
                        }
                        if let Some(key) = matching.first() {
                            owner.history_epoch = key.epoch;
                        }
                        let display =
                            matching.first().map(|k| map[k].clone()).unwrap_or_else(|| {
                                allocate(
                                    plan,
                                    source_path,
                                    &mut map,
                                    &owner,
                                    ForkIdentityKind::Display,
                                    id,
                                    &display_kind,
                                )
                            });
                        value["turn_id"] = allocate(
                            plan,
                            source_path,
                            &mut map,
                            &owner,
                            ForkIdentityKind::Turn,
                            turn,
                            "",
                        )
                        .into();
                        value["display_id"] = display.into();
                        if let Some(new_batch_id) = value
                            .get("batch_id")
                            .and_then(|v| v.as_str())
                            .and_then(|id| batch_id_map.get(id))
                        {
                            value["batch_id"] = new_batch_id.clone().into();
                        }
                        identity_bytes.extend(serde_json::to_vec(&value)?);
                        identity_bytes.push(b'\n');
                        continue;
                    }
                }
                identity_bytes.extend_from_slice(line.as_bytes());
            }
            write_private_file(&identity_path(staged), &identity_bytes)?;
        }
        Err(ChatError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    // A legacy key is over the final native item, including paths and metadata.
    // Rebuild only hashes that actually match a source item and known role.
    use sha2::{Digest, Sha256};
    let mut legacy = BTreeMap::new();
    let visible_old = crate::compact::overlay_live_envelope(
        crate::compact::merge_rewind_history(
            &originals[..orig_archive_len],
            &originals[orig_archive_len..],
        ),
        &originals[orig_archive_len..],
    );
    let visible_new = crate::compact::overlay_live_envelope(
        crate::compact::merge_rewind_history(&items[..archive_len], &items[archive_len..]),
        &items[archive_len..],
    );
    let old_non_meta: Vec<(usize, &ConversationItem)> = visible_old
        .iter()
        .enumerate()
        .filter(|(_, item)| !matches!(item, ConversationItem::SessionMeta(_)))
        .collect();
    let new_non_meta: Vec<(usize, &ConversationItem)> = visible_new
        .iter()
        .enumerate()
        .filter(|(_, item)| !matches!(item, ConversationItem::SessionMeta(_)))
        .collect();
    let mut native_assistants = BTreeMap::new();
    let mut native_turn = String::new();
    let mut ordinal = 0u64;
    for ((_, old), (_, new)) in old_non_meta.iter().zip(&new_non_meta) {
        match old {
            ConversationItem::User(user) => {
                native_turn = user
                    .client_message
                    .as_ref()
                    .map(|m| m.message_id.clone())
                    .unwrap_or_default();
                ordinal = 0;
            }
            ConversationItem::Assistant(before) => {
                if let ConversationItem::Assistant(after) = new {
                    native_assistants.insert(
                        (native_turn.clone(), ordinal),
                        (
                            crate::assistant_projection_digest(before),
                            crate::assistant_projection_digest(after),
                        ),
                    );
                }
                ordinal += 1;
            }
            _ => {}
        }
    }
    for ((old_index, old), (new_index, new)) in old_non_meta.iter().zip(&new_non_meta) {
        let mut roles = vec!["user".to_string(), "assistant".into(), "orphan-tool".into()];
        if let ConversationItem::Assistant(assistant) = old {
            roles.extend((0..assistant.tool_calls.len()).map(|i| format!("tool-{i}")));
        }
        for role in roles {
            let before = format!("{old_index}:{role}:{}", serde_json::to_string(old)?);
            let after = format!("{new_index}:{role}:{}", serde_json::to_string(new)?);
            legacy.insert(
                format!("{:x}", Sha256::digest(before.as_bytes())),
                format!("{:x}", Sha256::digest(after.as_bytes())),
            );
        }
    }
    for (index, line) in lines.iter_mut().enumerate() {
        let (id, source, payload, display_kind) = match line {
            JournalLine::Unknown(_) => continue,
            JournalLine::Reserve {
                id, source, kind, ..
            } => (id, source, None, kind),
            JournalLine::Record {
                id,
                source,
                payload,
                kind,
                ..
            } => (id, source, Some(payload), kind),
        };
        let display_kind = serde_json::to_value(display_kind)?
            .as_str()
            .unwrap_or_default()
            .to_string();
        let old_source = source.clone();
        *id = map[&key(
            source_path,
            &old_source,
            ForkIdentityKind::Display,
            id,
            &display_kind,
        )]
            .clone();
        let mut scoped = BTreeMap::new();
        for (k, v) in &map {
            if k.kind == ForkIdentityKind::Display
                && k.display_kind.as_deref() == Some(display_kind.as_str())
                && k.session == old_source.owner.session_id
                && k.executor
                    == if display_kind == "plan" {
                        Some(
                            old_source
                                .owner
                                .executor_id
                                .clone()
                                .unwrap_or_else(|| old_source.owner.session_id.clone()),
                        )
                    } else {
                        old_source.owner.executor_id.clone()
                    }
                && k.epoch == old_source.history_epoch
                && k.turn
                    == if display_kind == "plan" {
                        None
                    } else {
                        old_source.owner.turn_id.clone()
                    }
            {
                scoped.insert(k.id.clone(), v.clone());
            }
            if k.kind == ForkIdentityKind::Child {
                scoped.insert(k.id.clone(), v.clone());
            }
        }
        scoped.insert(source_id.into(), target_id.into());
        if let Some(payload) = payload {
            let packed = legacy_rows.is_some_and(|boundary| index >= boundary);
            rewrite_projection(payload, &scoped, packed);
            if payload["acpChildAssociation"] == 1 {
                let old_parent = payload["parentPath"]
                    .as_str()
                    .map(PathBuf::from)
                    .ok_or_else(|| invalid("invalid child identity parent"))?;
                let old_agent = payload["agentId"]
                    .as_str()
                    .ok_or_else(|| invalid("invalid child identity agent"))?
                    .to_string();
                let parent = plan
                    .nodes
                    .get(&old_parent)
                    .ok_or_else(|| invalid("child identity parent outside fork tree"))?;
                let (agent, _) = plan
                    .agents
                    .get(&(old_parent, old_agent))
                    .ok_or_else(|| invalid("child identity outside fork tree"))?;
                payload["parentPath"] = serde_json::to_value(&parent.target_path)?;
                payload["parentNative"] = parent.target_native.clone().into();
                payload["agentId"] = agent.clone().into();
                if let Some(path) = payload["historyPath"].as_str() {
                    let child_path = PathBuf::from(path);
                    let node = plan
                        .nodes
                        .get(&child_path)
                        .ok_or_else(|| invalid("child executor outside fork tree"))?;
                    if let Some(turn) = payload["turnId"].as_str() {
                        if let Some(mapped) = plan
                            .turns
                            .get(&child_path)
                            .and_then(|turns| turns.get(turn))
                        {
                            payload["turnId"] = mapped.clone().into();
                        } else {
                            return Err(invalid("child turn identity missing from fork tree"));
                        }
                    }
                    if payload.get("executorId").is_some() {
                        payload["executorId"] = node.target_native.clone().into();
                    }
                    payload["historyPath"] = serde_json::to_value(&node.target_path)?;
                    payload["nativeId"] = node.target_native.clone().into();
                }
            }

            if payload.get("nativeProjection").is_some() {
                let binding = &mut payload["nativeProjection"];
                // A binding is written before native commit. Only a matching
                // committed source item authorizes a new digest; an orphan or
                // stale digest stays unverifiable under Task19 partial replay.
                if binding["kind"] == "assistant"
                    && old_source.history_epoch == plan.epochs[source_path]
                {
                    if let Some(ordinal) = binding["ordinal"].as_u64() {
                        let turn = old_source.owner.turn_id.clone().unwrap_or_default();
                        if let Some((before, after)) = native_assistants.get(&(turn, ordinal)) {
                            if binding["digest"].as_str() == Some(before) {
                                binding["digest"] = after.clone().into();
                            }
                        }
                    }
                }
                rewrite_field(binding, "displayId", &scoped);
            }
            if let Some(hash) = payload["legacyIdentityKey"].as_str() {
                if let Some(new) = legacy.get(hash) {
                    payload["legacyIdentityKey"] = new.clone().into();
                }
            }
        }
        source.owner.session_id = target_id.into();
        if let Some(executor) = &mut source.owner.executor_id {
            *executor = if let Some(native) = plan.executor(source_path, executor)? {
                native
            } else {
                map[&key(
                    source_path,
                    &root_source,
                    ForkIdentityKind::Child,
                    executor,
                    "",
                )]
                    .clone()
            };
        }
        if let Some(turn) = &mut source.owner.turn_id {
            *turn = map[&key(source_path, &old_source, ForkIdentityKind::Turn, turn, "")].clone();
        }
    }
    crate::ProjectionJournal::open(staged)?.write_transaction(&snapshot.header, &snapshot.lines)?;
    // Compatibility lookups are only supplied for unambiguous literals. The
    // typed map above is the authority for callers handling multiple owners.
    let mut ambiguous = BTreeSet::new();
    for (key, value) in &map {
        let table = if key.kind == ForkIdentityKind::Child {
            &mut children
        } else {
            &mut displays
        };
        if table.get(&key.id).is_some_and(|old| old != value) {
            ambiguous.insert((key.kind == ForkIdentityKind::Child, key.id.clone()));
        } else {
            table.insert(key.id.clone(), value.clone());
        }
    }
    for (child, id) in ambiguous {
        if child {
            children.remove(&id);
        } else {
            displays.remove(&id);
        }
    }
    if let Some(hold) = remap {
        plan.retain_projection_output(hold)?;
    }
    Ok((displays, children, map))
}

fn envelope_insert_index(slice: &[ConversationItem]) -> usize {
    if let Some(env_idx) = slice
        .iter()
        .position(ConversationItem::is_environment_context)
    {
        return env_idx + 1;
    }
    match slice.first() {
        Some(ConversationItem::System(_)) => 1,
        _ => 0,
    }
}

fn stamp_creation_source_segment(
    combined: &mut Vec<ConversationItem>,
    batches: &mut Vec<Option<crate::ToolBatchRecord>>,
    bindings: &mut Vec<Option<crate::ToolResultBinding>>,
    start: usize,
    len: usize,
    source: protocol::SessionCreationSource,
) -> usize {
    let mut updated = false;
    for item in &mut combined[start..start + len] {
        if let ConversationItem::SessionMeta(meta) = item {
            if meta.creation_source.is_some() {
                meta.creation_source = Some(source);
                updated = true;
            }
        }
    }
    if updated {
        return 0;
    }
    let insert_at = start + envelope_insert_index(&combined[start..start + len]);
    combined.insert(
        insert_at,
        ConversationItem::SessionMeta(protocol::SessionMetaItem {
            title: None,
            manual: false,
            creation_source: Some(source),
        }),
    );
    batches.insert(insert_at, None);
    bindings.insert(insert_at, None);
    1
}

fn stamp_fork_creation_source(
    combined: &mut Vec<ConversationItem>,
    batches: &mut Vec<Option<crate::ToolBatchRecord>>,
    bindings: &mut Vec<Option<crate::ToolResultBinding>>,
    archive_len: &mut usize,
    has_archive: bool,
    source: protocol::SessionCreationSource,
) {
    if has_archive && *archive_len > 0 {
        let delta =
            stamp_creation_source_segment(combined, batches, bindings, 0, *archive_len, source);
        *archive_len += delta;
    }
    let live_len = combined.len().saturating_sub(*archive_len);
    stamp_creation_source_segment(combined, batches, bindings, *archive_len, live_len, source);
}

async fn prepare_history_copy(
    paths: HistoryCopyPaths<'_>,
    ids: ForkIds<'_>,
    workspace: &protocol::WorkspaceIdentity,
    items: &mut Vec<ConversationItem>,
    raw_lines: &[Vec<u8>],
    plan: &ForkCopyPlan,
) -> ChatResult<ForkMappings> {
    prepare_history_copy_with_creation_source(paths, ids, workspace, items, raw_lines, plan, None)
        .await
}

async fn prepare_history_copy_with_creation_source(
    paths: HistoryCopyPaths<'_>,
    ids: ForkIds<'_>,
    workspace: &protocol::WorkspaceIdentity,
    items: &mut Vec<ConversationItem>,
    raw_lines: &[Vec<u8>],
    plan: &ForkCopyPlan,
    creation_source: Option<protocol::SessionCreationSource>,
) -> ChatResult<ForkMappings> {
    let HistoryCopyPaths {
        source,
        staged,
        path,
    } = paths;
    let ForkIds {
        source_id,
        target_id,
    } = ids;
    let source_transcript = crate::persist::read_jsonl_transcript(source)?;
    let rewind_path = crate::persist::rewind_history_path(source);
    let archive = match open_regular(&rewind_path) {
        Ok(_) => Some(crate::persist::read_jsonl_transcript(&rewind_path)?),
        Err(ChatError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let orig_archive_len = archive.as_ref().map_or(0, |archive| archive.items.len());
    let mut archive_len = orig_archive_len;
    let mut combined = archive
        .as_ref()
        .map(|archive| archive.items.clone())
        .unwrap_or_default();
    combined.extend_from_slice(items);
    let mut combined_batches = archive
        .as_ref()
        .map(|archive| archive.tool_batches.clone())
        .unwrap_or_default();
    let mut combined_bindings = archive
        .as_ref()
        .map(|archive| archive.tool_result_bindings.clone())
        .unwrap_or_default();
    let source_has_v4 = source_transcript.version >= crate::persist::JSONL_SCHEMA_VERSION
        || source_transcript.watermark.is_some()
        || source_transcript.tool_batches.iter().any(Option::is_some)
        || source_transcript
            .tool_result_bindings
            .iter()
            .any(Option::is_some);
    if source_transcript.items == *items {
        combined_batches.extend(source_transcript.tool_batches.clone());
        combined_bindings.extend(source_transcript.tool_result_bindings.clone());
    } else if source_has_v4 {
        let mut live_batches = vec![None; items.len()];
        let mut live_bindings = vec![None; items.len()];
        let limit = items.len().min(source_transcript.items.len());
        let mut matched = 0usize;
        while matched < limit && items[matched] == source_transcript.items[matched] {
            live_batches[matched] = source_transcript.tool_batches[matched].clone();
            live_bindings[matched] = source_transcript.tool_result_bindings[matched].clone();
            matched += 1;
        }
        if matched < items.len() {
            if !source_transcript.items[..matched]
                .iter()
                .all(crate::identity_batch::is_leading_envelope_item)
            {
                return Err(invalid(
                    "fork history diverged from persisted transcript identities",
                ));
            }
            let mut src_start = matched;
            while src_start < source_transcript.items.len()
                && crate::identity_batch::is_leading_envelope_item(
                    &source_transcript.items[src_start],
                )
            {
                src_start += 1;
            }
            let mut dst_start = matched;
            while dst_start < items.len()
                && crate::identity_batch::is_leading_envelope_item(&items[dst_start])
            {
                dst_start += 1;
            }
            let remaining = items.len() - dst_start;
            if (src_start == matched && dst_start == matched)
                || src_start + remaining > source_transcript.items.len()
                || items[dst_start..] != source_transcript.items[src_start..src_start + remaining]
            {
                return Err(invalid(
                    "fork history diverged from persisted transcript identities",
                ));
            }
            live_batches[dst_start..(dst_start + remaining)].clone_from_slice(
                &source_transcript.tool_batches[src_start..(src_start + remaining)],
            );
            live_bindings[dst_start..(dst_start + remaining)].clone_from_slice(
                &source_transcript.tool_result_bindings[src_start..(src_start + remaining)],
            );
        }
        crate::identity_batch::sanitize_history_identities(
            items,
            &mut live_batches,
            &mut live_bindings,
        )?;
        combined_batches.extend(live_batches);
        combined_bindings.extend(live_bindings);
    } else {
        combined_batches.resize_with(combined.len(), || None);
        combined_bindings.resize_with(combined.len(), || None);
    }
    let output_items = items;
    let originals = combined.clone();
    if let Some(source) = creation_source {
        stamp_fork_creation_source(
            &mut combined,
            &mut combined_batches,
            &mut combined_bindings,
            &mut archive_len,
            archive.as_ref().is_some_and(|a| !a.items.is_empty()),
            source,
        );
    }
    let items = combined.as_mut_slice();
    // Only committed references are copied; orphaned staging files and
    // unreferenced client material never become branch attachments.
    let mut image_names = BTreeSet::new();
    let mut client_names = BTreeSet::new();
    let client_store = crate::ClientContentStore::open(source)?;
    for item in items.iter() {
        if let ConversationItem::User(user) = item {
            if let Some(meta) = &user.client_message {
                let reference = &meta.content_ref;
                // Validate through the bounded no-follow copy path first;
                // loading then verifies the committed hash and schema.
                let dir = crate::client_content::client_dir_for(source);
                let meta = std::fs::symlink_metadata(&dir)?;
                if !meta.is_dir() || meta.file_type().is_symlink() {
                    return Err(invalid("unsafe client directory"));
                }
                let resolved = client_store.resolve(reference)?;
                let _ = open_regular(&resolved)?;
                if let Some(budget) = &plan.budget {
                    let _validated = client_store.load_budgeted(reference, budget).await?;
                } else {
                    client_store.load(reference).await?;
                }
                client_names.insert(reference.relative_path.clone());
            }
        }
        let images = match item {
            ConversationItem::User(user) => Some(&user.images),
            ConversationItem::ToolResult(tool) => Some(&tool.images),
            _ => None,
        };
        if let Some(images) = images {
            for image in images {
                if let ImageRef::Path { path: stored } = image {
                    let original = crate::images::image_dir_for(source);
                    let relative = Path::new(stored)
                        .strip_prefix(&original)
                        .map_err(|_| invalid("image outside session ownership"))?;
                    let name = relative
                        .to_str()
                        .ok_or_else(|| invalid("invalid image name"))?;
                    if relative.components().count() != 1 {
                        return Err(invalid("invalid image reference"));
                    }
                    image_names.insert(name.to_string());
                }
            }
        }
    }
    copy_references(
        &crate::images::image_dir_for(source),
        &crate::images::image_dir_for(staged),
        &image_names,
    )?;
    copy_references(
        &crate::client_content::client_dir_for(source),
        &crate::client_content::client_dir_for(staged),
        &client_names,
    )?;
    let original_images = crate::images::image_dir_for(source);
    let final_images = crate::images::image_dir_for(path);
    for item in items.iter_mut() {
        let images = match item {
            ConversationItem::User(user) => Some(&mut user.images),
            ConversationItem::ToolResult(tool) => Some(&mut tool.images),
            _ => None,
        };
        if let Some(images) = images {
            for image in images {
                if let ImageRef::Path { path: stored } = image {
                    if let Ok(relative) = Path::new(stored).strip_prefix(&original_images) {
                        *stored = final_images.join(relative).to_string_lossy().into_owned();
                    }
                }
            }
        }
    }
    crate::catalog::write_session_manifest(staged, workspace, false)?;
    let mut new_namespace = Uuid::now_v7().simple().to_string();
    if let Some(old_wm) = &source_transcript.watermark {
        while new_namespace == old_wm.namespace {
            new_namespace = Uuid::now_v7().simple().to_string();
        }
    }
    if let Some(arch_wm) = archive.as_ref().and_then(|a| a.watermark.as_ref()) {
        while new_namespace == arch_wm.namespace
            || source_transcript
                .watermark
                .as_ref()
                .is_some_and(|w| new_namespace == w.namespace)
        {
            new_namespace = Uuid::now_v7().simple().to_string();
        }
    }
    let mappings = fork_journal(
        source,
        staged,
        ForkIds {
            source_id,
            target_id,
        },
        &originals,
        items,
        &mut combined_batches,
        &mut combined_bindings,
        source_transcript
            .watermark
            .as_ref()
            .map(|w| w.namespace.as_str()),
        &new_namespace,
        orig_archive_len,
        archive_len,
        plan,
    )?;
    *output_items = items[archive_len..].to_vec();
    let target_watermark = source_transcript.watermark.as_ref().map(|wm| {
        let mut cloned = wm.clone();
        cloned.namespace = new_namespace.clone();
        cloned
    });
    let main_v4 = crate::persist::V4WriteView {
        version_floor: source_transcript
            .version
            .max(crate::persist::ROUTE_FREE_SCHEMA_VERSION),
        watermark: target_watermark.as_ref(),
        tool_batches: &combined_batches[archive_len..],
        tool_result_bindings: &combined_bindings[archive_len..],
    };
    crate::persist::write_jsonl_file_atomic_keeping_raw_v4(
        staged,
        output_items,
        raw_lines,
        main_v4,
    )
    .await?;
    if let Some(archive) = archive {
        let arch_wm = archive.watermark.as_ref().map(|wm| {
            let mut cloned = wm.clone();
            cloned.namespace = new_namespace.clone();
            cloned
        });
        let arch_v4 = crate::persist::V4WriteView {
            version_floor: archive
                .version
                .max(crate::persist::ROUTE_FREE_SCHEMA_VERSION),
            watermark: arch_wm.as_ref(),
            tool_batches: &combined_batches[..archive_len],
            tool_result_bindings: &combined_bindings[..archive_len],
        };
        crate::persist::write_jsonl_file_atomic_keeping_raw_v4(
            &crate::persist::rewind_history_path(staged),
            &items[..archive_len],
            &archive.skipped_raw_lines,
            arch_v4,
        )
        .await?;
    }

    let mut meta = crate::usage::read_meta(&crate::usage::meta_path_for(source))?
        .filter(|meta| meta.schema_version == crate::persist::META_SCHEMA_VERSION)
        .unwrap_or_else(|| {
            crate::usage::SessionMeta::new(
                crate::rewind::next_index_from_items(output_items).max(1),
                output_items.len() as u64,
                crate::usage::TokenLedger::reseeded_for_items(output_items),
            )
        });
    meta.reset_for_history_fork(items);
    meta.usage.reset_cache_usage_for_fork();
    let source_stem = source.file_stem().and_then(|stem| stem.to_str());
    meta.cache_lineage = meta.cache_lineage.for_history_fork(source_stem);
    crate::usage::write_meta_file(&crate::usage::meta_path_for(staged), &meta)?;
    Ok(mappings)
}

fn prepare_children<'a>(
    tree: &'a protocol::ForkTree,
    staged: &'a Path,
    final_path: &'a Path,
    workspace: &'a protocol::WorkspaceIdentity,
    children: &'a mut BTreeMap<String, String>,
    identities: &'a mut BTreeMap<ForkIdentityKey, String>,
    plan: &'a ForkCopyPlan,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ChatResult<()>> + Send + 'a>> {
    Box::pin(async move {
        let parent = final_path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| invalid("invalid native parent"))?;
        let source_parent = plan
            .nodes
            .values()
            .find(|node| node.target_path == final_path)
            .ok_or_else(|| invalid("missing parent copy identity"))?
            .source_path
            .clone();
        for child in &tree.interrupted {
            let (agent, turns) = &plan.agents[&(source_parent.clone(), child.agent_id.clone())];
            let stage_dir = staged
                .parent()
                .ok_or_else(|| invalid("missing stage parent"))?
                .join("subagents")
                .join(parent);
            crate::persist::ensure_private_session_dir(&stage_dir)?;
            let record = child.metadata.remap(agent, parent, None, turns);
            write_private_file(
                &stage_dir.join(format!("{agent}.meta.json")),
                &serde_json::to_vec(&record)?,
            )?;
            identities.insert(
                ForkIdentityKey {
                    display_kind: None,
                    history_path: source_parent.clone(),
                    session: child.parent_native_id.clone(),
                    executor: None,
                    epoch: 0,
                    turn: None,
                    kind: ForkIdentityKind::ManagerAgent,
                    id: child.agent_id.clone(),
                },
                agent.clone(),
            );
            sync_directory(&stage_dir)?;
        }
        for child in &tree.children {
            let old = child
                .history
                .path
                .file_stem()
                .and_then(|s| s.to_str())
                .ok_or_else(|| invalid("invalid child native id"))?;
            let node = &plan.nodes[&child.history.path];
            let native = node.target_native.clone();
            let agent = node
                .target_agent
                .clone()
                .ok_or_else(|| invalid("missing manager identity"))?;
            children.insert(child.agent_id.clone(), agent.clone());
            let stage_dir = staged
                .parent()
                .ok_or_else(|| invalid("missing stage parent"))?
                .join("subagents")
                .join(parent);
            let final_dir = final_path
                .parent()
                .ok_or_else(|| invalid("missing target parent"))?
                .join("subagents")
                .join(parent);
            crate::persist::ensure_private_session_dir(&stage_dir)?;
            let child_stage = stage_dir.join(format!("{native}.jsonl"));
            let child_final = final_dir.join(format!("{native}.jsonl"));
            let mut items = child.history.items.clone();
            let (_, mut local_children, local_ids) = prepare_history_copy(
                HistoryCopyPaths {
                    source: &child.history.path,
                    staged: &child_stage,
                    path: &child_final,
                },
                ForkIds {
                    source_id: old,
                    target_id: &native,
                },
                workspace,
                &mut items,
                &child.history.raw_lines,
                plan,
            )
            .await?;
            identities.extend(local_ids);
            identities.insert(
                ForkIdentityKey {
                    display_kind: None,
                    history_path: child.history.path.clone(),
                    session: child.parent_native_id.clone(),
                    executor: Some(old.into()),
                    epoch: 0,
                    turn: None,
                    kind: ForkIdentityKind::NativeSession,
                    id: old.into(),
                },
                native.clone(),
            );
            let record = child.metadata.remap(
                &agent,
                parent,
                Some(&child_final),
                &plan.turns[&child.history.path],
            );
            write_private_file(
                &stage_dir.join(format!("{agent}.meta.json")),
                &serde_json::to_vec(&record)?,
            )?;
            prepare_children(
                &child.descendants,
                &child_stage,
                &child_final,
                workspace,
                &mut local_children,
                identities,
                plan,
            )
            .await?;
            sync_directory(&stage_dir)?;
        }
        Ok(())
    })
}

pub(crate) fn fork_identity_path(path: &Path) -> PathBuf {
    path.with_file_name(format!(
        "{}.fork-identities.json",
        path.file_name().unwrap_or_default().to_string_lossy()
    ))
}

fn lock_descendant_writers(root: &Path) -> ChatResult<Vec<SessionWriteLease>> {
    fn scan(dir: &Path, paths: &mut BTreeSet<PathBuf>) -> ChatResult<()> {
        let meta = match std::fs::symlink_metadata(dir) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        if meta.file_type().is_symlink() {
            return Err(invalid("unsafe child transaction directory"));
        }
        if !meta.is_dir() {
            return Err(invalid("invalid child transaction directory"));
        }
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let meta = entry.file_type()?;
            if meta.is_symlink() {
                return Err(invalid("unsafe child transaction artifact"));
            }
            if meta.is_dir() {
                scan(&entry.path(), paths)?;
            } else {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.ends_with(".jsonl") {
                    paths.insert(entry.path());
                } else if let Some(name) = name
                    .strip_suffix(".writer.lock")
                    .filter(|n| n.ends_with(".jsonl"))
                {
                    paths.insert(entry.path().with_file_name(name));
                }
            }
        }
        Ok(())
    }
    let mut paths = BTreeSet::new();
    if let (Some(parent), Some(stem)) = (root.parent(), root.file_stem()) {
        let container = parent.join("subagents");
        if std::fs::symlink_metadata(&container).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(invalid("unsafe child transaction container"));
        }
        scan(&container.join(stem), &mut paths)?;
    }
    paths
        .into_iter()
        .map(|path| SessionWriteLease::acquire(&path))
        .collect()
}

/// This layer verifies completeness by owned artifact names, without parsing
/// shell metadata. The shell supplies typed metadata and direct-parent proof.
fn validate_complete_tree(root: &Path, tree: &protocol::ForkTree) -> ChatResult<()> {
    let parent = root
        .parent()
        .ok_or_else(|| invalid("missing source parent"))?;
    let native = root
        .file_stem()
        .ok_or_else(|| invalid("missing source native id"))?;
    let container = parent.join("subagents");
    if std::fs::symlink_metadata(&container)
        .is_ok_and(|m| m.file_type().is_symlink() || !m.is_dir())
    {
        return Err(invalid("unsafe child history container"));
    }
    let dir = container.join(native);
    let meta = match std::fs::symlink_metadata(&dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if tree.children.is_empty() && tree.interrupted.is_empty() {
                return Ok(());
            }
            return Err(invalid("child snapshot authority disappeared"));
        }
        Err(e) => return Err(e.into()),
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(invalid("unsafe child history directory"));
    }
    let paths = tree
        .children
        .iter()
        .map(|c| c.history.path.clone())
        .collect::<BTreeSet<_>>();
    let records = tree
        .children
        .iter()
        .map(|c| c.agent_id.as_str())
        .chain(tree.interrupted.iter().map(|c| c.agent_id.as_str()))
        .collect::<BTreeSet<_>>();
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            return Err(invalid("unsafe child history artifact"));
        }
        if kind.is_dir() && entry.file_name() == "subagents" {
            for descendants in std::fs::read_dir(entry.path())? {
                let descendants = descendants?;
                if descendants.file_type()?.is_symlink() || !descendants.file_type()?.is_dir() {
                    return Err(invalid("unsafe descendant history directory"));
                }
                if !tree.children.iter().any(|child| {
                    child.history.path.file_stem() == Some(descendants.file_name().as_os_str())
                }) {
                    return Err(invalid(
                        "complete child tree snapshot required: orphan descendant parent",
                    ));
                }
            }
        }
        if !kind.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.ends_with(".jsonl") && !paths.contains(&entry.path()) {
            return Err(invalid(
                "complete child tree snapshot required: native child has no snapshot",
            ));
        }
        if let Some(id) = name
            .strip_suffix(".meta.json")
            .filter(|id| !id.contains('.'))
        {
            if !records.contains(id) {
                return Err(invalid(
                    "complete child tree snapshot required: child metadata has no snapshot",
                ));
            }
        }
    }
    for child in &tree.children {
        if child.history.path.parent() != Some(dir.as_path()) {
            return Err(invalid("child snapshot path is outside its direct parent"));
        }
        validate_complete_tree(&child.history.path, &child.descendants)?;
    }
    Ok(())
}

#[cfg(test)]
mod task21_bounded_read_tests {
    use super::*;
    #[test]
    fn reserved_read_rejects_actual_growth_and_short_read_and_releases_credit() {
        for grow in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("history.jsonl");
            std::fs::write(&path, b"original bytes").unwrap();
            let budget = protocol::ContentBudget::new(100, 1024 * 1024);
            let result = SessionTransactions::read_owned_file_reserved_after_scan(
                &path,
                Some(&budget),
                || {
                    if grow {
                        std::fs::OpenOptions::new()
                            .append(true)
                            .open(&path)
                            .unwrap()
                            .write_all(b" appended after scan")
                            .unwrap();
                    } else {
                        std::fs::OpenOptions::new()
                            .write(true)
                            .open(&path)
                            .unwrap()
                            .set_len(2)
                            .unwrap();
                    }
                },
            );
            assert!(result.is_err());
            assert_eq!(budget.snapshot().bytes, 0);
        }
    }
    #[test]
    fn reserved_read_scan_is_bounded_before_allocation_and_rejects_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        std::fs::write(&path, vec![b'x'; 16384]).unwrap();
        let budget = protocol::ContentBudget::new(100, 128);
        assert!(SessionTransactions::read_owned_file_reserved(&path, Some(&budget)).is_err());
        assert_eq!(budget.snapshot().bytes, 0);
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert!(SessionTransactions::read_owned_file_reserved(&link, None).is_err());
        }
    }

    #[tokio::test]
    async fn pc_lineage_history_fork() {
        for (source_meta, expected_ordinary, expected_shared) in [
            (None, "src", None),
            (Some((None, Some("family"))), "src", Some("family")),
            (
                Some((Some("original"), Some("family"))),
                "original",
                Some("family"),
            ),
            (Some((Some("original"), None)), "original", None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("src.jsonl");
            let target = dir.path().join("dst.jsonl");
            let staged = dir.path().join("staged.jsonl");
            let chat = crate::ChatStateHandle::spawn(source.clone(), "sys".into())
                .await
                .unwrap();
            chat.push_item(ConversationItem::user("hi")).await.unwrap();
            chat.shutdown_history().await.unwrap();
            if let Some((ordinary, shared)) = source_meta {
                let mut ledger = crate::usage::TokenLedger::reseeded_for_items(
                    &crate::persist::read_jsonl_transcript(&source)
                        .unwrap()
                        .items,
                );
                ledger.record_usage(
                    &protocol::TokenUsage {
                        input_tokens: Some(80),
                        cached_input_tokens: Some(20),
                        output_tokens: Some(2),
                        completeness: protocol::UsageCompleteness::Complete,
                        ..Default::default()
                    },
                    10,
                    2,
                );
                std::fs::write(
                    crate::usage::meta_path_for(&source),
                    serde_json::to_vec(&serde_json::json!({
                        "usage": ledger,
                        "schema_version": crate::persist::META_SCHEMA_VERSION,
                        "next_prompt_index": 2,
                        "jsonl_item_count": 2,
                        "notice_receipts": {"source-receipt": 1},
                        "inherited_prompt_cache_key": ordinary,
                        "task_prompt_cache_key": shared
                    }))
                    .unwrap(),
                )
                .unwrap();
            } else {
                // User appends now persist observation cuts. Exercise the
                // legacy no-sidecar fork explicitly after the writer stops.
                std::fs::remove_file(crate::usage::meta_path_for(&source)).unwrap();
            }

            let mut items = crate::persist::read_jsonl_transcript(&source)
                .unwrap()
                .items;
            let plan =
                ForkCopyPlan::new(&source, &target, &protocol::ForkTree::default(), None).unwrap();
            let workspace =
                protocol::WorkspaceIdentity::new("test".into(), dir.path().into(), vec![]).unwrap();
            prepare_history_copy(
                HistoryCopyPaths {
                    source: &source,
                    staged: &staged,
                    path: &target,
                },
                ForkIds {
                    source_id: "src",
                    target_id: "dst",
                },
                &workspace,
                &mut items,
                &[],
                &plan,
            )
            .await
            .unwrap();

            let sidecar: serde_json::Value = serde_json::from_slice(
                &std::fs::read(crate::usage::meta_path_for(&staged)).unwrap(),
            )
            .unwrap();
            assert_eq!(sidecar["inherited_prompt_cache_key"], expected_ordinary);
            assert_eq!(
                sidecar
                    .get("task_prompt_cache_key")
                    .and_then(serde_json::Value::as_str),
                expected_shared
            );
            assert_eq!(sidecar["notice_receipts"], serde_json::json!({}));
            assert_eq!(sidecar["jsonl_item_count"], 2);
            assert_eq!(sidecar["usage"]["usage_anchor_item_count"], 2);
            assert_eq!(sidecar["usage"]["total_input_tokens"], 0);
            assert_eq!(sidecar["usage"]["total_cached_input_tokens"], 0);
            assert!(sidecar["usage"]["last_input_tokens"].is_null());
            assert!(sidecar["usage"]["last_cached_input_tokens"].is_null());
            if source_meta.is_some() {
                assert_eq!(sidecar["usage"]["authoritative_total"], 82);
                let source_meta = crate::usage::read_meta(&crate::usage::meta_path_for(&source))
                    .unwrap()
                    .unwrap();
                assert_eq!(source_meta.usage.total_input_tokens, 80);
                assert_eq!(source_meta.usage.total_cached_input_tokens, 20);
            }
            assert!(!crate::usage::meta_path_for(&target).exists());
        }
    }

    #[tokio::test]
    async fn v4_fork_preserves_distinct_migrated_and_clipped_archive_calls() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/tests/fixtures");
        for (stem, captured, expected_batches) in [
            ("migrated_v4", false, 3),
            ("migrated_v4", true, 3),
            ("clipped_v4", false, 2),
            ("clipped_v4", true, 2),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let original = dir.path().join(format!("{stem}.jsonl"));
            for suffix in ["", ".rewind_history"] {
                let name = format!("{stem}.jsonl{suffix}");
                std::fs::copy(fixtures.join(&name), dir.path().join(&name)).unwrap();
            }
            let workspace =
                protocol::WorkspaceIdentity::new("test".into(), dir.path().to_path_buf(), vec![])
                    .unwrap();
            let mut source = original;
            let mut previous = std::collections::BTreeSet::new();
            for name in ["first", "second"] {
                let chat = crate::ChatStateHandle::load(source.clone(), "fixture".into())
                    .await
                    .unwrap();
                let replay = chat.replay_history_bundle().await.unwrap();
                assert_eq!(replay.observed_calls().len(), 3);
                if captured {
                    chat.capture_rewind_history(&chat.items().await.unwrap())
                        .await
                        .unwrap();
                }
                chat.shutdown_history().await.unwrap();

                let target = dir.path().join(format!("{name}.jsonl"));
                let source_id = source.file_stem().unwrap().to_str().unwrap();
                let plan =
                    ForkCopyPlan::new(&source, &target, &protocol::ForkTree::default(), None)
                        .unwrap();
                let mut items = crate::persist::read_jsonl_transcript(&source)
                    .unwrap()
                    .items;
                prepare_history_copy(
                    HistoryCopyPaths {
                        source: &source,
                        staged: &target,
                        path: &target,
                    },
                    ForkIds {
                        source_id,
                        target_id: name,
                    },
                    &workspace,
                    &mut items,
                    &[],
                    &plan,
                )
                .await
                .unwrap();
                let chat = crate::ChatStateHandle::load(target.clone(), "fixture".into())
                    .await
                    .unwrap();
                let replay = chat.replay_history_bundle().await.unwrap();
                assert_eq!(replay.observed_calls().len(), 3, "captured={captured}");
                let batches: std::collections::BTreeSet<_> = replay
                    .tool_batches
                    .iter()
                    .map(|(_, b)| b.batch_id.clone())
                    .collect();
                assert_eq!(batches.len(), expected_batches);
                assert_eq!(
                    replay
                        .tool_result_bindings
                        .iter()
                        .map(|(_, r)| &r.display_id)
                        .collect::<BTreeSet<_>>()
                        .len(),
                    3
                );
                assert!(previous.is_disjoint(&batches));
                previous = batches;
                chat.shutdown_history().await.unwrap();
                source = target;
            }
        }
    }

    #[tokio::test]
    async fn v4_fork_creates_independent_namespace_and_remaps_display_ids() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.jsonl");
        let dst = dir.path().join("dst.jsonl");
        let staged = dir.path().join("staged.jsonl");
        let chat = crate::handle::ChatStateHandle::spawn(src.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_item(ConversationItem::user("hi")).await.unwrap();
        let snap = chat.snapshot_for_compact().await.unwrap();
        let committed = chat
            .commit_sample_with_batch(
                crate::RequestAnchor {
                    history_epoch: snap.history_epoch,
                    item_count: snap.items.len() as u64,
                    notice_seq: snap.notice_seq,
                },
                vec![ConversationItem::assistant(
                    "",
                    vec![protocol::ToolCall {
                        id: "c1".into(),
                        name: "read_file".into(),
                        arguments: "{}".into(),
                    }],
                )],
                protocol::TokenUsage::default(),
                "",
                None,
                Some(crate::ToolBatchRequest {
                    mode: crate::ToolBatchMode::Normal,
                    turn_id: "p1".into(),
                    executor_id: "exec".into(),
                    session_id: "src".into(),
                }),
            )
            .await
            .unwrap();
        let src_batch = committed.tool_batch.unwrap();
        let old_display_id = src_batch.entries[0].display_id.clone().unwrap();
        chat.push_tool_result_with_binding(
            protocol::ToolResultItem {
                ok: Some(true),
                tool_call_id: "c1".into(),
                content: "ok".into(),
                images: vec![],
                display: None,
                outcome: None,
                control: None,
            },
            Some(crate::ToolResultBinding {
                version: crate::TOOL_RESULT_BINDING_VERSION,
                batch_id: src_batch.batch_id.clone(),
                assistant_offset: 0,
                raw_index: 0,
                display_id: old_display_id.clone(),
                provider_call_id: "c1".into(),
                source: crate::ToolResultSource::Observed,
            }),
        )
        .await
        .unwrap();
        chat.shutdown_history().await.unwrap();

        let src_transcript = crate::persist::read_jsonl_transcript(&src).unwrap();
        let src_ns = src_transcript.watermark.as_ref().unwrap().namespace.clone();
        let mut items = src_transcript.items.clone();
        let plan = ForkCopyPlan::new(&src, &dst, &protocol::ForkTree::default(), None).unwrap();
        let workspace =
            protocol::WorkspaceIdentity::new("test".into(), dir.path().to_path_buf(), vec![])
                .unwrap();
        let mappings = prepare_history_copy(
            HistoryCopyPaths {
                source: &src,
                staged: &staged,
                path: &dst,
            },
            ForkIds {
                source_id: "src",
                target_id: "dst",
            },
            &workspace,
            &mut items,
            &[],
            &plan,
        )
        .await
        .unwrap();

        let forked = crate::persist::read_jsonl_transcript(&staged).unwrap();
        assert_eq!(forked.version, crate::persist::JSONL_SCHEMA_VERSION);
        let new_wm = forked.watermark.as_ref().unwrap();
        assert_ne!(new_wm.namespace, src_ns);
        let dst_batch = forked.tool_batches.iter().flatten().next().unwrap();
        assert!(dst_batch.batch_id.contains(&new_wm.namespace));
        let new_display_id = dst_batch.entries[0].display_id.as_deref().unwrap();
        assert_ne!(new_display_id, old_display_id);
        let dst_binding = forked.tool_result_bindings.iter().flatten().next().unwrap();
        assert_eq!(dst_binding.batch_id, dst_batch.batch_id);
        assert_eq!(dst_binding.display_id, new_display_id);
        assert_eq!(
            mappings.0.get(&old_display_id).map(String::as_str),
            Some(new_display_id)
        );
        // Remapped copy loads cleanly as valid v4 history.
        std::fs::rename(&staged, &dst).unwrap();
        let reloaded = crate::handle::ChatStateHandle::load(dst, "sys".into())
            .await
            .unwrap();
        let bundle = reloaded.replay_history_bundle().await.unwrap();
        assert!(bundle.is_v4);
        assert_eq!(bundle.tool_batches.len(), 1);
        assert_eq!(bundle.tool_result_bindings.len(), 1);
        reloaded.shutdown_history().await.unwrap();
    }

    #[tokio::test]
    async fn v4_fork_prefix_inherits_identities_and_rejects_diverged_history() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.jsonl");
        let dst = dir.path().join("dst.jsonl");
        let staged = dir.path().join("staged.jsonl");
        let chat = crate::handle::ChatStateHandle::spawn(src.clone(), "sys".into())
            .await
            .unwrap();

        // Turn 1
        chat.push_item(ConversationItem::user("t1")).await.unwrap();
        let snap1 = chat.snapshot_for_compact().await.unwrap();
        let c1 = chat
            .commit_sample_with_batch(
                crate::RequestAnchor {
                    history_epoch: snap1.history_epoch,
                    item_count: snap1.items.len() as u64,
                    notice_seq: snap1.notice_seq,
                },
                vec![ConversationItem::assistant(
                    "",
                    vec![protocol::ToolCall {
                        id: "c1".into(),
                        name: "read_file".into(),
                        arguments: "{}".into(),
                    }],
                )],
                protocol::TokenUsage::default(),
                "",
                None,
                Some(crate::ToolBatchRequest {
                    mode: crate::ToolBatchMode::Normal,
                    turn_id: "p1".into(),
                    executor_id: "exec".into(),
                    session_id: "src".into(),
                }),
            )
            .await
            .unwrap();
        let b1 = c1.tool_batch.unwrap();
        chat.push_tool_result_with_binding(
            protocol::ToolResultItem {
                ok: Some(true),
                tool_call_id: "c1".into(),
                content: "r1".into(),
                images: vec![],
                display: None,
                outcome: None,
                control: None,
            },
            Some(crate::ToolResultBinding {
                version: crate::TOOL_RESULT_BINDING_VERSION,
                batch_id: b1.batch_id.clone(),
                assistant_offset: 0,
                raw_index: 0,
                display_id: b1.entries[0].display_id.clone().unwrap(),
                provider_call_id: "c1".into(),
                source: crate::ToolResultSource::Observed,
            }),
        )
        .await
        .unwrap();

        // Turn 2
        chat.push_item(ConversationItem::user("t2")).await.unwrap();
        let snap2 = chat.snapshot_for_compact().await.unwrap();
        let c2 = chat
            .commit_sample_with_batch(
                crate::RequestAnchor {
                    history_epoch: snap2.history_epoch,
                    item_count: snap2.items.len() as u64,
                    notice_seq: snap2.notice_seq,
                },
                vec![ConversationItem::assistant(
                    "",
                    vec![protocol::ToolCall {
                        id: "c2".into(),
                        name: "read_file".into(),
                        arguments: "{}".into(),
                    }],
                )],
                protocol::TokenUsage::default(),
                "",
                None,
                Some(crate::ToolBatchRequest {
                    mode: crate::ToolBatchMode::Normal,
                    turn_id: "p2".into(),
                    executor_id: "exec".into(),
                    session_id: "src".into(),
                }),
            )
            .await
            .unwrap();
        let b2 = c2.tool_batch.unwrap();
        chat.push_tool_result_with_binding(
            protocol::ToolResultItem {
                ok: Some(true),
                tool_call_id: "c2".into(),
                content: "r2".into(),
                images: vec![],
                display: None,
                outcome: None,
                control: None,
            },
            Some(crate::ToolResultBinding {
                version: crate::TOOL_RESULT_BINDING_VERSION,
                batch_id: b2.batch_id.clone(),
                assistant_offset: 0,
                raw_index: 0,
                display_id: b2.entries[0].display_id.clone().unwrap(),
                provider_call_id: "c2".into(),
                source: crate::ToolResultSource::Observed,
            }),
        )
        .await
        .unwrap();
        chat.shutdown_history().await.unwrap();

        let src_transcript = crate::persist::read_jsonl_transcript(&src).unwrap();
        // Strict prefix covering only Turn 1 (first 4 items: sys, u1, a1, tr1).
        let mut prefix_items = src_transcript.items[..4].to_vec();
        let plan = ForkCopyPlan::new(&src, &dst, &protocol::ForkTree::default(), None).unwrap();
        let workspace =
            protocol::WorkspaceIdentity::new("test".into(), dir.path().to_path_buf(), vec![])
                .unwrap();
        prepare_history_copy(
            HistoryCopyPaths {
                source: &src,
                staged: &staged,
                path: &dst,
            },
            ForkIds {
                source_id: "src",
                target_id: "dst",
            },
            &workspace,
            &mut prefix_items,
            &[],
            &plan,
        )
        .await
        .unwrap();

        let forked = crate::persist::read_jsonl_transcript(&staged).unwrap();
        assert_eq!(forked.items.len(), 4);
        assert_eq!(
            forked.tool_batches.iter().flatten().count(),
            1,
            "strict prefix fork must preserve Turn 1 batch identity"
        );
        assert_eq!(
            forked.tool_result_bindings.iter().flatten().count(),
            1,
            "strict prefix fork must preserve Turn 1 tool result binding"
        );

        // Diverged history must fail closed rather than silently stripping metadata.
        let staged_diverged = dir.path().join("staged_diverged.jsonl");
        let dst_diverged = dir.path().join("dst_diverged.jsonl");
        let mut diverged = src_transcript.items[..4].to_vec();
        diverged[1] = ConversationItem::user("tampered-user");
        let plan_diverged =
            ForkCopyPlan::new(&src, &dst_diverged, &protocol::ForkTree::default(), None).unwrap();
        let err = prepare_history_copy(
            HistoryCopyPaths {
                source: &src,
                staged: &staged_diverged,
                path: &dst_diverged,
            },
            ForkIds {
                source_id: "src",
                target_id: "dst_diverged",
            },
            &workspace,
            &mut diverged,
            &[],
            &plan_diverged,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("fork history diverged from persisted transcript identities"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn v4_fork_journal_remaps_batch_id_in_identity_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.jsonl");
        let dst = dir.path().join("dst.jsonl");
        let staged = dir.path().join("staged.jsonl");
        let chat = crate::handle::ChatStateHandle::spawn(src.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_item(ConversationItem::user("hi")).await.unwrap();
        let snap = chat.snapshot_for_compact().await.unwrap();
        let committed = chat
            .commit_sample_with_batch(
                crate::RequestAnchor {
                    history_epoch: snap.history_epoch,
                    item_count: snap.items.len() as u64,
                    notice_seq: snap.notice_seq,
                },
                vec![ConversationItem::assistant(
                    "",
                    vec![protocol::ToolCall {
                        id: "c1".into(),
                        name: "read_file".into(),
                        arguments: "{}".into(),
                    }],
                )],
                protocol::TokenUsage::default(),
                "",
                None,
                Some(crate::ToolBatchRequest {
                    mode: crate::ToolBatchMode::Normal,
                    turn_id: "p1".into(),
                    executor_id: "exec".into(),
                    session_id: "src".into(),
                }),
            )
            .await
            .unwrap();
        let src_batch = committed.tool_batch.unwrap();
        let old_display_id = src_batch.entries[0].display_id.clone().unwrap();
        chat.push_tool_result_with_binding(
            protocol::ToolResultItem {
                ok: Some(true),
                tool_call_id: "c1".into(),
                content: "ok".into(),
                images: vec![],
                display: None,
                outcome: None,
                control: None,
            },
            Some(crate::ToolResultBinding {
                version: crate::TOOL_RESULT_BINDING_VERSION,
                batch_id: src_batch.batch_id.clone(),
                assistant_offset: 0,
                raw_index: 0,
                display_id: old_display_id.clone(),
                provider_call_id: "c1".into(),
                source: crate::ToolResultSource::Observed,
            }),
        )
        .await
        .unwrap();
        chat.shutdown_history().await.unwrap();

        let id_line = serde_json::json!({
            "kind": "tool",
            "turn_id": "p1",
            "ordinal": 0,
            "provider_call_id": "c1",
            "display_id": old_display_id,
            "batch_id": src_batch.batch_id,
            "raw_index": 0,
        });
        std::fs::write(identity_path(&src), format!("{id_line}\n")).unwrap();

        let src_transcript = crate::persist::read_jsonl_transcript(&src).unwrap();
        let mut items = src_transcript.items.clone();
        let plan = ForkCopyPlan::new(&src, &dst, &protocol::ForkTree::default(), None).unwrap();
        let workspace =
            protocol::WorkspaceIdentity::new("test".into(), dir.path().to_path_buf(), vec![])
                .unwrap();
        prepare_history_copy(
            HistoryCopyPaths {
                source: &src,
                staged: &staged,
                path: &dst,
            },
            ForkIds {
                source_id: "src",
                target_id: "dst",
            },
            &workspace,
            &mut items,
            &[],
            &plan,
        )
        .await
        .unwrap();

        let forked = crate::persist::read_jsonl_transcript(&staged).unwrap();
        let dst_batch = forked.tool_batches.iter().flatten().next().unwrap();
        let forked_id_text = std::fs::read_to_string(identity_path(&staged)).unwrap();
        let forked_id_row: serde_json::Value =
            serde_json::from_str(forked_id_text.lines().next().unwrap()).unwrap();
        assert_eq!(
            forked_id_row["batch_id"].as_str(),
            Some(dst_batch.batch_id.as_str()),
            "forked .identity row must remap batch_id: {forked_id_row}"
        );
    }

    #[tokio::test]
    async fn fork_prefix_tree_stamps_creation_source_and_preserves_title_and_v4_bindings() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.jsonl");
        let dst = dir.path().join("dst.jsonl");
        let staged = dir.path().join("dst.staged");
        let chat = crate::ChatStateHandle::spawn(src.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_item(ConversationItem::SessionMeta(protocol::SessionMetaItem {
            title: None,
            manual: false,
            creation_source: Some(protocol::SessionCreationSource::Headless),
        }))
        .await
        .unwrap();
        chat.push_item(ConversationItem::user("turn 1"))
            .await
            .unwrap();
        chat.push_item(ConversationItem::SessionMeta(protocol::SessionMetaItem {
            title: Some("Kept manual title".into()),
            manual: true,
            creation_source: None,
        }))
        .await
        .unwrap();
        let snap = chat.snapshot_for_compact().await.unwrap();
        let committed = chat
            .commit_sample_with_batch(
                crate::RequestAnchor {
                    history_epoch: snap.history_epoch,
                    item_count: snap.items.len() as u64,
                    notice_seq: snap.notice_seq,
                },
                vec![ConversationItem::assistant(
                    "",
                    vec![protocol::ToolCall {
                        id: "c1".into(),
                        name: "read_file".into(),
                        arguments: "{}".into(),
                    }],
                )],
                protocol::TokenUsage::default(),
                "",
                None,
                Some(crate::ToolBatchRequest {
                    mode: crate::ToolBatchMode::Normal,
                    turn_id: "p1".into(),
                    executor_id: "exec".into(),
                    session_id: "src".into(),
                }),
            )
            .await
            .unwrap();
        let src_batch = committed.tool_batch.unwrap();
        let old_display_id = src_batch.entries[0].display_id.clone().unwrap();
        chat.push_tool_result_with_binding(
            protocol::ToolResultItem {
                ok: Some(true),
                tool_call_id: "c1".into(),
                content: "ok".into(),
                images: vec![],
                display: None,
                outcome: None,
                control: None,
            },
            Some(crate::ToolResultBinding {
                version: crate::TOOL_RESULT_BINDING_VERSION,
                batch_id: src_batch.batch_id.clone(),
                assistant_offset: 0,
                raw_index: 0,
                display_id: old_display_id,
                provider_call_id: "c1".into(),
                source: crate::ToolResultSource::Observed,
            }),
        )
        .await
        .unwrap();
        chat.shutdown_history().await.unwrap();

        let archive_items = vec![
            ConversationItem::system("sys"),
            ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: None,
                manual: false,
                creation_source: Some(protocol::SessionCreationSource::Headless),
            }),
            ConversationItem::user("old turn"),
        ];
        crate::persist::write_jsonl_file_atomic_keeping_raw_v4(
            &crate::persist::rewind_history_path(&src),
            &archive_items,
            &[],
            crate::persist::V4WriteView {
                version_floor: crate::JSONL_SCHEMA_VERSION,
                watermark: Some(&crate::IdentityWatermark {
                    version: crate::IDENTITY_WATERMARK_VERSION,
                    namespace: "0123456789abcdef0123456789abcdef".into(),
                    history_epoch: 0,
                    next_sequence: 1,
                }),
                tool_batches: &vec![None; archive_items.len()],
                tool_result_bindings: &vec![None; archive_items.len()],
            },
        )
        .await
        .unwrap();

        let src_transcript = crate::persist::read_jsonl_transcript(&src).unwrap();
        let mut items = src_transcript.items.clone();
        let plan = ForkCopyPlan::new(&src, &dst, &protocol::ForkTree::default(), None).unwrap();
        let workspace =
            protocol::WorkspaceIdentity::new("test".into(), dir.path().to_path_buf(), vec![])
                .unwrap();
        prepare_history_copy_with_creation_source(
            HistoryCopyPaths {
                source: &src,
                staged: &staged,
                path: &dst,
            },
            ForkIds {
                source_id: "src",
                target_id: "dst",
            },
            &workspace,
            &mut items,
            &[],
            &plan,
            Some(protocol::SessionCreationSource::Interactive),
        )
        .await
        .unwrap();

        match crate::inspect_resume_log(&staged) {
            crate::ResumeEligibility::Resumable(meta) => {
                assert_eq!(
                    meta.creation_source,
                    Some(protocol::SessionCreationSource::Interactive)
                );
                assert_eq!(meta.title, "Kept manual title");
            }
            other => panic!("expected staged fork Resumable, got {other:?}"),
        }
        let rewind_arch = crate::persist::load_rewind_history(&staged);
        let arch_sources: Vec<_> = rewind_arch
            .iter()
            .filter_map(|item| match item {
                ConversationItem::SessionMeta(meta) => meta.creation_source,
                _ => None,
            })
            .collect();
        assert_eq!(
            arch_sources,
            vec![protocol::SessionCreationSource::Interactive],
            "copied rewind archive must also stamp Interactive"
        );
    }
}
