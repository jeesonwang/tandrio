use std::fs;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Instant, UNIX_EPOCH};

use protocol::{ConversationItem, WorkspaceIdentity};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::persist;
use crate::session_id::{self, SessionStorageLayout};
use crate::{ChatError, ChatResult};

pub const CATALOG_PAGE_SIZE: usize = 100;
pub const CATALOG_MAX_SNAPSHOTS: usize = 8;
pub const CATALOG_SNAPSHOT_TTL: std::time::Duration = std::time::Duration::from_secs(5 * 60);
const MANIFEST_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDescriptor {
    pub session_id: String,
    pub workspace: WorkspaceIdentity,
    pub title: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogSnapshot {
    pub snapshot_id: String,
    pub session_ids: Vec<String>,
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogPage {
    pub items: Vec<SessionDescriptor>,
    pub offset: usize,
    pub total: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SessionManifestFile {
    schema_version: u32,
    session_id: String,
    namespace: String,
    roots: Vec<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    child: bool,
    #[serde(default)]
    directory_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_session_id: Option<String>,
}

struct StoredSnapshot {
    id: String,
    created: Instant,
    items: Vec<SessionDescriptor>,
}

struct CatalogInner {
    snapshots: Vec<StoredSnapshot>,
}

pub struct SessionCatalog {
    layout: SessionStorageLayout,
    tandrio_dir: Option<PathBuf>,
    now: Arc<dyn Fn() -> Instant + Send + Sync>,
    inner: Mutex<CatalogInner>,
}

impl SessionCatalog {
    pub fn new(layout: SessionStorageLayout) -> Self {
        Self::with_clock(layout, Instant::now)
    }

    pub fn new_in_tandrio_dir(tandrio_dir: PathBuf) -> Self {
        Self {
            layout: SessionStorageLayout {
                root: tandrio_dir.clone(),
            },
            tandrio_dir: Some(tandrio_dir),
            now: Arc::new(Instant::now),
            inner: Mutex::new(CatalogInner {
                snapshots: Vec::new(),
            }),
        }
    }

    pub fn with_clock(
        layout: SessionStorageLayout,
        now: impl Fn() -> Instant + Send + Sync + 'static,
    ) -> Self {
        Self {
            layout,
            tandrio_dir: None,
            now: Arc::new(now),
            inner: Mutex::new(CatalogInner {
                snapshots: Vec::new(),
            }),
        }
    }

    fn tandrio_dir_path(&self) -> PathBuf {
        self.tandrio_dir
            .clone()
            .unwrap_or_else(|| self.layout.root.join(".tandrio"))
    }

    fn sessions_root_path(&self) -> PathBuf {
        match &self.tandrio_dir {
            Some(dir) => dir.join("sessions"),
            None => sessions_root(&self.layout),
        }
    }

    fn session_dir_for(&self, workspace: &WorkspaceIdentity) -> ChatResult<PathBuf> {
        match &self.tandrio_dir {
            Some(dir) => Ok(dir
                .join("sessions")
                .join(session_id::workspace_hash(workspace)?)),
            None => self.layout.session_dir(workspace),
        }
    }

    /// Freeze one connection-owned page of history. `cwd` is a caller-proved
    /// directory; `None` scans stored sessions without inventing a path from a hash.
    pub fn snapshot(&self, cwd: Option<&Path>) -> ChatResult<CatalogSnapshot> {
        let workspace = cwd
            .map(|cwd| local_workspace(cwd.canonicalize()?))
            .transpose()?;
        self.snapshot_identity(workspace.as_ref(), None)
    }

    /// Freeze history for this authority and primary root. Additional roots do
    /// not grant access to another workspace's history.
    pub fn snapshot_workspace(&self, workspace: &WorkspaceIdentity) -> ChatResult<CatalogSnapshot> {
        self.snapshot_identity(Some(workspace), Some(workspace.namespace()))
    }

    pub fn snapshot_namespace(&self, namespace: &str) -> ChatResult<CatalogSnapshot> {
        self.snapshot_identity(None, Some(namespace))
    }

    fn snapshot_identity(
        &self,
        verified: Option<&WorkspaceIdentity>,
        namespace: Option<&str>,
    ) -> ChatResult<CatalogSnapshot> {
        for path in [self.tandrio_dir_path(), self.sessions_root_path()] {
            match fs::symlink_metadata(path) {
                Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                    return Err(ChatError::PersistenceFailed(
                        "session catalog directory is not trusted".into(),
                    ))
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        let dirs = match verified {
            Some(workspace) => vec![self.session_dir_for(workspace)?],
            None => hash_session_dirs(&self.sessions_root_path())?,
        };
        let mut items = Vec::new();
        let mut diagnostics = Vec::new();
        for dir in dirs {
            if fs::symlink_metadata(&dir)
                .is_ok_and(|meta| meta.file_type().is_symlink() || !meta.is_dir())
            {
                continue;
            }
            let dir_name = dir
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("")
                .to_string();
            for path in session_id::list_session_paths(&dir)? {
                if !fs::symlink_metadata(&path)
                    .is_ok_and(|meta| meta.is_file() && !meta.file_type().is_symlink())
                {
                    continue;
                }
                match describe_session(&path, &dir_name, verified, &mut diagnostics) {
                    Described::Listed(descriptor) => {
                        let canonical = |namespace: &str| {
                            if matches!(namespace, "native" | "local") {
                                "native".to_string()
                            } else {
                                namespace.to_string()
                            }
                        };
                        if namespace.is_none_or(|namespace| {
                            canonical(namespace) == canonical(descriptor.workspace.namespace())
                        }) {
                            items.push(descriptor);
                        }
                    }
                    Described::Skip => {}
                    Described::Diagnostic(message) => diagnostics.push(message),
                }
            }
        }
        items.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| right.session_id.cmp(&left.session_id))
        });
        diagnostics.sort();
        let session_ids = items.iter().map(|item| item.session_id.clone()).collect();
        let snapshot_id = Uuid::now_v7().to_string();
        let created = (self.now)();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        expire(&mut guard.snapshots, created);
        while guard.snapshots.len() >= CATALOG_MAX_SNAPSHOTS {
            guard.snapshots.remove(0);
        }
        guard.snapshots.push(StoredSnapshot {
            id: snapshot_id.clone(),
            created,
            items,
        });
        Ok(CatalogSnapshot {
            snapshot_id,
            session_ids,
            diagnostics,
        })
    }

    pub fn page(&self, snapshot_id: &str, offset: usize) -> ChatResult<CatalogPage> {
        if snapshot_id.contains('/') || snapshot_id.contains('\\') {
            return Err(ChatError::PersistenceFailed(
                "session catalog snapshot is not a path".into(),
            ));
        }
        let now = (self.now)();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        expire(&mut guard.snapshots, now);
        let stored = guard
            .snapshots
            .iter()
            .find(|snapshot| snapshot.id == snapshot_id)
            .ok_or_else(|| {
                ChatError::PersistenceFailed("unknown session catalog snapshot".into())
            })?;
        let total = stored.items.len();
        let start = offset.min(total);
        let end = start.saturating_add(CATALOG_PAGE_SIZE).min(total);
        Ok(CatalogPage {
            items: stored.items[start..end].to_vec(),
            offset: start,
            total,
        })
    }
}

fn expire(snapshots: &mut Vec<StoredSnapshot>, now: Instant) {
    snapshots
        .retain(|snapshot| now.saturating_duration_since(snapshot.created) < CATALOG_SNAPSHOT_TTL);
}

fn sessions_root(layout: &SessionStorageLayout) -> PathBuf {
    layout.root.join(".tandrio").join("sessions")
}

fn hash_session_dirs(root: &Path) -> ChatResult<Vec<PathBuf>> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if is_directory_hash(&name) {
            dirs.push(path);
        }
    }
    Ok(dirs)
}

