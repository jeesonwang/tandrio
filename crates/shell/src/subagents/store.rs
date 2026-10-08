use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tools::{SubagentError, SubagentSnapshot};

use super::config::{PersistedChildConfig, ReloadConfigError};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentRecord {
    pub version: u32,
    pub parent_session_id: String,
    pub depth: u32,
    pub created_at: String,
    pub updated_at: String,
    pub resident: bool,
    pub reloadable: bool,
    pub creation_config: PersistedChildConfig,
    pub reload_failure: Option<ReloadConfigError>,
    pub snapshot: SubagentSnapshot,
}

#[derive(Clone)]
pub struct SubagentStore {
    directory: PathBuf,
}

impl SubagentStore {
    pub fn open(parent_path: impl AsRef<Path>) -> Result<Self, SubagentError> {
        let parent_path = parent_path.as_ref();
        let parent = parent_path.parent().ok_or_else(|| {
            SubagentError::Persistence("parent session path has no directory".into())
        })?;
        let stem = parent_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| !stem.is_empty())
            .ok_or_else(|| {
                SubagentError::Persistence("parent session path has no file stem".into())
            })?;
        let directory = parent.join("subagents").join(stem);
        chat::ensure_private_session_dir(&directory)
            .map_err(|err| SubagentError::Persistence(err.to_string()))?;
        Ok(Self { directory })
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub(crate) fn write_record(&self, record: &SubagentRecord) -> Result<(), SubagentError> {
        let path = self.meta_path(&record.snapshot.agent_id)?;
        let bytes = serde_json::to_vec(record)
            .map_err(|err| SubagentError::Persistence(err.to_string()))?;
        write_private_atomic(&path, &bytes)
            .map_err(|err| SubagentError::Persistence(err.to_string()))
    }

    pub(crate) fn remove_record(&self, agent_id: &str) -> Result<(), SubagentError> {
        let path = self.meta_path(agent_id)?;
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(SubagentError::Persistence(err.to_string())),
        }
    }

    fn meta_path(&self, agent_id: &str) -> Result<PathBuf, SubagentError> {
        if !valid_agent_id(agent_id) {
            return Err(SubagentError::NotFound);
        }
        Ok(self.directory.join(format!("{agent_id}.meta.json")))
    }
}

pub(crate) fn valid_agent_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
}

fn write_private_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".atomic-{}.tmp", uuid::Uuid::now_v7()));
    let tmp = path.with_file_name(name);
    let result = (|| {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        tighten_mode(&tmp)?;
        std::fs::rename(&tmp, path)?;
        tighten_mode(path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn tighten_mode(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path)?.permissions();
        perms.set_mode(0o600);
        std::fs::set_permissions(path, perms)?;
    }
    let _ = path;
    Ok(())
}
