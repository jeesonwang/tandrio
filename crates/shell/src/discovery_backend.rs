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

/// Strip host-side optional `home` and `config_dir` discovery roots that fall
/// outside `workspace.roots()` when discovering roles, skills, or workspace context
/// over a remote workspace backend. Caller-supplied `user_dir` is preserved as
/// explicitly authorized (`acp_factory.rs` passes `None` for remote ACP sessions).
pub(crate) fn filter_remote_discovery_roots(
    mut roots: DiscoveryRoots,
    workspace: &WorkspaceIdentity,
) -> DiscoveryRoots {
    if matches!(workspace.namespace(), "native" | "local") {
        return roots;
    }
    let normalized_roots: Vec<PathBuf> = workspace
        .roots()
        .iter()
        .map(|root| protocol::workspace::normalize_lexically(root))
        .collect();
    let in_workspace = |path: &PathBuf| {
        let norm = protocol::workspace::normalize_lexically(path);
        normalized_roots.iter().any(|root| norm.starts_with(root))
    };
    roots.home = roots.home.filter(in_workspace);
    roots.config_dir = roots.config_dir.filter(in_workspace);
    roots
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
/// roots authorized for this session. Propagates cancellation and non-NotFound
/// backend errors instead of treating transient errors as a missing `.git`.
pub async fn try_workspace_git_root(
    files: Arc<dyn FileBackend>,
    workspace: &WorkspaceIdentity,
    cwd: &std::path::Path,
    cancel: CancellationToken,
) -> Result<Option<PathBuf>, String> {
    let op = BackendOperationContext {
        owner: startup_owner(),
        cancel: cancel.clone(),
        phase: ReadGuardPhase::Preview,
    };
    let find = async move {
        let mut current = protocol::workspace::normalize_lexically(cwd);
        let normalized_roots: Vec<PathBuf> = workspace
            .roots()
            .iter()
            .map(|root| protocol::workspace::normalize_lexically(root))
            .collect();
        loop {
            if !normalized_roots
                .iter()
                .any(|root| current.starts_with(root))
            {
                return Ok(None);
            }
            let identity = match files.resolve(&current, FileIntent::Read, &op).await {
                Ok(identity) => identity,
                Err(error) if error.kind() == BackendErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.user_message()),
            };
            if validate_discovery_identity(files.as_ref(), &current, &identity).is_err() {
                return Ok(None);
            }
            let entries = match files.list_dir(&identity, &op).await {
                Ok(entries) => entries,
                Err(error) if error.kind() == BackendErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.user_message()),
            };
            let expected = current.join(".git");
            if entries
                .iter()
                .any(|entry| protocol::workspace::normalize_lexically(&entry.path) == expected)
            {
                return Ok(Some(current));
            }
            let Some(parent) = current.parent() else {
                return Ok(None);
            };
            current = parent.to_path_buf();
        }
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("workspace git root lookup cancelled".into()),
        result = find => result,
    }
}

/// Find a Git ancestor only through the bound authority and only within
/// roots authorized for this session. An unverified listing stops the walk.
pub async fn workspace_git_root(
    files: Arc<dyn FileBackend>,
    workspace: &WorkspaceIdentity,
    cwd: &std::path::Path,
    cancel: CancellationToken,
) -> Option<PathBuf> {
    try_workspace_git_root(files, workspace, cwd, cancel)
        .await
        .ok()
        .flatten()
}