fn is_directory_hash(name: &str) -> bool {
    name.len() == 16 && name.chars().all(|ch| ch.is_ascii_hexdigit())
}

enum Described {
    Listed(SessionDescriptor),
    Skip,
    Diagnostic(String),
}

fn describe_session(
    path: &Path,
    directory_name: &str,
    verified: Option<&WorkspaceIdentity>,
    diagnostics: &mut Vec<String>,
) -> Described {
    let session_id = match path.file_stem().and_then(|stem| stem.to_str()) {
        Some(session_id) => session_id.to_string(),
        None => return Described::Skip,
    };
    if crate::session_deletion_pending(path) || path_is_child_history(path) {
        return Described::Skip;
    }
    let manifest = read_manifest(path);
    let mut recovery = ManifestRecovery::default();
    if let Some(Ok(manifest)) = &manifest {
        if manifest.child || manifest.session_id != session_id {
            return if manifest.child {
                Described::Skip
            } else {
                Described::Diagnostic(unproved(&session_id, directory_name))
            };
        }
        if let Some(workspace) = workspace_from_manifest(manifest, directory_name) {
            return Described::Listed(descriptor(
                path,
                session_id,
                workspace,
                manifest.title.clone(),
            ));
        }
        // Only obsolete local manifests retain the historical proved-cwd
        // fallback. A malformed current identity must never become local.
        if manifest.schema_version == MANIFEST_SCHEMA_VERSION
            || !matches!(manifest.namespace.as_str(), "local" | "native")
        {
            return Described::Diagnostic(unproved(&session_id, directory_name));
        }
    } else if manifest.is_some() {
        // Do not reinterpret a remote workspace as a local directory, follow
        // a symlink, or override contradictory identity fields. Only a local
        // cwd independently proved below may recover damaged metadata.
        if verified.is_some_and(|ws| !matches!(ws.namespace(), "native" | "local")) {
            return Described::Diagnostic(unproved(&session_id, directory_name));
        }
        let Some(fields) = repairable_manifest(path, directory_name) else {
            return Described::Diagnostic(unproved(&session_id, directory_name));
        };
        recovery = fields;
        diagnostics.push(format!(
            "session {session_id} has a damaged workspace manifest"
        ));
    }
    if let Some(text) = environment_text(path) {
        if let Some(cwd) =
            cwd_from_environment(&text).and_then(|cwd| prove_cwd(cwd, directory_name))
        {
            if let Ok(workspace) = recovery.workspace(cwd) {
                return Described::Listed(descriptor(path, session_id, workspace, recovery.title));
            }
        }
        // A `<cwd>` that does not prove this directory is not a verdict.
    }
    if let Some(verified) = verified {
        if matches!(verified.namespace(), "local" | "native")
            && verified
                .roots()
                .first()
                .and_then(|root| session_id::cwd_hash(root).ok())
                .as_deref()
                == Some(directory_name)
        {
            return Described::Listed(descriptor(
                path,
                session_id,
                verified.clone(),
                recovery.title,
            ));
        }
    }
    Described::Diagnostic(unproved(&session_id, directory_name))
}

