use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tools::{
    open_snapshot_nofollow, AgentSnapshot, AgentStatus, ForkTurns, SnapshotOpen, SubagentError,
};

use super::config::{PersistedChildConfig, ReloadConfigError};
use super::taint::{
    TurnEffectKey, TurnEffectKind, TurnEffectRecord, TurnEffectRecorder, TurnEffectState,
};

pub const AGENT_RECORD_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRecord {
    /// Fork history is never admitted as a reloadable executor.
    #[serde(default)]
    pub history_only: bool,
    pub version: u32,
    pub root_session_id: String,
    pub session_id: String,
    pub parent_session_id: String,
    pub canonical_path: String,
    pub task_name: String,
    pub role_name: String,
    pub fork_turns: ForkTurns,
    pub last_turn_id: Option<String>,
    pub turn_effects: Vec<TurnEffectRecord>,
    pub status: AgentStatus,
    pub resumable: bool,
    pub reload_failure: Option<ReloadConfigError>,
    pub creation_config: PersistedChildConfig,
    pub snapshot: AgentSnapshot,
    pub created_at: String,
    pub updated_at: String,
    pub last_used_seq: u64,
    #[serde(default)]
    pub persist_seq: u64,
    #[serde(default)]
    pub uninitialized_tombstone: bool,
    #[serde(default)]
    pub undelivered_result_reason: Option<String>,
    #[serde(default)]
    pub last_turn_full_message: Option<String>,
    /// Display-only snapshot of this child's last turn, outside model history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn_background_report: Option<protocol::BackgroundTaskReport>,
    #[serde(default)]
    pub last_turn_full_truncated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct MailIdentity {
    pub recipient_session_id: String,
    pub message_id: String,
    #[serde(with = "mail_uuid")]
    pub uuid: uuid::Uuid,
    pub inbox_seq: u64,
}
mod mail_uuid {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(id: &uuid::Uuid, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&id.to_string())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<uuid::Uuid, D::Error> {
        uuid::Uuid::try_parse(&String::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) enum MailPhase {
    Ready,
    BudgetBlocked,
    AwaitingHistory,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct PendingResultMail {
    pub identity: MailIdentity,
    pub original: protocol::AgentMessageDraft,
    pub role_json: bool,
    pub selected: Option<protocol::AgentMessageDraft>,
    pub diagnosed: bool,
    pub phase: MailPhase,
}
impl PendingResultMail {
    pub fn new(
        uuid: uuid::Uuid,
        inbox_seq: u64,
        original: protocol::AgentMessageDraft,
        role_json: bool,
    ) -> Self {
        Self {
            identity: MailIdentity {
                uuid,
                inbox_seq,
                message_id: original.message_id.clone(),
                recipient_session_id: original.recipient_session_id.clone(),
            },
            original,
            role_json,
            selected: None,
            diagnosed: false,
            phase: MailPhase::Ready,
        }
    }

    pub fn valid(&self) -> bool {
        let d = &self.original;
        self.identity.message_id == d.message_id
            && self.identity.recipient_session_id == d.recipient_session_id
            && self.identity.inbox_seq < u64::MAX
            && (self.phase != MailPhase::AwaitingHistory || self.selected.is_some())
            && self.selected.as_ref().is_none_or(|v| {
                if v == d {
                    return true;
                }
                let mut expected = d.clone();
                expected.body.clone_from(&v.body);
                expected.truncated = true;
                !self.role_json && d.body.starts_with(&v.body) && v == &expected
            })
    }
}

#[derive(Clone)]
pub struct SubagentStore {
    directory: PathBuf,
    session_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
}

impl SubagentStore {
    pub fn open(parent_path: impl AsRef<Path>) -> Result<Self, SubagentError> {
        let parent_path = parent_path.as_ref();
        let parent = parent_path.parent().ok_or_else(|| {
            SubagentError::Persistence(format!(
                "parent session path has no directory: {}",
                parent_path.display()
            ))
        })?;
        let stem = parent_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| !stem.is_empty())
            .ok_or_else(|| {
                SubagentError::Persistence(format!(
                    "parent session path has no file stem: {}",
                    parent_path.display()
                ))
            })?;
        let subagents = parent.join("subagents");
        ensure_no_symlink_dir(&subagents)?;
        let directory = subagents.join(stem);
        ensure_no_symlink_dir(&directory)?;
        chat::ensure_private_session_dir(&subagents).map_err(|err| {
            SubagentError::Persistence(format!(
                "cannot create subagents directory {}: {err}",
                subagents.display()
            ))
        })?;
        chat::ensure_private_session_dir(&directory).map_err(|err| {
            SubagentError::Persistence(format!(
                "cannot create subagents store directory {}: {err}",
                directory.display()
            ))
        })?;
        Ok(Self {
            directory,
            session_locks: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn open_directory(directory: PathBuf) -> Result<Self, SubagentError> {
        chat::ensure_private_session_dir(&directory).map_err(|err| {
            SubagentError::Persistence(format!(
                "cannot create subagents store directory {}: {err}",
                directory.display()
            ))
        })?;
        Ok(Self {
            directory,
            session_locks: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn root_session_id(&self) -> Option<&str> {
        self.directory.file_name().and_then(|name| name.to_str())
    }

    // Opaque turn IDs never enter filenames. Only legacy mail uses UUID order.
    fn mail_path(&self, id: uuid::Uuid) -> PathBuf {
        self.directory.join(format!("pending-{id}.mail"))
    }

    pub(super) fn mail_high_water(&self) -> Result<HashMap<String, u64>, SubagentError> {
        self.verify_store_dirs_no_symlinks()?;
        match read_file_nofollow(
            &self.directory,
            &self.directory.join("inbox-sequences.json"),
        ) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| SubagentError::Persistence(e.to_string())),
            Err(SubagentError::NotFound) => Ok(HashMap::new()),
            Err(e) => Err(e),
        }
    }

    pub(super) fn save_mail(&self, mail: &PendingResultMail) -> Result<(), SubagentError> {
        let id = mail.identity.uuid;
        let lock = self.session_lock("inbox-sequences");
        let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut marks = self.mail_high_water()?;
        let high = marks
            .entry(mail.identity.recipient_session_id.clone())
            .or_default();
        if mail.identity.inbox_seq > *high {
            *high = mail.identity.inbox_seq;
            let bytes = serde_json::to_vec(&marks)
                .map_err(|e| SubagentError::Persistence(e.to_string()))?;
            write_private_atomic(&self.directory.join("inbox-sequences.json"), &bytes)
                .map_err(|e| SubagentError::Persistence(e.to_string()))?;
        }
        let bytes =
            serde_json::to_vec(mail).map_err(|e| SubagentError::Persistence(e.to_string()))?;
        write_private_atomic(&self.mail_path(id), &bytes).map_err(|e| {
            SubagentError::Persistence(format!("cannot persist pending agent message: {e}"))
        })
    }

    pub(super) fn acknowledge_mail(&self, id: uuid::Uuid) -> Result<(), SubagentError> {
        let path = self.mail_path(id);
        self.verify_store_dirs_no_symlinks().and_then(|()| {
            match std::fs::remove_file(&path) {
                Ok(()) => sync_parent_dir(&path),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => sync_parent_dir(&path),
                Err(err) => Err(err),
            }
            .map_err(|err| SubagentError::Persistence(err.to_string()))
        })
    }

    pub(super) fn pending_mail(&self) -> Result<Vec<PendingResultMail>, SubagentError> {
        self.verify_store_dirs_no_symlinks()?;
        let mut entries = Vec::new();
        let io_error = |e: std::io::Error| SubagentError::Persistence(e.to_string());
        for entry in std::fs::read_dir(&self.directory).map_err(io_error)? {
            let name = entry.map_err(io_error)?.file_name();
            let Some(raw) = name
                .to_str()
                .and_then(|s| s.strip_prefix("pending-"))
                .and_then(|s| s.strip_suffix(".mail"))
            else {
                continue;
            };
            let id = uuid::Uuid::try_parse(raw)
                .map_err(|_| SubagentError::Persistence("invalid pending mail filename".into()))?;
            let bytes = match read_file_nofollow(&self.directory, &self.mail_path(id)) {
                Ok(bytes) => bytes,
                Err(SubagentError::NotFound) => continue,
                Err(e) => return Err(e),
            };
            let mail = match serde_json::from_slice::<PendingResultMail>(&bytes) {
                Ok(mail) => mail,
                Err(_) => {
                    let draft: protocol::AgentMessageDraft = serde_json::from_slice(&bytes)
                        .map_err(|e| {
                            SubagentError::Persistence(format!(
                                "invalid pending agent message {id}: {e}"
                            ))
                        })?;
                    let protected = draft.background_tasks.is_some();
                    PendingResultMail::new(id, 0, draft, protected)
                }
            };
            if mail.identity.uuid != id || !mail.valid() {
                tracing::warn!(%id,"conflicting pending mail identity or selected content");
                continue;
            }
            entries.push(mail);
        }
        entries.sort_by_key(|m| {
            (
                m.identity.inbox_seq == 0,
                m.identity.inbox_seq,
                m.identity.uuid,
            )
        });
        Ok(entries)
    }

    pub fn write_record(&self, record: &AgentRecord) -> Result<(), SubagentError> {
        if record.version != AGENT_RECORD_VERSION {
            return Err(SubagentError::Persistence(format!(
                "unsupported subagent metadata version {}",
                record.version
            )));
        }
        if !valid_session_id(&record.session_id) {
            return Err(SubagentError::Persistence(format!(
                "invalid subagent session_id '{}'",
                record.session_id
            )));
        }
        let lock = self.session_lock(&record.session_id);
        let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());

        let mut to_write = record.clone();
        // Preserve any accepted/provisional turn-effect marks already persisted on disk and
        // reject stale non-Shutdown overwrites once a node has transitioned to Shutdown.
        match self.read_record_unlocked(&record.session_id) {
            Ok(existing) => {
                if existing.status == AgentStatus::Shutdown
                    && record.status != AgentStatus::Shutdown
                {
                    return Ok(());
                }
                if existing.persist_seq > 0
                    && record.persist_seq > 0
                    && record.persist_seq < existing.persist_seq
                {
                    return Ok(());
                }
                merge_persisted_turn_effects(&mut to_write.turn_effects, &existing.turn_effects);
            }
            Err(SubagentError::NotFound) => {}
            Err(err) => return Err(err),
        }
        self.write_record_unlocked(&to_write)
    }

    pub fn read_record(&self, session_id: &str) -> Result<AgentRecord, SubagentError> {
        if !valid_session_id(session_id) {
            return Err(SubagentError::NotFound);
        }
        let lock = self.session_lock(session_id);
        let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        self.read_record_unlocked(session_id)
    }

    pub fn update_record<F>(
        &self,
        session_id: &str,
        update: F,
    ) -> Result<AgentRecord, SubagentError>
    where
        F: FnOnce(&mut AgentRecord) -> Result<(), SubagentError>,
    {
        if !valid_session_id(session_id) {
            return Err(SubagentError::Persistence(format!(
                "invalid subagent session_id '{session_id}'"
            )));
        }
        let path = self.meta_path(session_id)?;
        let lock = self.session_lock(session_id);
        let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut record = self.read_record_unlocked(session_id)?;
        update(&mut record)?;
        if record.version != AGENT_RECORD_VERSION {
            return Err(SubagentError::Persistence(format!(
                "unsupported subagent metadata version {} in {}",
                record.version,
                path.display()
            )));
        }
        if record.session_id != session_id {
            return Err(SubagentError::Persistence(format!(
                "subagent metadata session_id '{}' does not match filename '{}' in {}",
                record.session_id,
                session_id,
                path.display()
            )));
        }
        self.write_record_unlocked(&record)?;
        Ok(record)
    }

    pub fn list_meta_paths(&self) -> Result<Vec<PathBuf>, SubagentError> {
        self.verify_store_dirs_no_symlinks_if_present()?;
        let entries = match std::fs::read_dir(&self.directory) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(SubagentError::Persistence(format!(
                    "cannot read subagents store directory {}: {err}",
                    self.directory.display()
                )));
            }
        };
        let mut paths = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|err| {
                SubagentError::Persistence(format!(
                    "cannot read directory entry in {}: {err}",
                    self.directory.display()
                ))
            })?;
            let path = entry.path();
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(err)
                    if err.kind() == std::io::ErrorKind::NotFound
                        && path.extension().is_some_and(|ext| ext == "tmp") =>
                {
                    // A writer can publish a staging file after read_dir has listed it.
                    continue;
                }
                Err(err) => {
                    return Err(SubagentError::Persistence(format!(
                        "cannot stat {}: {err}",
                        path.display()
                    )));
                }
            };
            if meta.file_type().is_symlink() {
                return Err(SubagentError::Persistence(format!(
                    "symlink found in subagents store: {}",
                    path.display()
                )));
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                #[cfg(unix)]
                {
                    use std::os::unix::ffi::OsStrExt;
                    if name.as_bytes().ends_with(b".meta.json") {
                        return Err(SubagentError::Persistence(
                            "non-UTF-8 metadata filename in subagents store".into(),
                        ));
                    }
                }
                continue;
            };
            if name.ends_with(".meta.json") {
                if !meta.is_file() {
                    return Err(SubagentError::Persistence(format!(
                        "metadata entry is not a regular file: {}",
                        path.display()
                    )));
                }
                paths.push(path);
            }
        }
        Ok(paths)
    }

    pub fn remove_record(&self, agent_id: &str) -> Result<(), SubagentError> {
        let path = self.meta_path(agent_id)?;
        let surface_path = self.fork_surface_path(agent_id)?;
        let lock = self.session_lock(agent_id);
        let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        self.verify_store_dirs_no_symlinks_if_present()?;
        if let Err(err) = std::fs::remove_file(&surface_path) {
            if err.kind() != std::io::ErrorKind::NotFound {
                return Err(SubagentError::Persistence(format!(
                    "cannot remove fork surface {}: {err}",
                    surface_path.display()
                )));
            }
        }
        let res = match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(SubagentError::Persistence(format!(
                "cannot remove subagent metadata {}: {err}",
                path.display()
            ))),
        };
        let lock_path = fork_surface_publish_lock_path(&surface_path);
        if std::fs::symlink_metadata(&lock_path)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
        {
            let _ = std::fs::remove_file(&lock_path);
        }
        res
    }

    pub fn fork_surface_path(&self, session_id: &str) -> Result<PathBuf, SubagentError> {
        if !valid_session_id(session_id) {
            return Err(SubagentError::NotFound);
        }
        Ok(self
            .directory
            .join(format!("{session_id}.fork_surface.json")))
    }

    /// Write-once `0o600` sidecar persistence for `ForkRequestSurface` (atomic `temp + fsync + rename`, `nofollow`).
    pub fn write_fork_surface(
        &self,
        session_id: &str,
        surface: &super::config::ForkRequestSurface,
    ) -> Result<PathBuf, SubagentError> {
        if !valid_session_id(session_id) {
            return Err(SubagentError::Persistence(format!(
                "invalid subagent session_id '{session_id}'"
            )));
        }
        let lock = self.session_lock(session_id);
        let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        self.verify_store_dirs_no_symlinks()?;
        let path = self.fork_surface_path(session_id)?;
        let bytes = serde_json::to_vec(surface).map_err(|err| {
            SubagentError::Persistence(format!(
                "cannot encode fork surface for {}: {err}",
                path.display()
            ))
        })?;
        match write_private_create_new(&path, &bytes) {
            Ok(()) => Ok(path),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                let meta = std::fs::symlink_metadata(&path).map_err(|e| {
                    SubagentError::Persistence(format!(
                        "cannot stat fork surface {}: {e}",
                        path.display()
                    ))
                })?;
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(SubagentError::Persistence(format!(
                        "fork surface path is a symlink or not a regular file: {}",
                        path.display()
                    )));
                }
                let existing = read_file_nofollow(&self.directory, &path)?;
                if existing == bytes {
                    return Ok(path);
                }
                Err(SubagentError::Persistence(format!(
                    "fork surface sidecar already exists (write-once): {}",
                    path.display()
                )))
            }
            Err(err) => Err(SubagentError::Persistence(format!(
                "cannot write fork surface {}: {err}",
                path.display()
            ))),
        }
    }

    pub fn read_fork_surface(
        &self,
        session_id: &str,
    ) -> Result<super::config::ForkRequestSurface, SubagentError> {
        if !valid_session_id(session_id) {
            return Err(SubagentError::NotFound);
        }
        let lock = self.session_lock(session_id);
        let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        self.verify_store_dirs_no_symlinks()?;
        let path = self.fork_surface_path(session_id)?;
        let bytes = read_file_nofollow(&self.directory, &path)?;
        let surface: super::config::ForkRequestSurface =
            serde_json::from_slice(&bytes).map_err(|err| {
                SubagentError::Persistence(format!(
                    "cannot parse fork surface {}: {err}",
                    path.display()
                ))
            })?;
        if !surface.valid_origins(session_id) {
            return Err(SubagentError::Persistence(
                "invalid fork declaration provenance".into(),
            ));
        }
        Ok(surface)
    }

    pub fn remove_fork_surface(&self, session_id: &str) -> Result<(), SubagentError> {
        let path = self.fork_surface_path(session_id)?;
        let lock = self.session_lock(session_id);
        let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        self.verify_store_dirs_no_symlinks_if_present()?;
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if meta.file_type().is_symlink() {
                return Err(SubagentError::Persistence(format!(
                    "fork surface path is a symlink: {}",
                    path.display()
                )));
            }
        }
        let res = match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(SubagentError::Persistence(format!(
                "cannot remove fork surface {}: {err}",
                path.display()
            ))),
        };
        let lock_path = fork_surface_publish_lock_path(&path);
        if std::fs::symlink_metadata(&lock_path)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
        {
            let _ = std::fs::remove_file(&lock_path);
        }
        res
    }

    pub fn checked_transcript_path(
        &self,
        path: impl AsRef<Path>,
    ) -> Result<PathBuf, SubagentError> {
        checked_transcript_path_in_store(&self.directory, path.as_ref())
    }

    fn session_lock(&self, session_id: &str) -> Arc<Mutex<()>> {
        let mut map = self
            .session_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            map.entry(session_id.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    fn verify_store_dirs_no_symlinks(&self) -> Result<(), SubagentError> {
        let Some(subagents) = self.directory.parent() else {
            return Err(SubagentError::Persistence(
                "subagent store has no parent directory".into(),
            ));
        };
        if subagents.as_os_str().is_empty() {
            return Err(SubagentError::Persistence(
                "subagent store parent directory is empty".into(),
            ));
        }
        reject_symlink_dir(subagents, "subagents directory")?;
        reject_symlink_dir(&self.directory, "subagents root directory")?;
        Ok(())
    }

    fn verify_store_dirs_no_symlinks_if_present(&self) -> Result<(), SubagentError> {
        let Some(subagents) = self.directory.parent() else {
            return Err(SubagentError::Persistence(
                "subagent store has no parent directory".into(),
            ));
        };
        if subagents.as_os_str().is_empty() {
            return Err(SubagentError::Persistence(
                "subagent store parent directory is empty".into(),
            ));
        }
        ensure_no_symlink_dir(subagents)?;
        ensure_no_symlink_dir(&self.directory)?;
        Ok(())
    }

    fn write_record_unlocked(&self, record: &AgentRecord) -> Result<(), SubagentError> {
        self.verify_store_dirs_no_symlinks()?;
        let path = self.meta_path(&record.session_id)?;
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(SubagentError::Persistence(format!(
                    "subagent metadata path is a symlink or not a regular file: {}",
                    path.display()
                )));
            }
        }
        let bytes = serde_json::to_vec(record).map_err(|err| {
            SubagentError::Persistence(format!(
                "cannot encode subagent metadata for {}: {err}",
                path.display()
            ))
        })?;
        write_private_atomic(&path, &bytes).map_err(|err| {
            SubagentError::Persistence(format!(
                "cannot write subagent metadata {}: {err}",
                path.display()
            ))
        })
    }

    fn read_record_unlocked(&self, session_id: &str) -> Result<AgentRecord, SubagentError> {
        self.verify_store_dirs_no_symlinks()?;
        let path = self.meta_path(session_id)?;
        let bytes = read_file_nofollow(&self.directory, &path)?;
        let record: AgentRecord = serde_json::from_slice(&bytes).map_err(|err| {
            SubagentError::Persistence(format!(
                "cannot parse subagent metadata {}: {err}",
                path.display()
            ))
        })?;
        if record.version != AGENT_RECORD_VERSION {
            return Err(SubagentError::Persistence(format!(
                "unsupported subagent metadata version {} in {}",
                record.version,
                path.display()
            )));
        }
        if record.session_id != session_id {
            return Err(SubagentError::Persistence(format!(
                "subagent metadata session_id '{}' does not match filename '{}' in {}",
                record.session_id,
                session_id,
                path.display()
            )));
        }
        Ok(record)
    }

    fn meta_path(&self, session_id: &str) -> Result<PathBuf, SubagentError> {
        if !valid_session_id(session_id) {
            return Err(SubagentError::NotFound);
        }
        Ok(self.directory.join(format!("{session_id}.meta.json")))
    }
}

