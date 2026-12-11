use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::schema::merge_origins;
use super::{ConfigDocument, ConfigError, ConfigValueOrigin};

/// Trusted ACP deployment. Session requests cannot replace these values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpConfig {
    pub limits: acp::ServerLimits,
    pub workspace_profiles: Vec<WorkspaceProfileConfig>,
    pub active_profile: String,
    pub helper: Option<HelperBinding>,
    pub secure_entry_url: Option<acp::SecureEntryUrl>,
    pub state_dir: PathBuf,
    pub(crate) active_profile_origin: Option<ConfigValueOrigin>,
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
                    .with_optional_origin(self.active_profile_origin.clone())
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
    load_acp_document(&doc, state_dir, config_dir).map_err(ConfigError::into_legacy_root)
}

/// Validate the ACP settings from the same snapshot as the application settings.
pub(crate) fn load_acp_document(
    doc: &ConfigDocument,
    state_dir: &Path,
    config_dir: Option<&Path>,
) -> Result<AcpConfig, ConfigError> {
    validate_state_dir(state_dir)
        .map_err(|err| err.with_origin(ConfigValueOrigin::Cli("--acp-state-dir")))?;
    let parsed: AcpFileRoot = doc.decode().map_err(|decode_err| {
        let origin = decode_err
            .origin()
            .cloned()
            .or_else(|| doc.file_origin(&["acp"]));
        invalid_acp_section().with_optional_origin(origin)
    })?;
    let section = parsed.acp.unwrap_or_default();
    let mut limits = acp::ServerLimits::default();
    for (slot, value, name) in [
        (
            &mut limits.frame_bytes,
            section.limits.frame_bytes,
            "frame_bytes",
        ),
        (
            &mut limits.text_bytes,
            section.limits.text_bytes,
            "text_bytes",
        ),
        (
            &mut limits.metadata_bytes,
            section.limits.metadata_bytes,
            "metadata_bytes",
        ),
        (
            &mut limits.max_blocks,
            section.limits.max_blocks,
            "max_blocks",
        ),
        (
            &mut limits.image_raw_bytes,
            section.limits.image_raw_bytes,
            "image_raw_bytes",
        ),
        (
            &mut limits.attachment_raw_bytes,
            section.limits.attachment_raw_bytes,
            "attachment_raw_bytes",
        ),
        (
            &mut limits.max_images,
            section.limits.max_images,
            "max_images",
        ),
        (
            &mut limits.resident_sessions,
            section.limits.resident_sessions,
            "resident_sessions",
        ),
        (
            &mut limits.parallel_foreground_turns,
            section.limits.parallel_foreground_turns,
            "parallel_foreground_turns",
        ),
        (
            &mut limits.outbound_items,
            section.limits.outbound_items,
            "outbound_items",
        ),
        (
            &mut limits.outbound_bytes,
            section.limits.outbound_bytes,
            "outbound_bytes",
        ),
        (
            &mut limits.permissions_per_session,
            section.limits.permissions_per_session,
            "permissions_per_session",
        ),
        (
            &mut limits.reverse_rpcs_per_connection,
            section.limits.reverse_rpcs_per_connection,
            "reverse_rpcs_per_connection",
        ),
    ] {
        apply_limit(slot, value, name).map_err(|err| {
            err.with_optional_origin(doc.first_file_origin(&[
                &["acp", "limits", name],
                &["acp", "limits"],
                &["acp"],
            ]))
        })?;
    }
    for (slot, value, name) in [
        (
            &mut limits.short_rpc,
            section.limits.short_rpc_ms,
            "short_rpc_ms",
        ),
        (
            &mut limits.output_idle,
            section.limits.output_idle_ms,
            "output_idle_ms",
        ),
        (
            &mut limits.cleanup_soft,
            section.limits.cleanup_soft_ms,
            "cleanup_soft_ms",
        ),
        (
            &mut limits.cleanup_hard,
            section.limits.cleanup_hard_ms,
            "cleanup_hard_ms",
        ),
    ] {
        apply_duration(slot, value, name).map_err(|err| {
            err.with_optional_origin(doc.first_file_origin(&[
                &["acp", "limits", name],
                &["acp", "limits"],
                &["acp"],
            ]))
        })?;
    }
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
        for (idx, profile) in section.workspace_profiles.into_iter().enumerate() {
            let idx_str = idx.to_string();
            let profile_field_origin = |field: &str| {
                doc.first_file_origin(&[
                    &["acp", "workspace_profiles", &idx_str, field],
                    &["acp", "workspace_profiles", &idx_str],
                    &["acp", "workspace_profiles"],
                    &["acp"],
                ])
            };
            validate_profile_name(&profile.name)
                .map_err(|err| err.with_optional_origin(profile_field_origin("name")))?;
            validate_namespace(&profile.namespace)
                .map_err(|err| err.with_optional_origin(profile_field_origin("namespace")))?;
            if !names.insert(profile.name.clone()) {
                return Err(ConfigError::BadAcp(format!(
                    "duplicate workspace profile '{}'",
                    profile.name
                ))
                .with_optional_origin(profile_field_origin("name")));
            }
            let remote = !matches!(profile.namespace.as_str(), "native" | "local");
            let service = match profile.service {
                Some(path) => Some(
                    resolve_config_path(config_dir, &path)
                        .map_err(|err| err.with_optional_origin(profile_field_origin("service")))?,
                ),
                None => None,
            };
            if remote && service.is_none() {
                return Err(
                    ConfigError::BadAcp("remote workspace service is required".into())
                        .with_optional_origin(doc.first_file_origin(&[
                            &["acp", "workspace_profiles", &idx_str],
                            &["acp", "workspace_profiles"],
                            &["acp"],
                        ])),
                );
            }
            let mut trusted_roots = Vec::new();
            for root in profile.trusted_roots {
                if !root.is_absolute() {
                    return Err(ConfigError::BadAcp(
                        "trusted workspace roots must be absolute".into(),
                    )
                    .with_optional_origin(profile_field_origin("trusted_roots")));
                }
                let root = protocol::workspace::normalize_lexically(&root);
                if !trusted_roots.contains(&root) {
                    trusted_roots.push(root);
                }
            }
            if remote && trusted_roots.is_empty() {
                return Err(ConfigError::BadAcp(
                    "remote workspace trusted roots are required".into(),
                )
                .with_optional_origin(doc.first_file_origin(&[
                    &["acp", "workspace_profiles", &idx_str],
                    &["acp", "workspace_profiles"],
                    &["acp"],
                ])));
            }
            let mut writable_roots = Vec::new();
            for root in profile.writable_roots {
                if remote && !root.is_absolute() {
                    return Err(ConfigError::BadAcp(
                        "remote writable roots must be absolute".into(),
                    )
                    .with_optional_origin(profile_field_origin("writable_roots")));
                }
                let root = if root.is_absolute() {
                    root
                } else {
                    let Some(dir) = config_dir else {
                        return Err(ConfigError::BadAcp(
                            "relative writable root requires a config directory".into(),
                        )
                        .with_optional_origin(profile_field_origin("writable_roots")));
                    };
                    dir.join(root)
                };
                if !root.is_absolute() {
                    return Err(ConfigError::BadAcp(
                        "workspace writable root must be absolute".into(),
                    )
                    .with_optional_origin(profile_field_origin("writable_roots")));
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
                    )
                    .with_optional_origin(merge_origins([
                        profile_field_origin("writable_roots"),
                        profile_field_origin("trusted_roots"),
                    ])));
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
    let active_profile_origin = merge_origins([
        doc.file_origin(&["acp", "active_profile"]),
        doc.first_file_origin(&[&["acp", "workspace_profiles"], &["acp"]]),
    ]);
    let active_profile = section
        .active_profile
        .unwrap_or_else(|| workspace_profiles[0].name.clone());
    if !workspace_profiles
        .iter()
        .any(|profile| profile.name == active_profile)
    {
        return Err(
            ConfigError::BadAcp(format!("unknown profile '{active_profile}'"))
                .with_optional_origin(active_profile_origin),
        );
    }
    let helper = match section.helper {
        Some(helper) => {
            let program = resolve_config_path(config_dir, &helper.program).map_err(|err| {
                err.with_optional_origin(doc.first_file_origin(&[
                    &["acp", "helper", "program"],
                    &["acp", "helper"],
                    &["acp"],
                ]))
            })?;
            if helper
                .shared_root
                .as_ref()
                .is_some_and(|root| !root.is_absolute())
            {
                return Err(ConfigError::BadAcp(
                    "helper shared_root must be an absolute path".into(),
                )
                .with_optional_origin(doc.first_file_origin(&[
                    &["acp", "helper", "shared_root"],
                    &["acp", "helper"],
                    &["acp"],
                ])));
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
        .map_err(|_| {
            ConfigError::BadAcp("invalid secure entry URL".into()).with_optional_origin(
                doc.first_file_origin(&[&["acp", "secure_entry_url"], &["acp"]]),
            )
        })?;
    Ok(AcpConfig {
        limits,
        workspace_profiles,
        active_profile,
        helper,
        secure_entry_url,
        state_dir: state_dir.to_path_buf(),
        active_profile_origin,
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