fn descriptor(
    path: &Path,
    session_id: String,
    workspace: WorkspaceIdentity,
    manifest_title: Option<String>,
) -> SessionDescriptor {
    let title = crate::session_preview::session_picker_title(path).or(manifest_title);
    SessionDescriptor {
        session_id,
        workspace,
        title,
        updated_at: updated_at(path),
    }
}

fn unproved(session_id: &str, directory_hash: &str) -> String {
    tracing::warn!(
        session_id,
        directory_hash,
        "session cwd cannot be proved; refusing to guess a directory"
    );
    format!(
        "session {session_id} directory hash {directory_hash} cwd cannot be proved; refusing to guess a directory"
    )
}

fn workspace_from_manifest(
    manifest: &SessionManifestFile,
    directory_name: &str,
) -> Option<WorkspaceIdentity> {
    if manifest.schema_version != MANIFEST_SCHEMA_VERSION {
        return None;
    }
    let roots: Vec<PathBuf> = manifest.roots.iter().map(PathBuf::from).collect();
    let mut extra = roots;
    if extra.is_empty() {
        return None;
    }
    let cwd = extra.remove(0);
    let workspace = WorkspaceIdentity::new(manifest.namespace.clone(), cwd, extra).ok()?;
    let hash = session_id::workspace_hash(&workspace).ok()?;
    if hash != directory_name
        || (!manifest.directory_hash.is_empty() && manifest.directory_hash != hash)
    {
        return None;
    }
    Some(workspace)
}