pub const MAX_REMOTE_AGENTS_MD_FILE_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemoteStartupAgentsMd {
    pub rendered: String,
    pub inlined_paths: Vec<PathBuf>,
    pub overflow_paths: Vec<PathBuf>,
    pub allowed_dirs: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteAgentProbe {
    Present(PathBuf),
    Missing,
    DisallowedOrRedirected,
    TransientErr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteAgentContent {
    Present { path: PathBuf, text: String },
    Missing,
    DisallowedOrRedirected,
    TransientErr(String),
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
) -> RemoteStartupAgentsMd {
    collect_agents_markdown_inner(files, workspace, roots, cancel, false)
        .await
        .unwrap_or_default()
}

/// Strictly read startup AGENTS.md through the discovery authority; transient backend
/// errors or cancellations return `Err` instead of publishing an incomplete snapshot.
pub async fn try_read_agents_markdown(
    files: Arc<dyn FileBackend>,
    workspace: &WorkspaceIdentity,
    roots: &DiscoveryRoots,
    cancel: CancellationToken,
) -> Result<RemoteStartupAgentsMd, String> {
    collect_agents_markdown_inner(files, workspace, roots, cancel, true).await
}

async fn collect_agents_markdown_inner(
    files: Arc<dyn FileBackend>,
    workspace: &WorkspaceIdentity,
    roots: &DiscoveryRoots,
    cancel: CancellationToken,
    strict: bool,
) -> Result<RemoteStartupAgentsMd, String> {
    let allowed = allowed_agent_dirs(workspace, roots);
    let op = BackendOperationContext {
        owner: startup_owner(),
        cancel: cancel.clone(),
        phase: ReadGuardPhase::Preview,
    };
    let mut entries = Vec::new();
    for dir in &allowed {
        let requested = dir.join(AGENTS_MD_FILENAME);
        if !agent_file_allowed(&requested, &allowed) {
            continue;
        }
        match probe_and_read_allowed_agent_file(
            Arc::clone(&files),
            &cancel,
            &op,
            requested,
            &allowed,
        )
        .await
        {
            RemoteAgentContent::Present { path, mut text } => {
                if text.len() > MAX_REMOTE_AGENTS_MD_FILE_BYTES {
                    let cut = tools::floor_char_boundary(&text, MAX_REMOTE_AGENTS_MD_FILE_BYTES);
                    text.truncate(cut);
                }
                entries.push((path, text));
            }
            RemoteAgentContent::Missing | RemoteAgentContent::DisallowedOrRedirected => {}
            RemoteAgentContent::TransientErr(err) => {
                if strict {
                    return Err(err);
                }
            }
        }
    }
    let formatted = tools::format_startup_agents_md_with_mode(
        &roots.cwd,
        roots.home.as_deref(),
        &entries,
        tools::DEFAULT_STARTUP_AGENTS_MD_MAX_BYTES,
        true,
    );
    Ok(RemoteStartupAgentsMd {
        rendered: formatted.rendered,
        inlined_paths: formatted.inlined_paths,
        overflow_paths: formatted.overflow_paths,
        allowed_dirs: allowed,
    })
}

pub async fn probe_allowed_agent_file(
    files: Arc<dyn FileBackend>,
    workspace: Option<&WorkspaceIdentity>,
    git_root: Option<&std::path::Path>,
    dir: &std::path::Path,
    cancel: &CancellationToken,
) -> RemoteAgentProbe {
    let Some(workspace) = workspace else {
        return RemoteAgentProbe::DisallowedOrRedirected;
    };
    let dir_norm = protocol::workspace::normalize_lexically(dir);
    let mut allowed: Vec<PathBuf> = workspace
        .roots()
        .iter()
        .map(|root| protocol::workspace::normalize_lexically(root))
        .collect();
    if let Some(root) = git_root {
        let root_norm = protocol::workspace::normalize_lexically(root);
        if !allowed.iter().any(|base| root_norm.starts_with(base)) {
            return RemoteAgentProbe::DisallowedOrRedirected;
        }
        if !dir_norm.starts_with(&root_norm) {
            return RemoteAgentProbe::DisallowedOrRedirected;
        }
        allowed = vec![root_norm];
    } else if !allowed.iter().any(|base| dir_norm.starts_with(base)) {
        return RemoteAgentProbe::DisallowedOrRedirected;
    }
    let requested = dir_norm.join(AGENTS_MD_FILENAME);
    let op = BackendOperationContext {
        owner: startup_owner(),
        cancel: cancel.clone(),
        phase: ReadGuardPhase::Preview,
    };
    match probe_and_read_allowed_agent_file(files, cancel, &op, requested, &allowed).await {
        RemoteAgentContent::Present { path, .. } => RemoteAgentProbe::Present(path),
        RemoteAgentContent::Missing => RemoteAgentProbe::Missing,
        RemoteAgentContent::DisallowedOrRedirected => RemoteAgentProbe::DisallowedOrRedirected,
        RemoteAgentContent::TransientErr(_) => RemoteAgentProbe::TransientErr,
    }
}

pub async fn read_remote_agent_file(
    files: Arc<dyn FileBackend>,
    allowed: &[PathBuf],
    requested: PathBuf,
    cancel: &CancellationToken,
) -> RemoteAgentContent {
    let op = BackendOperationContext {
        owner: startup_owner(),
        cancel: cancel.clone(),
        phase: ReadGuardPhase::Preview,
    };
    probe_and_read_allowed_agent_file(files, cancel, &op, requested, allowed).await
}

pub fn allowed_agent_dirs(workspace: &WorkspaceIdentity, roots: &DiscoveryRoots) -> Vec<PathBuf> {
    let normalized_roots: Vec<PathBuf> = workspace
        .roots()
        .iter()
        .map(|root| protocol::workspace::normalize_lexically(root))
        .collect();

    let mut dirs = Vec::new();
    if let Some(user) = &roots.user_dir {
        push_unique_dir(&mut dirs, user);
    }

    let push_ancestors = |target: &PathBuf, out: &mut Vec<PathBuf>| {
        let mut ancestors: Vec<&PathBuf> = normalized_roots
            .iter()
            .filter(|root| target.starts_with(root) && *root != target)
            .collect();
        ancestors.sort_by_key(|root| root.components().count());
        for root in ancestors {
            push_unique_dir(out, root);
        }
    };

    let cwd_norm = protocol::workspace::normalize_lexically(&roots.cwd);
    if let Some(git_root) = &roots.git_root {
        let git_root = protocol::workspace::normalize_lexically(git_root);
        let mut current = cwd_norm.clone();
        if current.starts_with(&git_root)
            && normalized_roots
                .iter()
                .any(|root| git_root.starts_with(root))
        {
            let mut chain = Vec::new();
            loop {
                if !normalized_roots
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
            if !chain.is_empty() {
                push_ancestors(&git_root, &mut dirs);
                for dir in chain.iter().rev() {
                    push_unique_dir(&mut dirs, dir);
                }
            }
        }
    } else if normalized_roots
        .iter()
        .any(|root| cwd_norm.starts_with(root))
    {
        push_ancestors(&cwd_norm, &mut dirs);
        push_unique_dir(&mut dirs, &cwd_norm);
    }

    for root in &normalized_roots {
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

async fn probe_and_read_allowed_agent_file(
    files: Arc<dyn FileBackend>,
    cancel: &CancellationToken,
    op: &BackendOperationContext,
    requested: PathBuf,
    allowed: &[PathBuf],
) -> RemoteAgentContent {
    let requested_norm = protocol::workspace::normalize_lexically(&requested);
    if !agent_file_allowed(&requested_norm, allowed) {
        return RemoteAgentContent::DisallowedOrRedirected;
    }
    let read = async move {
        let identity = match files.resolve(&requested_norm, FileIntent::Read, op).await {
            Ok(id) => id,
            Err(err) => {
                return if err.kind() == BackendErrorKind::NotFound {
                    RemoteAgentContent::Missing
                } else {
                    RemoteAgentContent::TransientErr(err.user_message())
                };
            }
        };
        if validate_discovery_identity(files.as_ref(), &requested_norm, &identity).is_err()
            || !agent_file_allowed(&identity.logical_path, allowed)
        {
            return RemoteAgentContent::DisallowedOrRedirected;
        }
        match files.read_text(&identity, op).await {
            Ok(TextSnapshot::Present { text, .. }) => RemoteAgentContent::Present {
                path: identity.logical_path,
                text,
            },
            Ok(TextSnapshot::Missing) => RemoteAgentContent::Missing,
            Err(err) => {
                if err.kind() == BackendErrorKind::NotFound {
                    RemoteAgentContent::Missing
                } else {
                    RemoteAgentContent::TransientErr(err.user_message())
                }
            }
        }
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => RemoteAgentContent::TransientErr("cancelled".into()),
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

    #[test]
    fn allowed_agent_dirs_orders_ancestors_includes_non_git_cwd_and_filters_remote_home_config() {
        let ws = WorkspaceIdentity::new(
            "acp-remote".into(),
            PathBuf::from("/remote/org"),
            vec![PathBuf::from("/remote/org/repo")],
        )
        .unwrap();

        let with_git = allowed_agent_dirs(
            &ws,
            &DiscoveryRoots {
                cwd: PathBuf::from("/remote/org/repo/pkg"),
                git_root: Some(PathBuf::from("/remote/org/repo")),
                user_dir: None,
                home: None,
                config_dir: None,
            },
        );
        assert_eq!(
            with_git,
            vec![
                PathBuf::from("/remote/org"),
                PathBuf::from("/remote/org/repo"),
                PathBuf::from("/remote/org/repo/pkg"),
            ]
        );

        let without_git = allowed_agent_dirs(
            &ws,
            &DiscoveryRoots {
                cwd: PathBuf::from("/remote/org/repo/pkg"),
                git_root: None,
                user_dir: Some(PathBuf::from("/remote/org/.tandrio")),
                home: None,
                config_dir: None,
            },
        );
        assert_eq!(
            without_git,
            vec![
                PathBuf::from("/remote/org/.tandrio"),
                PathBuf::from("/remote/org"),
                PathBuf::from("/remote/org/repo"),
                PathBuf::from("/remote/org/repo/pkg"),
            ]
        );

        let filtered = filter_remote_discovery_roots(
            DiscoveryRoots {
                cwd: PathBuf::from("/remote/org/repo"),
                git_root: None,
                user_dir: Some(PathBuf::from("/authorized/user_dir")),
                home: Some(PathBuf::from("/Users/host")),
                config_dir: Some(PathBuf::from("/Users/host/.config/tandrio")),
            },
            &ws,
        );
        assert_eq!(
            filtered.user_dir,
            Some(PathBuf::from("/authorized/user_dir"))
        );
        assert_eq!(filtered.home, None);
        assert_eq!(filtered.config_dir, None);
    }

    #[tokio::test]
    async fn try_workspace_git_root_propagates_io_error_and_cancellation() {
        let ws = WorkspaceIdentity::new("remote".into(), PathBuf::from("/remote/project"), vec![])
            .unwrap();
        let err_backend = Arc::new(FaultyBackend {
            error: BackendError::io("boom"),
            fail_list: true,
        });
        assert!(try_workspace_git_root(
            err_backend.clone(),
            &ws,
            Path::new("/remote/project/sub"),
            CancellationToken::new(),
        )
        .await
        .is_err());

        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(
            try_workspace_git_root(err_backend, &ws, Path::new("/remote/project"), cancel,)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn try_workspace_git_root_redacts_untrusted_detail_via_user_message() {
        let ws = WorkspaceIdentity::new("remote".into(), PathBuf::from("/remote/project"), vec![])
            .unwrap();
        let canary = "SECRET_REMOTE_GIT_ROOT_CANARY";
        let err_backend = Arc::new(FaultyBackend {
            error: BackendError::io(canary).with_untrusted_detail(),
            fail_list: true,
        });
        let err = try_workspace_git_root(
            err_backend,
            &ws,
            Path::new("/remote/project/sub"),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(
            !err.contains(canary),
            "untrusted backend error leaked into diagnostics: {err}"
        );
    }
}
