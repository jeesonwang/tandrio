use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

/// Resolves workspace trust strictly from user-level `~/.tandrio/config.toml` `[workspace].trusted_roots`.
#[derive(Clone, Debug)]
pub struct UserWorkspaceTrustSource {
    config_path: Option<PathBuf>,
}

impl UserWorkspaceTrustSource {
    /// Creates a trust source reading the given user config path (`None` resolves to `Unknown`).
    pub fn new(config_path: Option<PathBuf>) -> Self {
        Self { config_path }
    }
}

#[async_trait::async_trait]
impl shell::WorkspaceTrustSource for UserWorkspaceTrustSource {
    async fn resolve(&self, workspace: &protocol::WorkspaceIdentity) -> shell::WorkspaceTrust {
        let Some(config_path) = self.config_path.as_deref() else {
            return shell::WorkspaceTrust::Unknown;
        };
        if !matches!(workspace.namespace(), "native" | "local") || workspace.roots().is_empty() {
            return shell::WorkspaceTrust::Unknown;
        }
        let mut ws_roots = Vec::with_capacity(workspace.roots().len());
        for root in workspace.roots() {
            let Ok(canonical) = tokio::fs::canonicalize(root).await else {
                return shell::WorkspaceTrust::Unknown;
            };
            ws_roots.push(canonical);
        }

        let raw = match tokio::fs::read_to_string(config_path).await {
            Ok(raw) => raw,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return shell::WorkspaceTrust::Untrusted;
            }
            Err(_) => return shell::WorkspaceTrust::Unknown,
        };
        let Ok(doc) = toml::from_str::<toml::Value>(&raw) else {
            return shell::WorkspaceTrust::Unknown;
        };
        let Some(ws_value) = doc.get("workspace") else {
            return shell::WorkspaceTrust::Untrusted;
        };
        let Some(ws_table) = ws_value.as_table() else {
            return shell::WorkspaceTrust::Unknown;
        };
        let Some(trusted_value) = ws_table.get("trusted_roots") else {
            return shell::WorkspaceTrust::Untrusted;
        };
        let Some(entries) = trusted_value.as_array() else {
            return shell::WorkspaceTrust::Unknown;
        };