fn local_workspace(cwd: PathBuf) -> Result<WorkspaceIdentity, ChatError> {
    WorkspaceIdentity::new("local".into(), cwd, Vec::new())
        .map_err(|err| ChatError::PersistenceFailed(err.to_string()))
}

fn prove_cwd(cwd: PathBuf, directory_name: &str) -> Option<PathBuf> {
    if !cwd.is_absolute() {
        return None;
    }
    let canonical = cwd.canonicalize().ok()?;
    let hash = session_id::cwd_hash(&canonical).ok()?;
    (hash == directory_name).then_some(canonical)
}

pub fn session_activity_timestamp(path: &Path) -> String {
    updated_at(path)
}

fn updated_at(path: &Path) -> String {
    let modified = fs::metadata(path)
        .and_then(|meta| meta.modified())
        .unwrap_or(UNIX_EPOCH);
    chrono::DateTime::<chrono::Utc>::from(modified)
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

pub fn session_manifest_path(session: &Path) -> PathBuf {
    let mut name = session.file_name().unwrap_or_default().to_os_string();
    name.push(".manifest.json");
    session.with_file_name(name)
}

pub fn write_session_manifest(
    session_path: &Path,
    workspace: &WorkspaceIdentity,
    child: bool,
) -> ChatResult<()> {
    // ACP re-declares its roots on resume. Preserve descriptive metadata
    // for this exact session without restoring access from a previous client.
    let directory = session_id::workspace_hash(workspace)?;
    let metadata = match read_manifest(session_path) {
        Some(Ok(existing))
            if session_path.file_stem().and_then(|s| s.to_str()) == Some(&existing.session_id)
                && existing.child == (child || path_is_child_history(session_path))
                && workspace_from_manifest(&existing, &directory).is_some() =>
        {
            ManifestRecovery {
                title: existing.title,
                parent_session_id: existing.parent_session_id,
                ..Default::default()
            }
        }
        Some(Err(())) if !child => {
            repairable_manifest(session_path, &directory).unwrap_or_default()
        }
        _ => ManifestRecovery::default(),
    };
    persist_manifest(session_path, workspace, child, directory, metadata)
}

fn persist_manifest(
    session_path: &Path,
    workspace: &WorkspaceIdentity,
    child: bool,
    directory_hash: String,
    metadata: ManifestRecovery,
) -> ChatResult<()> {
    let session_id = session_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| ChatError::PersistenceFailed("session path has no id".into()))?
        .to_string();
    let manifest = SessionManifestFile {
        schema_version: MANIFEST_SCHEMA_VERSION,
        session_id,
        namespace: workspace.namespace().to_string(),
        roots: workspace
            .roots()
            .iter()
            .map(|root| root.display().to_string())
            .collect(),
        title: metadata.title,
        updated_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        child: child || path_is_child_history(session_path),
        directory_hash,
        parent_session_id: metadata.parent_session_id,
    };
    let manifest_path = session_manifest_path(session_path);
    if let Some(parent) = manifest_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec(&manifest)?;
    persist::write_private_bytes_atomic(&manifest_path, &bytes)?;
    Ok(())
}