#[async_trait]
impl TurnEffectRecorder for SubagentStore {
    async fn record_provisional(
        &self,
        key: &TurnEffectKey,
        kind: TurnEffectKind,
    ) -> Result<(), String> {
        self.update_record(&key.session_id, |record| {
            if let Some(existing) = record.turn_effects.iter_mut().find(|entry| {
                entry.session_id == key.session_id
                    && entry.turn_id == key.turn_id
                    && entry.tool_call_id == key.tool_call_id
            }) {
                if existing.state != TurnEffectState::Accepted {
                    existing.kind = kind;
                    existing.state = TurnEffectState::Provisional;
                }
            } else {
                record.turn_effects.push(TurnEffectRecord {
                    session_id: key.session_id.clone(),
                    turn_id: key.turn_id.clone(),
                    tool_call_id: key.tool_call_id.clone(),
                    kind,
                    state: TurnEffectState::Provisional,
                });
            }
            Ok(())
        })
        .map(|_| ())
        .map_err(|err| err.to_string())
    }

    async fn finalize_accepted(
        &self,
        key: &TurnEffectKey,
        kind: TurnEffectKind,
    ) -> Result<(), String> {
        self.update_record(&key.session_id, |record| {
            if let Some(existing) = record.turn_effects.iter_mut().find(|entry| {
                entry.session_id == key.session_id
                    && entry.turn_id == key.turn_id
                    && entry.tool_call_id == key.tool_call_id
            }) {
                existing.kind = kind;
                existing.state = TurnEffectState::Accepted;
            } else {
                record.turn_effects.push(TurnEffectRecord {
                    session_id: key.session_id.clone(),
                    turn_id: key.turn_id.clone(),
                    tool_call_id: key.tool_call_id.clone(),
                    kind,
                    state: TurnEffectState::Accepted,
                });
            }
            Ok(())
        })
        .map(|_| ())
        .map_err(|err| err.to_string())
    }

