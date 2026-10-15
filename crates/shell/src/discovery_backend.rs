use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use protocol::ExecutionOwner;
use skills::{
    DiscoveryRoots, DiscoverySource, SkillCatalog, SkillSourceEntry, SkillSourceError, SkillsConfig,
};
use tokio_util::sync::CancellationToken;
use tools::{
    BackendErrorKind, BackendOperationContext, DirectoryEntryKind, FileBackend, FileIntent,
    ReadGuardPhase, TextSnapshot, WorkspaceIdentity, AGENTS_MD_FILENAME,
};

/// Adapts an already configured file authority. Skills never see the tools crate.
pub struct BackendDiscoverySource {
    files: Arc<dyn FileBackend>,
    cancel: CancellationToken,
    owner: ExecutionOwner,
}

impl BackendDiscoverySource {
    pub fn new(
        files: Arc<dyn FileBackend>,
        cancel: CancellationToken,
        owner: ExecutionOwner,
    ) -> Self {
        Self {
            files,
            cancel,
            owner,
        }
    }

    fn operation(&self) -> BackendOperationContext {
        BackendOperationContext {
            owner: self.owner.clone(),
            cancel: self.cancel.clone(),
            phase: ReadGuardPhase::Preview,
        }
    }
}

impl DiscoverySource for BackendDiscoverySource {
    fn read(
        &self,
        path: PathBuf,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, SkillSourceError>> + Send>> {
        let files = Arc::clone(&self.files);
        let cancel = self.cancel.clone();
        let op = self.operation();
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(SkillSourceError::cancelled());
            }
            let read = async {
                let identity = files
                    .resolve(&path, FileIntent::Read, &op)
                    .await
                    .map_err(source_error)?;
                match files
                    .read_text(&identity, &op)
                    .await
                    .map_err(source_error)?
                {
                    TextSnapshot::Present { text, .. } => Ok(text.into_bytes()),
                    TextSnapshot::Missing => Err(SkillSourceError::new("not found")),
                }
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(SkillSourceError::cancelled()),
                result = read => result,
            }
        })
    }

    fn list(
        &self,
        path: PathBuf,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SkillSourceEntry>, SkillSourceError>> + Send>> {
        let files = Arc::clone(&self.files);
        let cancel = self.cancel.clone();
        let op = self.operation();
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(SkillSourceError::cancelled());
            }
            let list = async {
                let identity = files
                    .resolve(&path, FileIntent::Read, &op)
                    .await
                    .map_err(source_error)?;
                let entries = files.list_dir(&identity, &op).await.map_err(source_error)?;
                Ok(entries
                    .into_iter()
                    .map(|entry| SkillSourceEntry {
                        is_dir: entry.kind == DirectoryEntryKind::Directory,
                        path: entry.path,
                    })
                    .collect())
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(SkillSourceError::cancelled()),
                result = list => result,
            }
        })
    }
}

fn source_error(error: tools::BackendError) -> SkillSourceError {
    if error.kind() == BackendErrorKind::NotFound {
        SkillSourceError::new("not found")
    } else if error.kind() == BackendErrorKind::Cancelled {
        SkillSourceError::cancelled()
    } else {
        SkillSourceError::new(error.to_string())
    }
}

pub fn startup_owner() -> ExecutionOwner {
    ExecutionOwner {
        session_id: "startup".into(),
        executor_id: None,
        turn_id: None,
    }
}

pub fn uses_explicit_discovery(files: &dyn FileBackend) -> bool {
    let authority = files.authority();
    authority != "native" && authority != "local"
}

pub async fn discover_authorized(
    files: Arc<dyn FileBackend>,
    roots: &DiscoveryRoots,
    config: &SkillsConfig,
    cancel: CancellationToken,
) -> Result<SkillCatalog, String> {
    if !uses_explicit_discovery(files.as_ref()) {
        return skills::discover(roots, config).map_err(|error| error.to_string());
    }
    let source = BackendDiscoverySource::new(files, cancel, startup_owner());
    skills::discover_with(&source, roots, config)
        .await
        .map_err(|error| error.to_string())
}

/// Read AGENTS.md through the discovery authority. Does not stat the local disk.
///
/// Eligible files are inside workspace roots or an already authorized user dir.
/// Local parent directories are not joined onto remote paths. A resolved path
/// outside those roots is not copied into the prompt.
pub async fn read_agents_markdown(
    files: Arc<dyn FileBackend>,
    workspace: &WorkspaceIdentity,
    roots: &DiscoveryRoots,
    cancel: CancellationToken,
) -> (String, Vec<PathBuf>, Vec<PathBuf>) {
    let allowed = allowed_agent_dirs(workspace, roots);
    let op = BackendOperationContext {
        owner: startup_owner(),
        cancel: cancel.clone(),
        phase: ReadGuardPhase::Preview,
    };
    let mut chunks = Vec::new();
    let mut paths = Vec::new();
    for dir in &allowed {
        let requested = dir.join(AGENTS_MD_FILENAME);
        if !agent_file_allowed(&requested, &allowed) {
            continue;
        }
        let found =
            read_allowed_agent_file(Arc::clone(&files), &cancel, &op, requested, allowed.clone())
                .await;
        if let Some((path, text)) = found {
            if !agent_file_allowed(&path, &allowed) {
                continue;
            }
            chunks.push(format!("{}\n{text}", path.display()));
            paths.push(path);
        }
    }
    (chunks.join("\n\n"), paths, allowed)
}

fn allowed_agent_dirs(workspace: &WorkspaceIdentity, roots: &DiscoveryRoots) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(user) = &roots.user_dir {
        push_unique_dir(&mut dirs, user);
    }
    for root in workspace.roots() {
        push_unique_dir(&mut dirs, root);
    }
    dirs
}

fn push_unique_dir(dirs: &mut Vec<PathBuf>, path: &std::path::Path) {
    let path = protocol::workspace::normalize_lexically(path);
    if dirs.iter().any(|existing| existing == &path) {
        return;
    }
    dirs.push(path);
}

fn agent_file_allowed(path: &std::path::Path, dirs: &[PathBuf]) -> bool {
    let path = protocol::workspace::normalize_lexically(path);
    if path.file_name().and_then(|name| name.to_str()) != Some(AGENTS_MD_FILENAME) {
        return false;
    }
    dirs.iter().any(|dir| path.starts_with(dir))
}

async fn read_allowed_agent_file(
    files: Arc<dyn FileBackend>,
    cancel: &CancellationToken,
    op: &BackendOperationContext,
    requested: PathBuf,
    allowed: Vec<PathBuf>,
) -> Option<(PathBuf, String)> {
    let read = async move {
        let identity = files.resolve(&requested, FileIntent::Read, op).await.ok()?;
        if !agent_file_allowed(&identity.logical_path, &allowed) {
            return None;
        }
        match files.read_text(&identity, op).await.ok()? {
            TextSnapshot::Present { text, .. } => Some((identity.logical_path, text)),
            TextSnapshot::Missing => None,
        }
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        result = read => result,
    }
}