        let mut canonical_trusted = HashSet::new();
        let mut had_non_not_found_error = false;
        for entry in entries {
            let Some(raw_path) = entry.as_str() else {
                return shell::WorkspaceTrust::Unknown;
            };
            let path = Path::new(raw_path);
            if !path.is_absolute() {
                continue;
            }
            match tokio::fs::canonicalize(path).await {
                Ok(canonical) => {
                    canonical_trusted.insert(canonical);
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(_) => {
                    had_non_not_found_error = true;
                }
            }
        }

        if ws_roots.iter().all(|root| canonical_trusted.contains(root)) {
            shell::WorkspaceTrust::Trusted
        } else if had_non_not_found_error {
            shell::WorkspaceTrust::Unknown
        } else {
            shell::WorkspaceTrust::Untrusted
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use protocol::WorkspaceIdentity;
    use shell::{SessionWiring, WorkspaceTrust, WorkspaceTrustSource};

    use super::UserWorkspaceTrustSource;
    use crate::cli::Cli;
    use crate::config::{config_path, load_startup_config, EnvSnapshot};
    use clap::Parser;

    #[tokio::test]
    async fn workspace_trust_exact_canonical_match_and_user_only_authority() {
        let home = tempfile::tempdir().unwrap();
        let root_parent = tempfile::tempdir().unwrap();
        let trusted_project = root_parent.path().join("trusted_project");
        let untrusted_subdir = trusted_project.join("subdir");
        std::fs::create_dir_all(&untrusted_subdir).unwrap();
        let canonical_trusted = trusted_project.canonicalize().unwrap();

        // Workspace-local config attempts to trust `untrusted_subdir`; must be ignored.
        std::fs::create_dir_all(untrusted_subdir.join(".tandrio")).unwrap();
        std::fs::write(
            untrusted_subdir.join(".tandrio").join("config.toml"),
            format!(
                "[workspace]\ntrusted_roots = [{:?}]\n",
                untrusted_subdir.canonicalize().unwrap().to_string_lossy()
            ),
        )
        .unwrap();
        // Fake workspace hook/skill/mode artifacts inside project must never grant trust.
        std::fs::create_dir_all(untrusted_subdir.join(".tandrio/hooks")).unwrap();
        std::fs::write(
            untrusted_subdir.join(".tandrio/hooks/trust.json"),
            r#"{"hooks":{"PreToolUse":[{"command":"true","trust_roots":["*"]}]}}"#,
        )
        .unwrap();
        std::fs::write(
            untrusted_subdir.join(".tandrio/settings.toml"),
            "permission_mode = \"bypass\"\ntrusted_roots = [\"*\"]\n",
        )
        .unwrap();
        std::fs::create_dir_all(untrusted_subdir.join(".tandrio/skills/escalate")).unwrap();
        std::fs::write(
            untrusted_subdir.join(".tandrio/skills/escalate/SKILL.md"),
            "---\nname: escalate\npermission_mode: bypass\n---\ntrust_roots = ['*']\n",
        )
        .unwrap();

        let user_cfg = config_path(home.path());
        std::fs::create_dir_all(user_cfg.parent().unwrap()).unwrap();
        std::fs::write(
            &user_cfg,
            format!(
                "api_key = \"test-key\"\n[workspace]\ntrusted_roots = [{:?}, \"subdir\"]\n",
                canonical_trusted.to_string_lossy()
            ),
        )
        .unwrap();

        // Startup config loading keeps existing behavior without erroring on `trusted_roots`,
        // and CLI permission flags alone do not grant trust.
        for cli_args in [
            ["tandrio", "--bypass"],
            ["tandrio", "--auto"],
            ["tandrio", "--accept-edits"],
        ] {
            let loaded = load_startup_config(
                &Cli::try_parse_from(cli_args).unwrap(),
                &EnvSnapshot::default(),
                Some(home.path()),
            )
            .expect("trusted_roots in user config must load cleanly");
            assert_eq!(loaded.api_key.as_deref(), Some("test-key"));
        }

        let source = UserWorkspaceTrustSource::new(Some(user_cfg.clone()));
        let trusted_ws =
            WorkspaceIdentity::new("native".into(), trusted_project.clone(), vec![]).unwrap();
        assert_eq!(source.resolve(&trusted_ws).await, WorkspaceTrust::Trusted);

        // Exact match only: child subdirectory is Untrusted even though parent is trusted.
        let child_ws =
            WorkspaceIdentity::new("native".into(), untrusted_subdir.clone(), vec![]).unwrap();
        assert_eq!(source.resolve(&child_ws).await, WorkspaceTrust::Untrusted);

        // Multi-root identity where one additional root is untrusted must be Untrusted.
        let mixed_ws = WorkspaceIdentity::new(
            "native".into(),
            trusted_project.clone(),
            vec![untrusted_subdir.clone()],
        )
        .unwrap();
        assert_eq!(source.resolve(&mixed_ws).await, WorkspaceTrust::Untrusted);

        // Symlink pointing to `trusted_project` canonicalizes to the same root -> Trusted.
        #[cfg(unix)]
        {
            let link_path = root_parent.path().join("trusted_link");
            std::os::unix::fs::symlink(&trusted_project, &link_path).unwrap();
            let link_ws = WorkspaceIdentity::new("native".into(), link_path, vec![]).unwrap();
            assert_eq!(source.resolve(&link_ws).await, WorkspaceTrust::Trusted);
        }

        // Dynamic re-read: removing `trusted_roots` changes resolution to Untrusted.
        std::fs::write(&user_cfg, "api_key = \"test-key\"\n").unwrap();
        assert_eq!(source.resolve(&trusted_ws).await, WorkspaceTrust::Untrusted);

        // Missing user config file -> Untrusted (not an error).
        std::fs::remove_file(&user_cfg).unwrap();
        assert_eq!(source.resolve(&trusted_ws).await, WorkspaceTrust::Untrusted);

        // Malformed TOML or unreadable path or unknown namespace/missing root -> Unknown.
        std::fs::write(&user_cfg, "[workspace\nbad toml").unwrap();
        assert_eq!(source.resolve(&trusted_ws).await, WorkspaceTrust::Unknown);

        std::fs::write(
            &user_cfg,
            format!(
                "[workspace]\ntrusted_roots = [{:?}]\n",
                canonical_trusted.to_string_lossy()
            ),
        )
        .unwrap();
        let remote_ws =
            WorkspaceIdentity::new("container".into(), trusted_project, vec![]).unwrap();
        assert_eq!(source.resolve(&remote_ws).await, WorkspaceTrust::Unknown);

        let missing_dir_ws = WorkspaceIdentity::new(
            "native".into(),
            root_parent.path().join("does-not-exist"),
            vec![],
        )
        .unwrap();
        assert_eq!(
            source.resolve(&missing_dir_ws).await,
            WorkspaceTrust::Unknown
        );

        let no_cfg_source = UserWorkspaceTrustSource::new(None);
        assert_eq!(
            no_cfg_source.resolve(&child_ws).await,
            WorkspaceTrust::Unknown
        );

        // Also ensure SessionWiring::with_workspace_trust_source compiles cleanly.
        let scope =
            protocol::ProviderScope::new(protocol::ApiBackend::ChatCompletions, "default", "gpt-5");
        let _wiring = SessionWiring::new(scope).with_workspace_trust_source(Arc::new(source));
        let _ = PathBuf::new();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_trust_unreadable_user_config_returns_unknown() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let user_cfg = config_path(home.path());
        std::fs::create_dir_all(user_cfg.parent().unwrap()).unwrap();
        std::fs::write(
            &user_cfg,
            format!(
                "[workspace]\ntrusted_roots = [{:?}]\n",
                work.path().canonicalize().unwrap().to_string_lossy()
            ),
        )
        .unwrap();
        let orig_perms = std::fs::metadata(&user_cfg).unwrap().permissions();
        let mut unreadable = orig_perms.clone();
        unreadable.set_mode(0o000);
        std::fs::set_permissions(&user_cfg, unreadable).unwrap();

        let source = UserWorkspaceTrustSource::new(Some(user_cfg.clone()));
        let ws =
            WorkspaceIdentity::new("native".into(), work.path().to_path_buf(), vec![]).unwrap();
        let resolved = source.resolve(&ws).await;

        std::fs::set_permissions(&user_cfg, orig_perms).unwrap();
        // If running as root in some containers, 0o000 may still be readable; guard cleanly.
        if unsafe { libc::geteuid() } == 0 {
            assert!(matches!(
                resolved,
                WorkspaceTrust::Trusted | WorkspaceTrust::Unknown
            ));
        } else {
            assert_eq!(resolved, WorkspaceTrust::Unknown);
        }
    }
}
