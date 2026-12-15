use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

/// Resolves workspace trust strictly from user-level `~/.tandrio/config.toml` `[workspace].trusted_roots`.
#[derive(Clone, Debug)]
pub struct UserWorkspaceTrustSource {
    config_path: Option<PathBuf>,
    worktrees_root: Option<PathBuf>,
}

impl UserWorkspaceTrustSource {
    /// Creates a trust source reading the given user config path (`None` resolves to `Unknown`).
    pub fn new(config_path: Option<PathBuf>) -> Self {
        let worktrees_root = config_path
            .as_deref()
            .and_then(Path::parent)
            .map(|dir| dir.join("worktrees"));
        Self {
            config_path,
            worktrees_root,
        }
    }

    /// Overrides the managed worktrees root used to inherit trust from source repositories.
    #[cfg(test)]
    pub fn with_worktrees_root(mut self, worktrees_root: PathBuf) -> Self {
        self.worktrees_root = Some(worktrees_root);
        self
    }

    fn root_is_trusted(&self, root: &Path, canonical_trusted: &HashSet<PathBuf>) -> bool {
        if canonical_trusted.contains(root) {
            return true;
        }
        let Some(worktrees_root) = self.worktrees_root.as_deref() else {
            return false;
        };
        crate::worktree::resolve_managed_worktree_origin(worktrees_root, root)
            .is_some_and(|origin| canonical_trusted.contains(&origin))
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

        if ws_roots
            .iter()
            .all(|root| self.root_is_trusted(root, &canonical_trusted))
        {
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

    #[tokio::test]
    async fn managed_worktree_inherits_source_repo_trust_without_trusting_subdirs_or_forged_links()
    {
        use std::path::Path;
        use std::process::Command;

        fn git(dir: &Path, args: &[&str]) {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let trusted_repo = temp.path().join("trusted-repo");
        let untrusted_repo = temp.path().join("untrusted-repo");
        let sub = trusted_repo.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&untrusted_repo).unwrap();

        for repo in [&trusted_repo, &untrusted_repo] {
            git(repo, &["init"]);
            git(repo, &["config", "user.name", "Test User"]);
            git(repo, &["config", "user.email", "test@example.com"]);
        }
        std::fs::write(sub.join("lib.rs"), "pub fn x() {}\n").unwrap();
        std::fs::write(untrusted_repo.join("a.txt"), "hi\n").unwrap();
        for repo in [&trusted_repo, &untrusted_repo] {
            git(repo, &["add", "."]);
            git(repo, &["commit", "-m", "init"]);
        }

        let user_cfg = config_path(&home);
        std::fs::create_dir_all(user_cfg.parent().unwrap()).unwrap();
        let canon_trusted = trusted_repo.canonicalize().unwrap();
        std::fs::write(
            &user_cfg,
            format!(
                "[workspace]\ntrusted_roots = [{:?}]\n",
                canon_trusted.to_string_lossy()
            ),
        )
        .unwrap();

        let worktrees_root = user_cfg.parent().unwrap().join("worktrees");
        let wt_trusted = crate::worktree::create_detached_worktree(&worktrees_root, &sub)
            .expect("create trusted worktree");
        let wt_untrusted =
            crate::worktree::create_detached_worktree(&worktrees_root, &untrusted_repo)
                .expect("create untrusted worktree");

        let source = UserWorkspaceTrustSource::new(Some(user_cfg.clone()))
            .with_worktrees_root(worktrees_root.clone());

        // Worktree root resolves back to trusted_repo root -> Trusted.
        let wt_root_ws =
            WorkspaceIdentity::new("native".into(), wt_trusted.root.clone(), vec![]).unwrap();
        assert_eq!(source.resolve(&wt_root_ws).await, WorkspaceTrust::Trusted);

        // Worktree subdir resolves back to trusted_repo/sub (NOT in trusted_roots) -> Untrusted.
        let wt_sub_ws =
            WorkspaceIdentity::new("native".into(), wt_trusted.cwd.clone(), vec![]).unwrap();
        assert_eq!(source.resolve(&wt_sub_ws).await, WorkspaceTrust::Untrusted);

        // Worktree from untrusted repo -> Untrusted.
        let wt_untrusted_ws =
            WorkspaceIdentity::new("native".into(), wt_untrusted.root.clone(), vec![]).unwrap();
        assert_eq!(
            source.resolve(&wt_untrusted_ws).await,
            WorkspaceTrust::Untrusted
        );

        // Forged .git pointer inside managed worktrees dir -> Untrusted.
        let forged = worktrees_root.join("deadbeef").join("trusted-repo");
        std::fs::create_dir_all(&forged).unwrap();
        let real_wt_admin = canon_trusted
            .join(".git")
            .join("worktrees")
            .read_dir()
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        std::fs::write(
            forged.join(".git"),
            format!("gitdir: {}\n", real_wt_admin.display()),
        )
        .unwrap();
        let forged_ws = WorkspaceIdentity::new("native".into(), forged, vec![]).unwrap();
        assert_eq!(source.resolve(&forged_ws).await, WorkspaceTrust::Untrusted);

        crate::worktree::remove_worktree(&wt_trusted.source_root, &wt_trusted.root).unwrap();
        crate::worktree::remove_worktree(&wt_untrusted.source_root, &wt_untrusted.root).unwrap();
    }
}

#[cfg(test)]
mod startup_tests {
    use super::UserWorkspaceTrustSource;
    use crate::config::{workspace_choice_pending, write_workspace_choice};
    use protocol::WorkspaceIdentity;
    use shell::{WorkspaceTrust, WorkspaceTrustSource};

    #[cfg(unix)]
    #[test]
    fn workspace_trust_keeps_private_modes_and_symlink_targets() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let target = root.join("settings.toml");
        let alias = root.join("config.toml");
        let mode = || std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        write_workspace_choice(&target, &root, true).unwrap();
        assert_eq!(mode(), 0o600);
        std::fs::write(&target, "headers = { token = 'private' }").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o400)).unwrap();
        symlink("settings.toml", &alias).unwrap();
        write_workspace_choice(&alias, &root, false).unwrap();
        assert!(alias.is_symlink());
        assert_eq!(mode(), 0o400);
        assert!(!workspace_choice_pending(&target, &root).unwrap());
        assert!(root.join(".settings.toml.lock").exists());
        assert!(!root.join(".config.toml.lock").exists());
        let broken = root.join("missing.toml");
        symlink("missing-target.toml", &broken).unwrap();
        assert!(write_workspace_choice(&broken, &root, true).is_err());
        assert!(broken.is_symlink());
    }

    #[tokio::test]
    async fn workspace_trust_choice_is_exact_persistent_and_live() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let source = UserWorkspaceTrustSource::new(Some(path.clone()));
        let root = dir.path().canonicalize().unwrap();
        let child = root.join("child");
        std::fs::create_dir(&child).unwrap();
        let workspace = WorkspaceIdentity::new("native".into(), root.clone(), vec![]).unwrap();
        assert!(workspace_choice_pending(&path, &root).unwrap());
        assert_eq!(source.resolve(&workspace).await, WorkspaceTrust::Untrusted);
        std::fs::write(&path, "# keep\nmodel = 'test'\n[workspace]\nenforce_boundary = true\ntrusted_roots = ['/other']\n").unwrap();
        write_workspace_choice(&path, &root, true).unwrap();
        write_workspace_choice(&path, &root, true).unwrap();
        assert!(!workspace_choice_pending(&path, &root).unwrap());
        assert_eq!(source.resolve(&workspace).await, WorkspaceTrust::Trusted);
        assert!(workspace_choice_pending(&path, &child).unwrap());
        write_workspace_choice(&path, &child, false).unwrap();
        assert!(!workspace_choice_pending(&path, &child).unwrap());
        assert!(write_workspace_choice(&path, &child, true).is_err());
        let nested = WorkspaceIdentity::new("native".into(), child, vec![]).unwrap();
        assert_eq!(source.resolve(&nested).await, WorkspaceTrust::Untrusted);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep"));
        let doc: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(doc["model"].as_str(), Some("test"));
        assert_eq!(doc["workspace"]["enforce_boundary"].as_bool(), Some(true));
        let trusted = doc["workspace"]["trusted_roots"].as_array().unwrap();
        assert_eq!(trusted.len(), 2);
        assert_eq!(trusted[0].as_str(), Some("/other"));
    }

    #[test]
    fn workspace_trust_write_preserves_invalid_config_and_rejects_changed_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("config.toml");
        for text in [
            "[bad",
            "[workspace]\ntrusted_roots = 1",
            "workspace = { restricted_roots = [42] }",
        ] {
            std::fs::write(&path, text).unwrap();
            assert!(workspace_choice_pending(&path, &root).is_err());
            assert!(write_workspace_choice(&path, &root, true).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
        std::fs::write(&path, "workspace = { enforce_boundary = true }").unwrap();
        assert!(write_workspace_choice(&path, &root.join("missing"), true).is_err());
        write_workspace_choice(&path, &root, true).unwrap();
        assert!(!workspace_choice_pending(&path, &root).unwrap());
    }
}
