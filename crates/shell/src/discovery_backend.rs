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
                validate_discovery_identity(files.as_ref(), &path, &identity)?;
                match files
                    .read_text(&identity, &op)
                    .await
                    .map_err(source_error)?
                {
                    TextSnapshot::Present { text, .. } => Ok(text.into_bytes()),
                    TextSnapshot::Missing => Err(SkillSourceError::not_found()),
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
                validate_discovery_identity(files.as_ref(), &path, &identity)?;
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

/// A remote metadata reply must not redirect a discovery request after its
/// logical path has been selected by the authorized discovery roots.
fn validate_discovery_identity(
    files: &dyn FileBackend,
    requested: &std::path::Path,
    identity: &tools::PathIdentity,
) -> Result<(), SkillSourceError> {
    let authority = files.authority();
    if identity.authority != authority {
        return Err(SkillSourceError::new("discovery authority mismatch"));
    }
    if authority != "native" && authority != "local" {
        let expected = protocol::workspace::normalize_lexically(requested);
        if !expected.is_absolute() || identity.logical_path != expected {
            return Err(SkillSourceError::new("discovery path identity mismatch"));
        }
    }
    Ok(())
}

fn source_error(error: tools::BackendError) -> SkillSourceError {
    if error.kind() == BackendErrorKind::NotFound {
        SkillSourceError::not_found()
    } else if error.kind() == BackendErrorKind::Cancelled {
        SkillSourceError::cancelled()
    } else {
        SkillSourceError::new(error.user_message())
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

/// Find a Git ancestor only through the bound authority and only within
/// roots authorized for this session. An unverified listing stops the walk.
pub async fn workspace_git_root(
    files: Arc<dyn FileBackend>,
    workspace: &WorkspaceIdentity,
    cwd: &std::path::Path,
    cancel: CancellationToken,
) -> Option<PathBuf> {
    let op = BackendOperationContext {
        owner: startup_owner(),
        cancel: cancel.clone(),
        phase: ReadGuardPhase::Preview,
    };
    let find = async move {
        let mut current = protocol::workspace::normalize_lexically(cwd);
        loop {
            if !workspace
                .roots()
                .iter()
                .any(|root| current.starts_with(root))
            {
                return None;
            }
            let identity = files.resolve(&current, FileIntent::Read, &op).await.ok()?;
            validate_discovery_identity(files.as_ref(), &current, &identity).ok()?;
            let entries = files.list_dir(&identity, &op).await.ok()?;
            let expected = current.join(".git");
            if entries
                .iter()
                .any(|entry| protocol::workspace::normalize_lexically(&entry.path) == expected)
            {
                return Some(current);
            }
            current = current.parent()?.to_path_buf();
        }
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        result = find => result,
    }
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
    let mut entries = Vec::new();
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
            entries.push((path.clone(), text));
            paths.push(path);
        }
    }
    let formatted = tools::format_startup_agents_md(
        &roots.cwd,
        roots.home.as_deref(),
        &entries,
        tools::STARTUP_AGENTS_MD_MAX_INLINE_BYTES,
    );
    (formatted, paths, allowed)
}

fn allowed_agent_dirs(workspace: &WorkspaceIdentity, roots: &DiscoveryRoots) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(user) = &roots.user_dir {
        push_unique_dir(&mut dirs, user);
    }
    if let Some(git_root) = &roots.git_root {
        let git_root = protocol::workspace::normalize_lexically(git_root);
        let mut current = protocol::workspace::normalize_lexically(&roots.cwd);
        if current.starts_with(&git_root)
            && workspace
                .roots()
                .iter()
                .any(|root| git_root.starts_with(root))
        {
            let mut chain = Vec::new();
            loop {
                if !workspace
                    .roots()
                    .iter()
                    .any(|root| current.starts_with(root))
                {
                    chain.clear();
                    break;
                }
                chain.push(current.clone());
                if current == git_root {
                    break;
                }
                let Some(parent) = current.parent() else {
                    chain.clear();
                    break;
                };
                current = parent.to_path_buf();
            }
            for dir in chain.iter().rev() {
                push_unique_dir(&mut dirs, dir);
            }
        }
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
        validate_discovery_identity(files.as_ref(), &requested, &identity).ok()?;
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

#[cfg(test)]
mod discovery_error_tests {
    use super::*;
    use async_trait::async_trait;
    use std::path::Path;
    use tools::{
        BackendError, BackendResult, DirectoryEntry, PathIdentity, WritePrecondition, WriteReceipt,
    };

    const CANARY: &str = "SECRET_DISCOVERY_CANARY";

    struct FaultyBackend {
        error: BackendError,
        fail_list: bool,
    }

    #[async_trait]
    impl FileBackend for FaultyBackend {
        fn authority(&self) -> String {
            "remote-discovery-test".into()
        }
        async fn resolve(
            &self,
            path: &Path,
            _: FileIntent,
            _: &BackendOperationContext,
        ) -> BackendResult<PathIdentity> {
            Ok(PathIdentity {
                authority: self.authority(),
                namespace: "remote".into(),
                logical_path: path.to_path_buf(),
                verified: "verified".into(),
            })
        }
        async fn read_text(
            &self,
            _: &PathIdentity,
            _: &BackendOperationContext,
        ) -> BackendResult<TextSnapshot> {
            Err(self.error.clone())
        }
        async fn list_dir(
            &self,
            path: &PathIdentity,
            _: &BackendOperationContext,
        ) -> BackendResult<Vec<DirectoryEntry>> {
            if self.fail_list {
                return Err(self.error.clone());
            }
            Ok(vec![DirectoryEntry {
                path: path.logical_path.join("SKILL.md"),
                kind: DirectoryEntryKind::File,
            }])
        }
        async fn write_text(
            &self,
            _: &PathIdentity,
            _: &str,
            _: WritePrecondition,
            _: &BackendOperationContext,
        ) -> BackendResult<WriteReceipt> {
            Err(BackendError::unsupported("read only"))
        }
        async fn read_binary(
            &self,
            _: &PathIdentity,
            _: &BackendOperationContext,
        ) -> BackendResult<Vec<u8>> {
            Err(BackendError::unsupported("text only"))
        }
    }

    async fn catalog_with_failure(fail_list: bool) -> SkillCatalog {
        let error =
            BackendError::io(format!("credential not found {CANARY}")).with_untrusted_detail();
        let source = BackendDiscoverySource::new(
            Arc::new(FaultyBackend { error, fail_list }),
            CancellationToken::new(),
            startup_owner(),
        );
        let roots = DiscoveryRoots {
            cwd: PathBuf::from("/remote/project"),
            ..Default::default()
        };
        skills::discover_with(&source, &roots, &SkillsConfig::default())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn failed_remote_directory_listing_is_diagnostic_without_secret() {
        let catalog = catalog_with_failure(true).await;
        let diagnostics = format!("{:?}", catalog.diagnostics());
        assert!(
            !catalog.diagnostics().is_empty(),
            "listing failure must not become an empty directory"
        );
        assert!(
            !diagnostics.contains(CANARY),
            "untrusted backend text leaked: {diagnostics}"
        );
    }

    #[tokio::test]
    async fn failed_remote_skill_read_is_diagnostic_without_secret() {
        let catalog = catalog_with_failure(false).await;
        let diagnostics = format!("{:?}", catalog.diagnostics());
        assert!(
            !catalog.diagnostics().is_empty(),
            "read failure must remain visible"
        );
        assert!(
            !diagnostics.contains(CANARY),
            "untrusted backend text leaked: {diagnostics}"
        );
    }

    #[tokio::test]
    async fn confirmed_missing_root_and_cancelled_source_keep_their_meanings() {
        let source = BackendDiscoverySource::new(
            Arc::new(FaultyBackend {
                error: BackendError::not_found("absent"),
                fail_list: true,
            }),
            CancellationToken::new(),
            startup_owner(),
        );
        let roots = DiscoveryRoots {
            cwd: PathBuf::from("/remote/project"),
            ..Default::default()
        };
        let catalog = skills::discover_with(&source, &roots, &SkillsConfig::default())
            .await
            .unwrap();
        assert!(
            catalog.diagnostics().is_empty(),
            "confirmed missing roots are not failures"
        );
        let cancel = CancellationToken::new();
        cancel.cancel();
        let source = BackendDiscoverySource::new(
            Arc::new(FaultyBackend {
                error: BackendError::io("not used"),
                fail_list: true,
            }),
            cancel,
            startup_owner(),
        );
        let list_error = source.list(PathBuf::from("/remote")).await.unwrap_err();
        let read_error = source.read(PathBuf::from("/remote")).await.unwrap_err();
        assert!(list_error.is_cancelled() && !list_error.is_not_found());
        assert!(read_error.is_cancelled() && !read_error.is_not_found());
        assert_eq!(list_error.to_string(), "cancelled");
        assert_eq!(read_error.to_string(), "cancelled");
    }
}