/// Record `parent_session_id` on an existing session manifest while preserving
/// existing fields such as `child: false`.
pub fn set_manifest_parent_session_id(
    session_path: &Path,
    parent_session_id: &str,
) -> ChatResult<()> {
    let manifest_path = session_manifest_path(session_path);
    let bytes = match read_catalog_file(&manifest_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut manifest: SessionManifestFile = serde_json::from_slice(&bytes)?;
    manifest.parent_session_id = Some(parent_session_id.to_string());
    let updated = serde_json::to_vec(&manifest)?;
    persist::write_private_bytes_atomic(&manifest_path, &updated)?;
    Ok(())
}

/// Read the recorded `parent_session_id` from a session manifest, if present.
pub fn read_manifest_parent_session_id(session_path: &Path) -> Option<String> {
    read_manifest(session_path)?
        .ok()
        .and_then(|manifest| manifest.parent_session_id)
}

#[derive(Default)]
struct ManifestRecovery {
    namespace: Option<String>,
    additional: Vec<PathBuf>,
    title: Option<String>,
    parent_session_id: Option<String>,
}

impl ManifestRecovery {
    fn workspace(&self, proved: PathBuf) -> ChatResult<WorkspaceIdentity> {
        WorkspaceIdentity::new(
            self.namespace.clone().unwrap_or_else(|| "local".into()),
            proved,
            self.additional.clone(),
        )
        .map_err(|err| ChatError::PersistenceFailed(err.to_string()))
    }
}

// Preserve independently valid fields only after checking every supplied
// identity field. An unreadable file or a conflicting identity is not repairable.
fn repairable_manifest(path: &Path, directory: &str) -> Option<ManifestRecovery> {
    let bytes = read_catalog_file(&session_manifest_path(path)).ok()?;
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Some(ManifestRecovery::default());
    };
    if serde_json::from_slice::<SessionManifestFile>(&bytes).is_ok() {
        return None;
    }
    let id = path.file_stem().and_then(|s| s.to_str());
    let compatible = value
        .get("child")
        .is_none_or(|v| v.as_bool() == Some(false))
        && value.get("session_id").is_none_or(|v| v.as_str() == id)
        && value
            .get("namespace")
            .is_none_or(|v| matches!(v.as_str(), Some("local" | "native")))
        && value
            .get("directory_hash")
            .is_none_or(|v| v.as_str() == Some(directory))
        && value
            .get("schema_version")
            .is_none_or(|v| v.as_u64() == Some(u64::from(MANIFEST_SCHEMA_VERSION)))
        && value.get("roots").is_none_or(|v| {
            v.get(0)
                .and_then(|root| root.as_str())
                .and_then(|cwd| prove_cwd(cwd.into(), directory))
                .is_some()
        });
    if !compatible {
        return None;
    }
    let string = |key: &str| value.get(key)?.as_str().map(str::to_owned);
    let additional = value
        .get("roots")
        .and_then(|roots| roots.as_array())
        .into_iter()
        .flatten()
        .skip(1)
        .filter_map(|root| root.as_str().map(PathBuf::from))
        .filter(|root| root.is_absolute())
        .collect();
    Some(ManifestRecovery {
        namespace: string("namespace"),
        additional,
        title: string("title"),
        parent_session_id: string("parent_session_id"),
    })
}

/// Persist a manifest for a session whose cwd is proved by the caller-supplied
/// environment or an existing environment record that matches the directory hash.
/// Does not invent a directory from the hash.
pub(crate) fn backfill_manifest_on_open(
    session_path: &Path,
    environment: Option<&str>,
    items: &[ConversationItem],
) -> ChatResult<()> {
    let directory_name = session_path
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let recovery = match read_manifest(session_path) {
        Some(Ok(_)) => return Ok(()),
        Some(Err(())) => match repairable_manifest(session_path, directory_name) {
            Some(fields) => fields,
            None => return Ok(()),
        },
        None => ManifestRecovery::default(),
    };
    let claimed = environment.and_then(cwd_from_environment).or_else(|| {
        items.iter().find_map(|item| {
            if !item.is_environment_context() {
                return None;
            }
            let ConversationItem::User(user) = item else {
                return None;
            };
            cwd_from_environment(&user.content)
        })
    });
    if let Some(cwd) = claimed.clone() {
        if let Some(proved) = prove_cwd(cwd, directory_name) {
            let workspace = recovery.workspace(proved)?;
            return persist_manifest(
                session_path,
                &workspace,
                path_is_child_history(session_path),
                directory_name.to_owned(),
                recovery,
            );
        }
    }
    if claimed.is_some() || is_directory_hash(directory_name) {
        tracing::warn!(
            session_id = session_path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or(""),
            directory_hash = directory_name,
            "session cwd cannot be proved; refusing to guess a directory"
        );
    }
    Ok(())
}

pub(crate) fn manifest_namespace(path: &Path) -> Option<String> {
    read_manifest(path)?.ok().map(|m| m.namespace)
}

fn read_manifest(session_path: &Path) -> Option<Result<SessionManifestFile, ()>> {
    let path = session_manifest_path(session_path);
    let bytes = match read_catalog_file(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return Some(Err(())),
    };
    Some(serde_json::from_slice(&bytes).map_err(|_| ()))
}

