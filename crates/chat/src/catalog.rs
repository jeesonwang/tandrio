use std::fs;
use std::io::{BufRead, BufReader};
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
    now: Arc<dyn Fn() -> Instant + Send + Sync>,
    inner: Mutex<CatalogInner>,
}

impl SessionCatalog {
    pub fn new(layout: SessionStorageLayout) -> Self {
        Self::with_clock(layout, Instant::now)
    }

    pub fn with_clock(
        layout: SessionStorageLayout,
        now: impl Fn() -> Instant + Send + Sync + 'static,
    ) -> Self {
        Self {
            layout,
            now: Arc::new(now),
            inner: Mutex::new(CatalogInner {
                snapshots: Vec::new(),
            }),
        }
    }

    /// Freeze one connection-owned page of history. `cwd` is a caller-proved
    /// directory; `None` scans stored sessions without inventing a path from a hash.
    pub fn snapshot(&self, cwd: Option<&Path>) -> ChatResult<CatalogSnapshot> {
        let (verified, dirs) = match cwd {
            Some(cwd) => {
                let canonical = cwd.canonicalize()?;
                let workspace = WorkspaceIdentity::new("local".into(), canonical, Vec::new())
                    .map_err(|err| ChatError::PersistenceFailed(err.to_string()))?;
                let dir = self.layout.session_dir(&workspace)?;
                (Some(workspace), vec![dir])
            }
            None => (None, hash_session_dirs(&sessions_root(&self.layout))?),
        };
        let mut items = Vec::new();
        let mut diagnostics = Vec::new();
        for dir in dirs {
            let dir_name = dir
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("")
                .to_string();
            for path in session_id::list_session_paths(&dir)? {
                match describe_session(&path, &dir_name, verified.as_ref()) {
                    Described::Listed(descriptor) => items.push(descriptor),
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
    layout.root.join(".nanobuild").join("sessions")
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
) -> Described {
    let session_id = match path.file_stem().and_then(|stem| stem.to_str()) {
        Some(session_id) => session_id.to_string(),
        None => return Described::Skip,
    };
    if path_is_child_history(path) {
        return Described::Skip;
    }
    let manifest = read_manifest(path);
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
        // Parsed but unproved (stale schema or roots). A hash-matching
        // environment record or the caller-verified cwd may still list it.
    }
    if let Some(text) = environment_text(path) {
        if let Some(cwd) =
            cwd_from_environment(&text).and_then(|cwd| prove_cwd(cwd, directory_name))
        {
            if let Ok(workspace) = local_workspace(cwd) {
                return Described::Listed(descriptor(path, session_id, workspace, None));
            }
        }
        // A `<cwd>` that does not prove this directory is not a verdict.
    }
    if let Some(verified) = verified {
        if verified
            .roots()
            .first()
            .and_then(|root| session_id::cwd_hash(root).ok())
            .as_deref()
            == Some(directory_name)
        {
            return Described::Listed(descriptor(path, session_id, verified.clone(), None));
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
    let cwd = roots.first()?.clone();
    let hash = session_id::cwd_hash(&cwd).ok()?;
    if hash != directory_name {
        return None;
    }
    let mut extra = roots;
    let cwd = extra.remove(0);
    WorkspaceIdentity::new(manifest.namespace.clone(), cwd, extra).ok()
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
    let session_id = session_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| ChatError::PersistenceFailed("session path has no id".into()))?
        .to_string();
    let cwd = workspace
        .roots()
        .first()
        .ok_or_else(|| ChatError::PersistenceFailed("workspace has no directory".into()))?;
    let directory_hash = session_id::cwd_hash(cwd)?;
    let manifest = SessionManifestFile {
        schema_version: MANIFEST_SCHEMA_VERSION,
        session_id,
        namespace: workspace.namespace().to_string(),
        roots: workspace
            .roots()
            .iter()
            .map(|root| root.display().to_string())
            .collect(),
        title: None,
        updated_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        child: child || path_is_child_history(session_path),
        directory_hash,
    };
    let bytes = serde_json::to_vec(&manifest)?;
    persist::write_private_bytes(&session_manifest_path(session_path), &bytes)?;
    Ok(())
}

/// Persist a manifest for a session whose cwd is proved by the caller-supplied
/// environment or an existing environment record that matches the directory hash.
/// Does not invent a directory from the hash.
pub(crate) fn backfill_manifest_on_open(
    session_path: &Path,
    environment: Option<&str>,
    items: &[ConversationItem],
) -> ChatResult<()> {
    if session_manifest_path(session_path).is_file() {
        return Ok(());
    }
    let directory_name = session_path
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("");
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
            let workspace = local_workspace(proved)?;
            return write_session_manifest(
                session_path,
                &workspace,
                path_is_child_history(session_path),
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

fn read_manifest(session_path: &Path) -> Option<Result<SessionManifestFile, ()>> {
    let path = session_manifest_path(session_path);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return Some(Err(())),
    };
    Some(serde_json::from_slice(&bytes).map_err(|_| ()))
}

fn path_is_child_history(path: &Path) -> bool {
    path.components()
        .any(|component| component.as_os_str() == "subagents")
}

fn environment_text(path: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    for (index, line) in BufReader::new(file).lines().enumerate() {
        if index > 32 {
            break;
        }
        let line = line.ok()?;
        let Ok(item) = serde_json::from_str::<ConversationItem>(line.trim()) else {
            continue;
        };
        if item.is_environment_context() {
            let ConversationItem::User(user) = item else {
                continue;
            };
            return Some(user.content);
        }
    }
    None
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
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">");
    let path = PathBuf::from(unescaped);
    path.is_absolute().then_some(path)
}