    async fn remove_provisional(&self, key: &TurnEffectKey) -> Result<(), String> {
        if !valid_session_id(&key.session_id) {
            return Err(format!("invalid subagent session_id '{}'", key.session_id));
        }
        let lock = self.session_lock(&key.session_id);
        let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut record = match self.read_record_unlocked(&key.session_id) {
            Ok(record) => record,
            Err(SubagentError::NotFound) => return Ok(()),
            Err(err) => return Err(err.to_string()),
        };
        let before = record.turn_effects.len();
        record.turn_effects.retain(|entry| {
            !(entry.session_id == key.session_id
                && entry.turn_id == key.turn_id
                && entry.tool_call_id == key.tool_call_id
                && entry.state == TurnEffectState::Provisional)
        });
        if record.turn_effects.len() != before {
            self.write_record_unlocked(&record)
                .map_err(|err| err.to_string())?;
        }
        Ok(())
    }
}

fn merge_persisted_turn_effects(
    target: &mut Vec<TurnEffectRecord>,
    existing_on_disk: &[TurnEffectRecord],
) {
    for disk_entry in existing_on_disk {
        if let Some(found) = target.iter_mut().find(|entry| {
            entry.session_id == disk_entry.session_id
                && entry.turn_id == disk_entry.turn_id
                && entry.tool_call_id == disk_entry.tool_call_id
        }) {
            if disk_entry.state == TurnEffectState::Accepted {
                found.kind = disk_entry.kind;
                found.state = TurnEffectState::Accepted;
            }
        } else {
            target.push(disk_entry.clone());
        }
    }
}

