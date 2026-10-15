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
pub async fn read_agents_markdown(
    files: Arc<dyn FileBackend>,
    workspace: &WorkspaceIdentity,
    roots: &DiscoveryRoots,
    cancel: CancellationToken,
) -> (String, Vec<PathBuf>, Vec<PathBuf>) {
    let source = BackendDiscoverySource::new(files, cancel, startup_owner());
    let mut dirs = Vec::new();
    if let Some(root) = workspace.roots().first() {
        let mut cursor = root.clone();
        loop {
            dirs.push(cursor.clone());
            match cursor.parent() {
                Some(parent) if parent != cursor => cursor = parent.to_path_buf(),
                _ => break,
            }
            if dirs.len() >= 8 {
                break;
            }
        }
        dirs.reverse();
    }
    if let Some(user) = &roots.user_dir {
        dirs.insert(0, user.clone());
    }
    let mut chunks = Vec::new();
    let mut paths = Vec::new();
    for dir in &dirs {
        let path = dir.join(AGENTS_MD_FILENAME);
        match source.read(path.clone()).await {
            Ok(bytes) => {
                if let Ok(text) = String::from_utf8(bytes) {
                    chunks.push(format!("{}\n{text}", path.display()));
                    paths.push(path);
                }
            }
            Err(_) => {}
        }
    }
    (chunks.join("\n\n"), paths, dirs)
}
