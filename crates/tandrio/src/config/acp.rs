use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::{ConfigDocument, ConfigError};

/// Trusted ACP deployment. Session requests cannot replace these values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpConfig {
    pub limits: acp::ServerLimits,
    pub workspace_profiles: Vec<WorkspaceProfileConfig>,
    pub active_profile: String,
    pub helper: Option<HelperBinding>,
    pub secure_entry_url: Option<acp::SecureEntryUrl>,
    pub state_dir: PathBuf,
}

#[derive(Clone, PartialEq, Eq)]
pub struct WorkspaceProfileConfig {
    pub name: String,
    pub namespace: String,
    /// Extra writable roots merged into each session policy.
    pub writable_roots: Vec<PathBuf>,
    /// Trusted remote roots, set by the deployment rather than session requests.
    pub trusted_roots: Vec<PathBuf>,
    /// Configured stdio command and static arguments for the private workspace service.
    pub service: Option<PathBuf>,
    pub service_args: Vec<String>,
}

impl std::fmt::Debug for WorkspaceProfileConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkspaceProfileConfig")
            .field("name", &self.name)
            .field("namespace", &self.namespace)
            .field("writable_roots", &self.writable_roots)
            .field("trusted_roots", &self.trusted_roots)
            .field("service", &self.service)
            .field("service_args", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperBinding {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub shared_root: Option<PathBuf>,
}

impl AcpConfig {
    pub fn active(&self) -> Result<&WorkspaceProfileConfig, ConfigError> {
        self.workspace_profiles
            .iter()
            .find(|profile| profile.name == self.active_profile)
            .ok_or_else(|| {
                ConfigError::BadAcp(format!("unknown profile '{}'", self.active_profile))
            })
    }
}

/// Parse `[acp]` from the same file as the model config. Missing table uses defaults.
/// This does not read credentials or contact a model endpoint.
pub fn load_acp_config(
    text: Option<&str>,
    state_dir: &Path,
    config_dir: Option<&Path>,
) -> Result<AcpConfig, ConfigError> {
    validate_state_dir(state_dir)?;
    let doc = ConfigDocument::parse(text).map_err(|_| invalid_acp_section())?;
    load_acp_document(&doc, state_dir, config_dir)
}

/// Validate the ACP settings from the same snapshot as the application settings.
pub(crate) fn load_acp_document(
    doc: &ConfigDocument,
    state_dir: &Path,
    config_dir: Option<&Path>,
) -> Result<AcpConfig, ConfigError> {
    validate_state_dir(state_dir)?;
    let parsed: AcpFileRoot =
        toml_edit::de::from_document(doc.source().clone()).map_err(|_| invalid_acp_section())?;
    let section = parsed.acp.unwrap_or_default();
    let mut limits = acp::ServerLimits::default();
    apply_limit(
        &mut limits.frame_bytes,
        section.limits.frame_bytes,
        "frame_bytes",
    )?;
    apply_limit(
        &mut limits.text_bytes,
        section.limits.text_bytes,
        "text_bytes",
    )?;
    apply_limit(
        &mut limits.metadata_bytes,
        section.limits.metadata_bytes,
        "metadata_bytes",
    )?;
    apply_limit(
        &mut limits.max_blocks,
        section.limits.max_blocks,
        "max_blocks",
    )?;
    apply_limit(
        &mut limits.image_raw_bytes,
        section.limits.image_raw_bytes,
        "image_raw_bytes",
    )?;
    apply_limit(
        &mut limits.attachment_raw_bytes,
        section.limits.attachment_raw_bytes,
        "attachment_raw_bytes",
    )?;
    apply_limit(
        &mut limits.max_images,
        section.limits.max_images,
        "max_images",
    )?;
    apply_limit(
        &mut limits.resident_sessions,
        section.limits.resident_sessions,
        "resident_sessions",
    )?;
    apply_limit(
        &mut limits.parallel_foreground_turns,
        section.limits.parallel_foreground_turns,
        "parallel_foreground_turns",
    )?;
    apply_limit(
        &mut limits.outbound_items,
        section.limits.outbound_items,
        "outbound_items",
    )?;
    apply_limit(
        &mut limits.outbound_bytes,
        section.limits.outbound_bytes,
        "outbound_bytes",
    )?;
    apply_limit(
        &mut limits.permissions_per_session,
        section.limits.permissions_per_session,
        "permissions_per_session",
    )?;
    apply_limit(
        &mut limits.reverse_rpcs_per_connection,
        section.limits.reverse_rpcs_per_connection,
        "reverse_rpcs_per_connection",
    )?;
    apply_duration(
        &mut limits.short_rpc,
        section.limits.short_rpc_ms,
        "short_rpc_ms",
    )?;
    apply_duration(
        &mut limits.output_idle,
        section.limits.output_idle_ms,
        "output_idle_ms",
    )?;
    apply_duration(
        &mut limits.cleanup_soft,
        section.limits.cleanup_soft_ms,
        "cleanup_soft_ms",
    )?;
    apply_duration(
        &mut limits.cleanup_hard,
        section.limits.cleanup_hard_ms,
        "cleanup_hard_ms",
    )?;
    let workspace_profiles = if section.workspace_profiles.is_empty() {
        vec![WorkspaceProfileConfig {
            name: "local".into(),
            namespace: "native".into(),
            writable_roots: Vec::new(),
            trusted_roots: Vec::new(),
            service: None,
            service_args: Vec::new(),
        }]
    } else {
        let mut profiles = Vec::new();
        let mut names = BTreeSet::new();
        for profile in section.workspace_profiles {
            validate_profile_name(&profile.name)?;
            validate_namespace(&profile.namespace)?;
            if !names.insert(profile.name.clone()) {
                return Err(ConfigError::BadAcp(format!(
                    "duplicate workspace profile '{}'",
                    profile.name
                )));
            }
            let remote = !matches!(profile.namespace.as_str(), "native" | "local");
            let service = match profile.service {
                Some(path) => Some(resolve_config_path(config_dir, &path)?),
                None => None,
            };
            if remote && service.is_none() {
                return Err(ConfigError::BadAcp(
                    "remote workspace service is required".into(),
                ));
            }
            let mut trusted_roots = Vec::new();
            for root in profile.trusted_roots {
                if !root.is_absolute() {
                    return Err(ConfigError::BadAcp(
                        "trusted workspace roots must be absolute".into(),
                    ));
                }
                let root = protocol::workspace::normalize_lexically(&root);
                if !trusted_roots.contains(&root) {
                    trusted_roots.push(root);
                }
            }
            if remote && trusted_roots.is_empty() {
                return Err(ConfigError::BadAcp(
                    "remote workspace trusted roots are required".into(),
                ));
            }
            let mut writable_roots = Vec::new();
            for root in profile.writable_roots {
                if remote && !root.is_absolute() {
                    return Err(ConfigError::BadAcp(
                        "remote writable roots must be absolute".into(),
                    ));
                }
                let root = if root.is_absolute() {
                    root
                } else {
                    let Some(dir) = config_dir else {
                        return Err(ConfigError::BadAcp(
                            "relative writable root requires a config directory".into(),
                        ));
                    };
                    dir.join(root)
                };
                if !root.is_absolute() {
                    return Err(ConfigError::BadAcp(
                        "workspace writable root must be absolute".into(),
                    ));
                }
                let root = if remote {
                    protocol::workspace::normalize_lexically(&root)
                } else {
                    root
                };
                if remote
                    && !trusted_roots
                        .iter()
                        .any(|trusted| root.starts_with(trusted))
                {
                    return Err(ConfigError::BadAcp(
                        "remote writable root is outside trusted roots".into(),
                    ));
                }
                writable_roots.push(root);
            }
            profiles.push(WorkspaceProfileConfig {
                name: profile.name,
                namespace: profile.namespace,
                writable_roots,
                trusted_roots,
                service,
                service_args: profile.service_args,
            });
        }
        profiles
    };
    let active_profile = section
        .active_profile
        .unwrap_or_else(|| workspace_profiles[0].name.clone());
    if !workspace_profiles
        .iter()
        .any(|profile| profile.name == active_profile)
    {
        return Err(ConfigError::BadAcp(format!(
            "unknown profile '{active_profile}'"
        )));
    }
    let helper = match section.helper {
        Some(helper) => {
            let program = resolve_config_path(config_dir, &helper.program)?;
            if helper
                .shared_root
                .as_ref()
                .is_some_and(|root| !root.is_absolute())
            {
                return Err(ConfigError::BadAcp(
                    "helper shared_root must be an absolute path".into(),
                ));
            }
            Some(HelperBinding {
                program,
                args: helper.args,
                shared_root: helper.shared_root,
            })
        }
        None => None,
    };
    let secure_entry_url = section
        .secure_entry_url
        .as_deref()
        .map(acp::SecureEntryUrl::parse)
        .transpose()
        .map_err(|_| ConfigError::BadAcp("invalid secure entry URL".into()))?;
    Ok(AcpConfig {
        limits,
        workspace_profiles,
        active_profile,
        helper,
        secure_entry_url,
        state_dir: state_dir.to_path_buf(),
    })
}

fn resolve_config_path(config_dir: Option<&Path>, path: &Path) -> Result<PathBuf, ConfigError> {
    if path.as_os_str().is_empty() {
        return Err(ConfigError::BadAcp("path is empty".into()));
    }
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let Some(dir) = config_dir else {
        return Err(ConfigError::BadAcp(
            "relative path requires a config directory".into(),
        ));
    };
    Ok(dir.join(path))
}

fn validate_profile_name(name: &str) -> Result<(), ConfigError> {
    if name.is_empty() || name.trim() != name || name.chars().any(char::is_control) {
        return Err(ConfigError::BadAcp("invalid workspace profile name".into()));
    }
    Ok(())
}

fn validate_namespace(namespace: &str) -> Result<(), ConfigError> {
    if namespace.is_empty() || namespace.chars().any(char::is_control) {
        return Err(ConfigError::BadAcp("invalid workspace namespace".into()));
    }
    Ok(())
}

fn apply_limit(slot: &mut usize, value: Option<u64>, name: &str) -> Result<(), ConfigError> {
    let Some(value) = value else {
        return Ok(());
    };
    if value == 0 {
        return Err(ConfigError::BadAcp(format!("{name} must be positive")));
    }
    *slot =
        usize::try_from(value).map_err(|_| ConfigError::BadAcp(format!("{name} is too large")))?;
    Ok(())
}

fn apply_duration(
    slot: &mut std::time::Duration,
    value: Option<u64>,
    name: &str,
) -> Result<(), ConfigError> {
    let Some(value) = value else {
        return Ok(());
    };
    if value == 0 {
        return Err(ConfigError::BadAcp(format!("{name} must be positive")));
    }
    *slot = std::time::Duration::from_millis(value);
    Ok(())
}

fn validate_state_dir(state_dir: &Path) -> Result<(), ConfigError> {
    if !state_dir.is_absolute() {
        return Err(ConfigError::BadAcp(
            "state directory must be an absolute path".into(),
        ));
    }
    Ok(())
}

fn invalid_acp_section() -> ConfigError {
    ConfigError::BadAcp("invalid [acp]".into())
}

#[derive(Deserialize)]
struct AcpFileRoot {
    acp: Option<AcpFileSection>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AcpFileSection {
    #[serde(default)]
    limits: AcpLimitFile,
    #[serde(default)]
    workspace_profiles: Vec<WorkspaceProfileFile>,
    active_profile: Option<String>,
    helper: Option<HelperFile>,
    secure_entry_url: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AcpLimitFile {
    frame_bytes: Option<u64>,
    text_bytes: Option<u64>,
    metadata_bytes: Option<u64>,
    max_blocks: Option<u64>,
    image_raw_bytes: Option<u64>,
    attachment_raw_bytes: Option<u64>,
    max_images: Option<u64>,
    resident_sessions: Option<u64>,
    parallel_foreground_turns: Option<u64>,
    outbound_items: Option<u64>,
    outbound_bytes: Option<u64>,
    permissions_per_session: Option<u64>,
    reverse_rpcs_per_connection: Option<u64>,
    short_rpc_ms: Option<u64>,
    output_idle_ms: Option<u64>,
    cleanup_soft_ms: Option<u64>,
    cleanup_hard_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceProfileFile {
    name: String,
    #[serde(default = "default_native_namespace")]
    namespace: String,
    #[serde(default)]
    writable_roots: Vec<PathBuf>,
    #[serde(default)]
    trusted_roots: Vec<PathBuf>,
    service: Option<PathBuf>,
    #[serde(default)]
    service_args: Vec<String>,
}

fn default_native_namespace() -> String {
    "native".into()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HelperFile {
    program: PathBuf,
    #[serde(default)]
    args: Vec<String>,
    shared_root: Option<PathBuf>,
}