pub(crate) fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('{')
        && !id.starts_with("urn:")
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
        && uuid::Uuid::try_parse(id).is_ok()
}

pub(crate) fn checked_transcript_path_in_store(
    store: &Path,
    path: &Path,
) -> Result<PathBuf, SubagentError> {
    let Some(subagents) = store.parent() else {
        return Err(SubagentError::Persistence(format!(
            "subagent store has no parent directory: {}",
            store.display()
        )));
    };
    if subagents.as_os_str().is_empty() {
        return Err(SubagentError::Persistence(format!(
            "subagent store parent directory is empty for {}",
            store.display()
        )));
    }
    reject_symlink_dir(subagents, "subagents directory")?;
    reject_symlink_dir(store, "subagents root directory")?;
    let below = components_inside_store(store, path)?;
    let mut acc = store.to_path_buf();
    for (index, part) in below.iter().enumerate() {
        acc.push(part);
        let meta = std::fs::symlink_metadata(&acc).map_err(|err| {
            SubagentError::Persistence(format!(
                "cannot stat transcript path {}: {err}",
                acc.display()
            ))
        })?;
        if meta.file_type().is_symlink() {
            return Err(SubagentError::Persistence(format!(
                "transcript path is a symlink: {}",
                acc.display()
            )));
        }
        let last = index + 1 == below.len();
        if last && !meta.is_file() {
            return Err(SubagentError::Persistence(format!(
                "transcript path is not a regular file: {}",
                acc.display()
            )));
        }
        if !last && !meta.is_dir() {
            return Err(SubagentError::Persistence(format!(
                "transcript ancestor is not a directory: {}",
                acc.display()
            )));
        }
    }
    Ok(acc)
}

