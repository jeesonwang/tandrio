use std::path::{Path, PathBuf};

use serde::Deserialize;
use tools::{
    canonicalize_nearest_existing, default_sensitive_rules, BashEnforcement, PermissionPolicy,
    PermissionRule, SessionPolicy,
};

use super::{AppConfig, ConfigError, ConfigValueOrigin};

#[derive(Default, Deserialize)]
pub(super) struct PermissionFileConfig {
    #[serde(default)]
    pub(super) rules: Vec<PermissionRule>,
    #[serde(default)]
    pub(super) disable_default_deny: bool,
}

#[derive(Deserialize)]
pub(super) struct WorkspaceFileConfig {
    #[serde(default)]
    pub(super) writable_roots: Vec<PathBuf>,
    #[serde(default = "default_enforce_boundary")]
    pub(super) enforce_boundary: bool,
    #[serde(default)]
    pub(super) bash_requires_sandbox: bool,
}

impl Default for WorkspaceFileConfig {
    fn default() -> Self {
        Self {
            writable_roots: Vec::new(),
            enforce_boundary: true,
            bash_requires_sandbox: false,
        }
    }
}

fn default_enforce_boundary() -> bool {
    true
}

/// Assemble a session policy from loaded config. Empty config keeps default
/// sensitive deny + write boundary ON and bash Unrestricted.
pub fn session_policy_from_app_config(
    cfg: &AppConfig,
    cwd: &Path,
) -> Result<SessionPolicy, ConfigError> {
    session_policy_for_workspace(cfg, cwd, false)
}

pub(crate) fn session_policy_for_workspace(
    cfg: &AppConfig,
    cwd: &Path,
    remote: bool,
) -> Result<SessionPolicy, ConfigError> {
    let mut rules = Vec::new();
    if !cfg.disable_default_deny {
        rules.extend(default_sensitive_rules());
    }
    rules.extend(cfg.permission_rules.clone());
    let policy = PermissionPolicy::compile(&rules).map_err(|e| {
        ConfigError::BadPermissionRule(e.to_string())
            .with_optional_origin(cfg.permission_rules_origin.clone())
    })?;
    let policy = if remote {
        policy.with_remote_paths()
    } else {
        policy
    };
    let writable_roots = if remote {
        cfg.writable_roots
            .iter()
            .map(|root| {
                let path = if root.is_absolute() {
                    root.clone()
                } else {
                    cwd.join(root)
                };
                protocol::workspace::normalize_lexically(&path)
            })
            .collect()
    } else {
        resolve_writable_roots_with_origin(
            cwd,
            &cfg.writable_roots,
            cfg.writable_roots_origin.as_ref(),
        )?
    };
    let bash_enforcement = if cfg.bash_requires_sandbox {
        BashEnforcement::RequireSandbox
    } else {
        BashEnforcement::Unrestricted
    };
    Ok(SessionPolicy {
        policy,
        writable_roots,
        enforce_workspace_boundary: cfg.enforce_workspace_boundary,
        bash_enforcement,
        sandbox_available: false,
    })
}

pub(crate) fn resolve_writable_roots(
    cwd: &Path,
    roots: &[PathBuf],
) -> Result<Vec<PathBuf>, ConfigError> {
    resolve_writable_roots_with_origin(cwd, roots, None)
}

fn resolve_writable_roots_with_origin(
    cwd: &Path,
    roots: &[PathBuf],
    origin: Option<&ConfigValueOrigin>,
) -> Result<Vec<PathBuf>, ConfigError> {
    let cwd = canonicalize_nearest_existing(cwd)
        .map_err(|err| ConfigError::BadWritableRoot(format!("cwd {}: {err}", cwd.display())))?;
    roots
        .iter()
        .map(|root| {
            let resolved = if root.is_absolute() {
                root.clone()
            } else {
                cwd.join(root)
            };
            canonicalize_nearest_existing(&resolved).map_err(|err| {
                ConfigError::BadWritableRoot(format!("{}: {err}", root.display()))
                    .with_optional_origin(origin.cloned())
            })
        })
        .collect()
}
