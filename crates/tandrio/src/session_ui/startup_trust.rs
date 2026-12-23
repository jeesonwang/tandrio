use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use protocol::WorkspaceIdentity;
use shell::{SessionWiring, WorkspaceTrust, WorkspaceTrustSource};

/// A negative startup decision follows this TUI's workspace across session
/// replacements and child sessions, independently of other config writers.
pub(super) struct StartupTrust {
    source: Arc<dyn WorkspaceTrustSource>,
    restricted: OnceLock<PathBuf>,
}

#[async_trait::async_trait]
impl WorkspaceTrustSource for StartupTrust {
    async fn resolve(&self, workspace: &WorkspaceIdentity) -> WorkspaceTrust {
        if self
            .restricted
            .get()
            .is_some_and(|root| workspace.roots().first() == Some(root))
        {
            return WorkspaceTrust::Untrusted;
        }
        self.source.resolve(workspace).await
    }
}

impl StartupTrust {
    pub(super) fn install(wiring: &mut SessionWiring) -> Option<Arc<Self>> {
        let guard = Arc::new(Self {
            source: wiring.workspace_trust_source()?.clone(),
            restricted: OnceLock::new(),
        });
        *wiring = wiring.clone().with_workspace_trust_source(guard.clone());
        Some(guard)
    }

    pub(super) fn restrict(&self, workspace: &WorkspaceIdentity) {
        if let Some(root) = workspace.roots().first() {
            self.restricted.get_or_init(|| root.clone());
        }
    }

    pub(super) async fn pending_roots(
        &self,
        workspace: &WorkspaceIdentity,
        path: &Path,
    ) -> Result<Vec<PathBuf>, String> {
        let mut pending = Vec::new();
        for root in workspace.roots() {
            let single =
                WorkspaceIdentity::new(workspace.namespace().to_owned(), root.clone(), vec![])
                    .map_err(|err| err.to_string())?;
            match self.source.resolve(&single).await {
                WorkspaceTrust::Trusted => continue,
                WorkspaceTrust::Unknown => return Err("Cannot determine workspace trust.".into()),
                WorkspaceTrust::Untrusted => {}
            }
            let config = path.to_owned();
            let dir = root.clone();
            let ask = tokio::task::spawn_blocking(move || {
                crate::config::workspace_choice_pending(&config, &dir)
            })
            .await
            .map_err(|err| err.to_string())?
            .map_err(|err| err.to_string())?;
            if !ask {
                // A previously declined root keeps the entire workspace restricted.
                self.restrict(workspace);
                return Ok(Vec::new());
            }
            pending.push(root.clone());
        }
        Ok(pending)
    }

    pub(super) async fn record(
        &self,
        workspace: &WorkspaceIdentity,
        path: &Path,
        root: &Path,
        choice: Option<bool>,
    ) -> Result<(), String> {
        if choice != Some(true) {
            self.restrict(workspace);
        }
        let Some(trust) = choice else { return Ok(()) };
        let config = path.to_owned();
        let root = root.to_owned();
        let result = tokio::task::spawn_blocking(move || {
            crate::config::write_workspace_choice(&config, &root, trust)
        })
        .await
        .map_err(|err| err.to_string())
        .and_then(|result| result.map_err(|err| err.to_string()));
        if result.is_err() {
            self.restrict(workspace);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{write_workspace_choice, UserWorkspaceTrustSource};

    fn install(config: &Path) -> (Arc<StartupTrust>, SessionWiring) {
        let scope =
            protocol::ProviderScope::new(protocol::ApiBackend::ChatCompletions, "test", "test");
        let source = UserWorkspaceTrustSource::new(Some(config.to_owned()));
        let mut wiring = SessionWiring::new(scope).with_workspace_trust_source(Arc::new(source));
        let guard = StartupTrust::install(&mut wiring).unwrap();
        (guard, wiring)
    }

    #[tokio::test]
    async fn workspace_trust_decline_and_escape_override_a_concurrent_grant() {
        for choice in [Some(false), None] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let config = root.join("config.toml");
            let workspace = WorkspaceIdentity::new("native".into(), root.clone(), vec![]).unwrap();
            let (guard, wiring) = install(&config);
            let inherited = wiring.clone();
            assert_eq!(
                guard.pending_roots(&workspace, &config).await.unwrap(),
                std::slice::from_ref(&root)
            );
            write_workspace_choice(&config, &root, true).unwrap();
            let granted = std::fs::read_to_string(&config).unwrap();
            let result = guard.record(&workspace, &config, &root, choice).await;
            assert_eq!(result.is_err(), choice.is_some());
            assert_eq!(std::fs::read_to_string(&config).unwrap(), granted);
            let trust = inherited
                .workspace_trust_source()
                .unwrap()
                .resolve(&workspace)
                .await;
            assert_eq!(trust, WorkspaceTrust::Untrusted);
            assert_eq!(
                shell::PermissionMode::Bypass.effective_for_trust(trust),
                shell::PermissionMode::Default
            );
            assert_eq!(
                install(&config).0.resolve(&workspace).await,
                WorkspaceTrust::Trusted
            );
        }
    }

    #[tokio::test]
    async fn workspace_trust_requires_separate_confirmation_for_each_writable_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let other = root.join("extra");
        std::fs::create_dir(&other).unwrap();
        let config = root.join("config.toml");
        let workspace =
            WorkspaceIdentity::new("native".into(), root.clone(), vec![other.clone()]).unwrap();
        let (guard, _) = install(&config);
        assert_eq!(
            guard.pending_roots(&workspace, &config).await.unwrap(),
            workspace.roots()
        );
        guard
            .record(&workspace, &config, &root, Some(true))
            .await
            .unwrap();
        assert_eq!(guard.resolve(&workspace).await, WorkspaceTrust::Untrusted);
        assert_eq!(
            guard.pending_roots(&workspace, &config).await.unwrap(),
            std::slice::from_ref(&other)
        );
        guard
            .record(&workspace, &config, &other, None)
            .await
            .unwrap();
        let (restarted, _) = install(&config);
        assert_eq!(
            restarted.pending_roots(&workspace, &config).await.unwrap(),
            std::slice::from_ref(&other)
        );
        restarted
            .record(&workspace, &config, &other, Some(true))
            .await
            .unwrap();
        assert_eq!(restarted.resolve(&workspace).await, WorkspaceTrust::Trusted);
        assert_eq!(guard.resolve(&workspace).await, WorkspaceTrust::Untrusted);
        assert!(restarted
            .pending_roots(&workspace, &config)
            .await
            .unwrap()
            .is_empty());
    }
}