fn components_inside_store(
    store: &Path,
    path: &Path,
) -> Result<Vec<std::ffi::OsString>, SubagentError> {
    let mut store_parts = store.components();
    let mut path_parts = path.components();
    loop {
        match (store_parts.next(), path_parts.next()) {
            (Some(left), Some(right)) if left == right => {}
            (None, Some(component)) => {
                let mut below = Vec::new();
                push_store_component(path, &mut below, component)?;
                for component in path_parts {
                    push_store_component(path, &mut below, component)?;
                }
                if below.is_empty() {
                    return Err(SubagentError::Persistence(format!(
                        "transcript path {} is outside subagents store {}",
                        path.display(),
                        store.display()
                    )));
                }
                return Ok(below);
            }
            _ => {
                return Err(SubagentError::Persistence(format!(
                    "transcript path {} is outside subagents store {}",
                    path.display(),
                    store.display()
                )));
            }
        }
    }
}

fn push_store_component(
    path: &Path,
    below: &mut Vec<std::ffi::OsString>,
    component: std::path::Component<'_>,
) -> Result<(), SubagentError> {
    match component {
        std::path::Component::Normal(part) => {
            below.push(part.to_os_string());
            Ok(())
        }
        _ => Err(SubagentError::Persistence(format!(
            "transcript path {} contains disallowed path component",
            path.display()
        ))),
    }
}

fn ensure_no_symlink_dir(path: &Path) -> Result<(), SubagentError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(SubagentError::Persistence(format!(
                    "subagent store path is a symlink or not a directory: {}",
                    path.display()
                )));
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(SubagentError::Persistence(format!(
            "cannot stat subagent store path {}: {err}",
            path.display()
        ))),
    }
}

fn reject_symlink_dir(path: &Path, label: &str) -> Result<(), SubagentError> {
    let meta = std::fs::symlink_metadata(path).map_err(|err| {
        SubagentError::Persistence(format!("cannot stat {label} {}: {err}", path.display()))
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(SubagentError::Persistence(format!(
            "{label} is a symlink or not a directory: {}",
            path.display()
        )));
    }
    Ok(())
}

fn read_file_nofollow(store_dir: &Path, path: &Path) -> Result<Vec<u8>, SubagentError> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(SubagentError::Persistence(format!(
                "subagent metadata path is a symlink or not a regular file: {}",
                path.display()
            )));
        }
    }
    #[cfg(unix)]
    {
        match open_snapshot_nofollow(store_dir, path) {
            Ok(SnapshotOpen::File(mut file)) => {
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes).map_err(|err| {
                    SubagentError::Persistence(format!("cannot read {}: {err}", path.display()))
                })?;
                Ok(bytes)
            }
            Ok(SnapshotOpen::Absent) => Err(SubagentError::NotFound),
            Ok(SnapshotOpen::Unsupported(reason)) => Err(SubagentError::Persistence(format!(
                "cannot open {} safely: {reason}",
                path.display()
            ))),
            Err(err) => Err(SubagentError::Persistence(format!(
                "cannot open {}: {err}",
                path.display()
            ))),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = store_dir;
        match std::fs::read(path) {
            Ok(bytes) => Ok(bytes),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(SubagentError::NotFound),
            Err(err) => Err(SubagentError::Persistence(format!(
                "cannot read {}: {err}",
                path.display()
            ))),
        }
    }
}

fn write_private_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".atomic-{}.tmp", uuid::Uuid::now_v7()));
    let tmp = path.with_file_name(name);
    let result = (|| {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = file.metadata()?.permissions();
            perms.set_mode(0o600);
            file.set_permissions(perms)?;
        }
        std::fs::rename(&tmp, path)?;
        sync_parent_dir(path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn fork_surface_publish_lock_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".publish.lock");
    path.with_file_name(name)
}

#[cfg(unix)]
fn is_hardlink_unsupported(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::Unsupported
        || err.raw_os_error().is_some_and(|code| {
            [libc::EOPNOTSUPP, libc::ENOTSUP, libc::ENOSYS, libc::EXDEV].contains(&code)
        })
}

#[cfg(not(unix))]
fn is_hardlink_unsupported(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::Unsupported
}

#[cfg(unix)]
fn flock_exclusive_blocking(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// Fallback exclusive publish when `hard_link` is unsupported: serialize on a private sibling
/// lock file, check target absence (`symlink_metadata`), then atomically `rename` staged `tmp`.
fn publish_create_new_via_locked_rename(tmp: &Path, path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    let _lock_file = {
        use std::os::unix::fs::OpenOptionsExt;
        let lock_path = fork_surface_publish_lock_path(path);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW);
        let lock_file = match opts.open(&lock_path) {
            Ok(f) => f,
            Err(err) => {
                let _ = std::fs::remove_file(tmp);
                return Err(err);
            }
        };
        if let Err(err) = flock_exclusive_blocking(&lock_file) {
            let _ = std::fs::remove_file(tmp);
            return Err(err);
        }
        lock_file
    };
    #[cfg(not(unix))]
    let _guard = {
        static FALLBACK_LOCKS: std::sync::OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> =
            std::sync::OnceLock::new();
        let map = FALLBACK_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
        let mutex = map
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(path.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();
        mutex.lock().unwrap_or_else(|p| p.into_inner())
    };

    match std::fs::symlink_metadata(path) {
        Ok(_) => {
            let _ = std::fs::remove_file(tmp);
            Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "fork surface target already exists",
            ))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if let Err(rename_err) = std::fs::rename(tmp, path) {
                let _ = std::fs::remove_file(tmp);
                return Err(rename_err);
            }
            sync_parent_dir(path)?;
            Ok(())
        }
        Err(err) => {
            let _ = std::fs::remove_file(tmp);
            Err(err)
        }
    }
}