fn path_is_child_history(path: &Path) -> bool {
    path.ancestors()
        .take_while(|ancestor| ancestor.file_name().is_none_or(|name| name != "sessions"))
        .any(|ancestor| ancestor.file_name().is_some_and(|name| name == "subagents"))
}

const MAX_MANIFEST_FILE_BYTES: usize = 4 * 1024 * 1024;
const MAX_ENV_LINE_BYTES: usize = 1024 * 1024;

fn environment_text(path: &Path) -> Option<String> {
    let file = open_catalog_file(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    for _ in 0..=32 {
        match persist::read_bounded_jsonl_line_with_limit(&mut reader, &mut buf, MAX_ENV_LINE_BYTES)
        {
            Ok(persist::BoundedLineRead::Line(line)) => {
                let Ok(text) = std::str::from_utf8(line.content) else {
                    continue;
                };
                let Ok(item) = serde_json::from_str::<ConversationItem>(text.trim()) else {
                    continue;
                };
                if item.is_environment_context() {
                    let ConversationItem::User(user) = item else {
                        continue;
                    };
                    return Some(user.content);
                }
            }
            Ok(persist::BoundedLineRead::Oversized { has_newline, .. }) => {
                if !has_newline {
                    persist::skip_rest_of_line(&mut reader).ok()?;
                }
            }
            Ok(persist::BoundedLineRead::Eof) | Err(_) => break,
        }
    }
    None
}

fn open_catalog_file(path: &Path) -> std::io::Result<fs::File> {
    persist::open_regular_nofollow(path)
}

fn read_catalog_file(path: &Path) -> std::io::Result<Vec<u8>> {
    persist::read_regular_bounded(path, MAX_MANIFEST_FILE_BYTES)
}

fn cwd_from_environment(content: &str) -> Option<PathBuf> {
    const OPEN: &str = "<cwd>";
    const CLOSE: &str = "</cwd>";
    let start = content.find(OPEN)? + OPEN.len();
    let end = content[start..].find(CLOSE)? + start;
    let raw = content[start..end].trim();
    if raw.is_empty() {
        return None;
    }
    let unescaped = raw
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    let path = PathBuf::from(unescaped);
    path.is_absolute().then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_parent_session_id_round_trips_and_tolerates_legacy_files() {
        let dir = tempfile::tempdir().unwrap();
        let ws_dir = dir.path().join("workspace");
        fs::create_dir_all(&ws_dir).unwrap();
        let ws_canon = ws_dir.canonicalize().unwrap();
        let workspace = WorkspaceIdentity::new("native".into(), ws_canon, Vec::new()).unwrap();
        let session_path = dir.path().join("forked-1.jsonl");
        fs::write(&session_path, "").unwrap();

        write_session_manifest(&session_path, &workspace, false).unwrap();
        assert_eq!(read_manifest_parent_session_id(&session_path), None);

        set_manifest_parent_session_id(&session_path, "src-1").unwrap();
        assert_eq!(
            read_manifest_parent_session_id(&session_path).as_deref(),
            Some("src-1")
        );
        let manifest = read_manifest(&session_path).unwrap().unwrap();
        assert!(!manifest.child);
        assert_eq!(manifest.session_id, "forked-1");

        // Legacy manifest without parent_session_id still deserializes cleanly.
        let legacy_path = dir.path().join("legacy-1.jsonl");
        let legacy_json = serde_json::json!({
            "schema_version": MANIFEST_SCHEMA_VERSION,
            "session_id": "legacy-1",
            "namespace": "native",
            "roots": [workspace.roots()[0].display().to_string()],
            "title": null,
            "updated_at": "2026-01-01T00:00:00Z",
            "child": false,
            "directory_hash": "hash"
        });
        fs::write(
            session_manifest_path(&legacy_path),
            serde_json::to_vec(&legacy_json).unwrap(),
        )
        .unwrap();
        assert_eq!(read_manifest_parent_session_id(&legacy_path), None);
        let parsed = read_manifest(&legacy_path).unwrap().unwrap();
        assert_eq!(parsed.session_id, "legacy-1");
        assert!(!parsed.child);
    }
}