/// Write-once `0o600` publish: fails with `AlreadyExists` without overwriting if `path` exists.
fn write_private_create_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".exclusive-{}.tmp", uuid::Uuid::now_v7()));
    let tmp = path.with_file_name(name);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let stage_result = (|| -> std::io::Result<()> {
        let mut file = opts.open(&tmp)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = file.metadata()?.permissions();
            perms.set_mode(0o600);
            file.set_permissions(perms)?;
        }
        Ok(())
    })();
    if let Err(err) = stage_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }

    match std::fs::hard_link(&tmp, path) {
        Ok(()) => {
            let _ = std::fs::remove_file(&tmp);
            sync_parent_dir(path)?;
            Ok(())
        }
        Err(err) if is_hardlink_unsupported(&err) => {
            publish_create_new_via_locked_rename(&tmp, path)
        }
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            Err(err)
        }
    }
}

fn sync_parent_dir(path: &Path) -> std::io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    let dir = std::fs::File::open(parent)?;
    dir.sync_all()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use agent::PromptProfile;
    use protocol::{ApiBackend, AuthScheme};
    use sampler::EndpointUpdate;
    use skills::{DiscoveryRoots, SkillsConfig};
    use tools::{SessionPolicy, ToolScope, WaitBounds};

    use super::*;
    use crate::session::RouteSnapshot;
    use crate::subagents::config::{
        default_child_role, ConfigRef, ConfigSourceRef, PersistedAgentDefinition,
        PersistedRouteSettings, PersistedSessionPolicy, DEFAULT_MAX_RESIDENT_SUBAGENTS,
    };

    fn sample_record(session_id: &str, store_dir: &Path) -> AgentRecord {
        let endpoint = EndpointUpdate {
            base_url: "https://test.example/v1".to_string(),
            api_key: None,
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::None,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: "test-model".to_string(),
            context_window: 64_000,
            max_completion_tokens: 1024,
            context_window_overridden: false,
            max_completion_tokens_overridden: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images: false,
        };
        let route = RouteSnapshot {
            route_name: "test".to_string(),
            model_id: "test-model".to_string(),
            endpoint,
            parallel_tool_calls: None,
            reasoning: false,
            startup_thinking: None,
            thinking_map: BTreeMap::new(),
        };
        let profile = PromptProfile::default();
        let policy = SessionPolicy::default();
        let role = default_child_role();
        let creation_config = PersistedChildConfig {
            version: AGENT_RECORD_VERSION,
            cwd: store_dir.to_path_buf(),
            definition: PersistedAgentDefinition::from_prompt_profile(&profile),
            policy: PersistedSessionPolicy::from_policy(&policy),
            skills: SkillsConfig::default(),
            discovery_roots: DiscoveryRoots::default(),
            auto_compact_threshold_percent: 85,
            max_turns: 100,
            route: PersistedRouteSettings::from_route(&route, None),
            provider: ConfigRef {
                source: ConfigSourceRef::Ephemeral,
                selector: "test-model".to_string(),
                revision: "rev-1".to_string(),
            },
            mcp: BTreeMap::new(),
            credential_refs: Vec::new(),
            role_name: role.name,
            role_instructions: role.instructions,
            effective_tool_scope: ToolScope::All,
            tools_config: tools::ToolsConfig::default(),
            can_delegate: true,
            can_background_bash: true,
            fork_turns: ForkTurns::All,
            output: None,
            fork_surface_path: None,
            wait_bounds: WaitBounds::default(),
            max_resident_subagents: DEFAULT_MAX_RESIDENT_SUBAGENTS,
        };
        let tx_path = store_dir.join(format!("{session_id}.jsonl"));
        AgentRecord {
            history_only: false,
            version: AGENT_RECORD_VERSION,
            root_session_id: "root-1".to_string(),
            session_id: session_id.to_string(),
            parent_session_id: "root-1".to_string(),
            canonical_path: "/root/build".to_string(),
            task_name: "build".to_string(),
            role_name: "default".to_string(),
            fork_turns: ForkTurns::All,
            last_turn_id: Some("turn-1".to_string()),
            turn_effects: Vec::new(),
            status: AgentStatus::Running,
            resumable: true,
            reload_failure: None,
            creation_config,
            snapshot: AgentSnapshot {
                root_session_id: "root-1".to_string(),
                session_id: session_id.to_string(),
                parent_session_id: "root-1".to_string(),
                canonical_path: "/root/build".to_string(),
                task_name: "build".to_string(),
                role_name: "default".to_string(),
                status: AgentStatus::Running,
                resident: true,
                resumable: true,
                last_turn_id: Some("turn-1".to_string()),
                active_turn_id: None,
                message: None,
                result_truncated: false,
                session_path: Some(tx_path.display().to_string()),
                reload_failure: None,
                task_line: None,
                activity_name: None,
                activity_summary: None,
                segment_started_at: None,
                segment_elapsed_ms: None,
                waiting_for_approval: false,
            },
            created_at: "2026-11-24T00:00:00.000Z".to_string(),
            updated_at: "2026-11-24T00:00:00.000Z".to_string(),
            last_used_seq: 1,
            persist_seq: 0,
            uninitialized_tombstone: false,
            undelivered_result_reason: None,
            last_turn_full_message: None,
            last_turn_background_report: None,
            last_turn_full_truncated: false,
        }
    }

    #[test]
    fn bg_contract_report_wire_mail() {
        let dir = tempfile::tempdir().unwrap();
        let store = SubagentStore::open(dir.path().join("root-1.jsonl")).unwrap();
        let id = uuid::Uuid::nil();
        let draft: protocol::AgentMessageDraft = serde_json::from_value(serde_json::json!({
            "message_id":"m", "sender_session_id":"worker", "sender_path":"/root/worker",
            "recipient_session_id":"root", "recipient_path":"/root",
            "kind":"turn_result", "status":"completed", "turn_id":"t", "body":"{}"
        }))
        .unwrap();
        assert!(draft.background_tasks.is_none());
        let draft = draft.with_background_tasks(Some(
            serde_json::from_value(serde_json::json!({
                "owner_agent_path":"/forged",
                "detached_finished":[{"task_id":"b-41","status":"completed","exit_code":0}],
                "detached_running":[{"task_id":"b-41","status":"running"}]
            }))
            .unwrap(),
        ));
        let report = draft.background_tasks.as_ref().unwrap();
        assert_eq!(report.owner_agent_path, draft.sender_path);
        assert!(report.detached_running.is_empty());
        let mail = super::PendingResultMail::new(id, 7, draft, true);
        store.save_mail(&mail).unwrap();
        assert_eq!(store.pending_mail().unwrap(), vec![mail.clone()]);
        let mut older = mail;
        older.identity.inbox_seq = 3;
        store.save_mail(&older).unwrap();
        store.acknowledge_mail(id).unwrap();
        assert_eq!(store.mail_high_water().unwrap()["root"], 7);
    }

    #[test]
    fn store_atomic_0600_roundtrip_and_nofollow_checks() {
        let dir = tempfile::tempdir().unwrap();
        let root_path = dir.path().join("root-1.jsonl");
        let store = SubagentStore::open(&root_path).unwrap();
        let sid = "0193a2b4-1234-7000-8000-000000000001";
        let rec = sample_record(sid, store.directory());

        store.write_record(&rec).unwrap();
        let meta_path = store.directory().join(format!("{sid}.meta.json"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&meta_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        assert_eq!(store.read_record(sid).unwrap(), rec);

        // checked_transcript_path checks subagents/, subagents/<root>/, and every component.
        let tx = store.directory().join(format!("{sid}.jsonl"));
        std::fs::write(&tx, "{\"schema_version\":4}\n").unwrap();
        assert_eq!(store.checked_transcript_path(&tx).unwrap(), tx);

        assert!(matches!(
            store.checked_transcript_path(dir.path().join("outside.jsonl")),
            Err(SubagentError::Persistence(_))
        ));
        assert!(matches!(
            store.checked_transcript_path(
                store.directory().join("nested").join("..").join("x.jsonl")
            ),
            Err(SubagentError::Persistence(_))
        ));

        #[cfg(unix)]
        {
            let linked_tx = store.directory().join("linked.jsonl");
            std::os::unix::fs::symlink(&tx, &linked_tx).unwrap();
            assert!(matches!(
                store.checked_transcript_path(&linked_tx),
                Err(SubagentError::Persistence(_))
            ));

            let linked_sid = "0193a2b4-1234-7000-8000-000000000002";
            let linked_meta = store.directory().join(format!("{linked_sid}.meta.json"));
            std::os::unix::fs::symlink(&meta_path, &linked_meta).unwrap();
            assert!(matches!(
                store.read_record(linked_sid),
                Err(SubagentError::Persistence(_))
            ));
        }

        store.remove_record(sid).unwrap();
        assert!(matches!(
            store.read_record(sid),
            Err(SubagentError::NotFound)
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn store_turn_effect_recorder_serializes_concurrent_writes_and_preserves_accepted_marks()
    {
        let dir = tempfile::tempdir().unwrap();
        let root_path = dir.path().join("root-1.jsonl");
        let store = SubagentStore::open(&root_path).unwrap();
        let sid = "0193a2b4-1234-7000-8000-000000000099";
        let initial = sample_record(sid, store.directory());
        store.write_record(&initial).unwrap();

        let key_accept = TurnEffectKey::new(sid, "wake-1", "call-accept");
        let key_rollback = TurnEffectKey::new(sid, "wake-1", "call-rollback");

        store
            .record_provisional(&key_accept, TurnEffectKind::SpawnAgent)
            .await
            .unwrap();
        store
            .record_provisional(&key_rollback, TurnEffectKind::SendAgentMessage)
            .await
            .unwrap();

        // Finalize call-accept and concurrently issue a stale full-record write + update_record.
        let store_a = store.clone();
        let store_b = store.clone();
        let store_c = store.clone();
        let k_a = key_accept.clone();
        let stale = initial.clone();

        let (r1, r2, r3) = tokio::join!(
            async move {
                store_a
                    .finalize_accepted(&k_a, TurnEffectKind::SpawnAgent)
                    .await
            },
            tokio::task::spawn_blocking(move || store_b.update_record(sid, |rec| {
                rec.status = AgentStatus::Completed;
                rec.snapshot.status = AgentStatus::Completed;
                Ok(())
            })),
            tokio::task::spawn_blocking(move || {
                let mut late = stale;
                late.status = AgentStatus::Completed;
                late.snapshot.status = AgentStatus::Completed;
                store_c.write_record(&late)
            })
        );
        r1.unwrap();
        r2.unwrap().unwrap();
        r3.unwrap().unwrap();

        // Removing a provisional mark for call-rollback does not affect call-accept;
        // removing provisional on an already Accepted key is a no-op.
        store.remove_provisional(&key_rollback).await.unwrap();
        store.remove_provisional(&key_accept).await.unwrap();

        let persisted = store.read_record(sid).unwrap();
        assert_eq!(persisted.status, AgentStatus::Completed);
        assert_eq!(persisted.turn_effects.len(), 1);
        assert_eq!(persisted.turn_effects[0].tool_call_id, "call-accept");
        assert_eq!(persisted.turn_effects[0].kind, TurnEffectKind::SpawnAgent);
        assert_eq!(persisted.turn_effects[0].state, TurnEffectState::Accepted);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn store_preserves_provisional_turn_effects_and_blocks_post_shutdown_stale_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let root_path = dir.path().join("root-1.jsonl");
        let store = SubagentStore::open(&root_path).unwrap();
        let sid = "0193a2b4-1234-7000-8000-000000000101";
        let initial = sample_record(sid, store.directory());
        store.write_record(&initial).unwrap();

        let key_prov = TurnEffectKey::new(sid, "wake-prov", "call-prov");
        store
            .record_provisional(&key_prov, TurnEffectKind::InterruptAgent)
            .await
            .unwrap();

        // A concurrent snapshot write (with empty turn_effects) must NOT erase in-flight Provisional marks!
        let mut snapshot_write = initial.clone();
        snapshot_write.status = AgentStatus::Completed;
        snapshot_write.snapshot.status = AgentStatus::Completed;
        store.write_record(&snapshot_write).unwrap();

        let after_snap = store.read_record(sid).unwrap();
        assert_eq!(after_snap.turn_effects.len(), 1);
        assert_eq!(after_snap.turn_effects[0].tool_call_id, "call-prov");
        assert_eq!(
            after_snap.turn_effects[0].state,
            TurnEffectState::Provisional
        );

        // Once Shutdown is persisted, a stale non-Shutdown write must be ignored!
        let mut shutdown_rec = after_snap.clone();
        shutdown_rec.status = AgentStatus::Shutdown;
        shutdown_rec.resumable = false;
        shutdown_rec.snapshot.status = AgentStatus::Shutdown;
        shutdown_rec.snapshot.resumable = false;
        store.write_record(&shutdown_rec).unwrap();

        store.write_record(&snapshot_write).unwrap();
        let final_rec = store.read_record(sid).unwrap();
        assert_eq!(final_rec.status, AgentStatus::Shutdown);
        assert!(!final_rec.resumable);
    }

    #[test]
    fn store_rejects_stale_lower_persist_seq_snapshot_writes() {
        let dir = tempfile::tempdir().unwrap();
        let root_path = dir.path().join("root-1.jsonl");
        let store = SubagentStore::open(&root_path).unwrap();
        let sid = "0193a2b4-1234-7000-8000-000000000102";

        let mut newer = sample_record(sid, store.directory());
        newer.persist_seq = 5;
        newer.status = AgentStatus::Completed;
        newer.snapshot.status = AgentStatus::Completed;
        newer.snapshot.message = Some("newer-msg".into());
        store.write_record(&newer).unwrap();

        let mut stale = sample_record(sid, store.directory());
        stale.persist_seq = 3;
        stale.status = AgentStatus::Running;
        stale.snapshot.status = AgentStatus::Running;
        stale.snapshot.message = None;
        store.write_record(&stale).unwrap();

        let persisted = store.read_record(sid).unwrap();
        assert_eq!(persisted.persist_seq, 5);
        assert_eq!(persisted.status, AgentStatus::Completed);
        assert_eq!(persisted.snapshot.message.as_deref(), Some("newer-msg"));
    }

    #[test]
    fn write_fork_surface_rejects_concurrent_multi_store_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("subagents/root");
        std::fs::create_dir_all(&store_dir).unwrap();
        let sid = "0193a2b4-1234-7000-8000-000000000103";

        let make_surface = |prompt: String| super::super::config::ForkRequestSurface {
            origins: None,
            effective_system_prompt: prompt,
            system_spans: Vec::new(),
            tool_specs: Vec::new(),
            inherited_environment_context: None,
            effective_route: super::super::config::PersistedRouteSettings {
                provider_id: "openai".into(),
                model_id: "gpt-5".into(),
                api_backend: protocol::ApiBackend::ChatCompletions,
                auth_scheme: protocol::AuthScheme::None,
                base_url: "https://test.example/v1".into(),
                context_window: 64_000,
                max_completion_tokens: 1024,
                context_window_overridden: false,
                max_completion_tokens_overridden: false,
                parallel_tool_calls: None,
                accepts_images: false,
                reasoning: false,
                thinking_level: Some(protocol::ThinkingLevel::Medium),
                thinking_map: BTreeMap::new(),
                model_discovery: false,
                prompt_cache_overrides: None,
                include_stream_options: false,
            },
            effective_thinking_level: Some(protocol::ThinkingLevel::Medium),
        };

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let d = store_dir.clone();
                let b = std::sync::Arc::clone(&barrier);
                let surf = make_surface(format!("surface-{i}"));
                std::thread::spawn(move || {
                    let store = SubagentStore::open_directory(d).unwrap();
                    b.wait();
                    store
                        .write_fork_surface(sid, &surf)
                        .map(|_| format!("surface-{i}"))
                })
            })
            .collect();

        let mut winners = Vec::new();
        let mut errors = 0usize;
        for h in handles {
            match h.join().unwrap() {
                Ok(winner) => winners.push(winner),
                Err(_) => errors += 1,
            }
        }
        assert_eq!(winners.len(), 1, "expected exactly 1 winner: {winners:?}");
        assert_eq!(errors, 7, "all 7 competing stores must be rejected");

        let verifier = SubagentStore::open_directory(store_dir).unwrap();
        let on_disk = verifier.read_fork_surface(sid).unwrap();
        assert_eq!(on_disk.effective_system_prompt, winners[0]);

        // Idempotent retry with exact winner content succeeds.
        assert!(verifier
            .write_fork_surface(sid, &make_surface(winners[0].clone()))
            .is_ok());
    }

    #[test]
    fn locked_rename_fallback_prevents_partial_reads_and_concurrent_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir
            .path()
            .join("0193a2b4-1234-7000-8000-000000000104.fork_surface.json");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(9));
        let stop_reader = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        let reader_target = target.clone();
        let reader_barrier = std::sync::Arc::clone(&barrier);
        let reader_stop = std::sync::Arc::clone(&stop_reader);
        let reader = std::thread::spawn(move || {
            reader_barrier.wait();
            while !reader_stop.load(std::sync::atomic::Ordering::Acquire) {
                match std::fs::read(&reader_target) {
                    Ok(bytes) => {
                        let parsed: serde_json::Value = serde_json::from_slice(&bytes)
                            .expect("concurrent reader must never observe partial/empty JSON");
                        assert!(parsed["writer"].is_u64());
                        assert_eq!(parsed["pad"].as_str().map(str::len), Some(4096));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => panic!("unexpected reader error: {err}"),
                }
            }
        });

        let writers: Vec<_> = (0..8u64)
            .map(|i| {
                let target = target.clone();
                let dir = dir.path().to_path_buf();
                let b = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    let payload = serde_json::json!({
                        "writer": i,
                        "pad": "x".repeat(4096),
                    });
                    let bytes = serde_json::to_vec(&payload).unwrap();
                    let tmp = dir.join(format!("staged-{i}.tmp"));
                    let mut opts = std::fs::OpenOptions::new();
                    opts.write(true).create_new(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::OpenOptionsExt;
                        opts.mode(0o600);
                    }
                    let mut f = opts.open(&tmp).unwrap();
                    f.write_all(&bytes).unwrap();
                    f.flush().unwrap();
                    f.sync_all().unwrap();
                    b.wait();
                    publish_create_new_via_locked_rename(&tmp, &target).map(|()| i)
                })
            })
            .collect();

        let mut winners = Vec::new();
        let mut already_exists = 0usize;
        for w in writers {
            match w.join().unwrap() {
                Ok(id) => winners.push(id),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => already_exists += 1,
                Err(err) => panic!("unexpected fallback publish error: {err}"),
            }
        }
        stop_reader.store(true, std::sync::atomic::Ordering::Release);
        reader.join().unwrap();

        assert_eq!(winners.len(), 1, "expected single winner: {winners:?}");
        assert_eq!(already_exists, 7);
        let final_json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&target).unwrap()).unwrap();
        assert_eq!(final_json["writer"], serde_json::json!(winners[0]));
    }
}
