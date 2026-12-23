use std::io::Write;
use std::path::{Path, PathBuf};

use protocol::ThinkingLevel;

use super::{ConfigDocument, FollowUpBehavior, WorktreePreference, DEFAULT_MODEL};

#[cfg(unix)]
fn lock_config(path: &Path) -> std::io::Result<std::fs::File> {
    use std::ffi::OsString;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut name = OsString::from(".");
    let file_name = path.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing file name")
    })?;
    name.push(file_name);
    name.push(".lock");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(parent.join(name))?;
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(file);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

// Resolve once before locking. A dangling link is not a missing configuration.
fn config_target(path: &Path) -> std::io::Result<PathBuf> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => path.canonicalize(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(path.to_owned()),
        Err(err) => Err(err),
    }
}

pub fn write_config_atomic(path: &Path, contents: &str, has_key: bool) -> std::io::Result<()> {
    let target = config_target(path)?;
    #[cfg(unix)]
    let _lock = lock_config(&target)?;
    write_config_atomic_unlocked(&target, contents, has_key)
}

fn write_config_atomic_unlocked(path: &Path, contents: &str, has_key: bool) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }

    #[cfg(unix)]
    let permissions = {
        use std::os::unix::fs::PermissionsExt;
        let mode = match std::fs::metadata(path) {
            Ok(metadata) => metadata.permissions().mode() & 0o777,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0o600,
            Err(err) => return Err(err),
        };
        // Existing key-bearing configs must still be tightened, never widened.
        std::fs::Permissions::from_mode(if has_key { mode & 0o600 } else { mode })
    };
    let tmp = path.with_extension(format!("toml.{}.tmp", uuid::Uuid::now_v7().simple()));
    let mut file = {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = has_key;
        options.open(&tmp)?
    };
    if let Err(err) = file.write_all(contents.as_bytes()).and_then(|()| {
        #[cfg(unix)]
        file.set_permissions(permissions)?;
        file.sync_all()
    }) {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    drop(file);
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    #[cfg(unix)]
    {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let dir = std::fs::File::open(parent)?;
        dir.sync_all()?;
    }
    Ok(())
}

fn with_config_lock<T>(
    path: &Path,
    f: impl FnOnce(&Path) -> Result<T, ConfigWriteError>,
) -> Result<T, ConfigWriteError> {
    let target = config_target(path).map_err(|err| ConfigWriteError::Io(err.to_string()))?;
    #[cfg(unix)]
    let _lock = lock_config(&target).map_err(|err| ConfigWriteError::Io(err.to_string()))?;
    f(&target)
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfigWriteError {
    #[error("{0}")]
    Session(String),
    #[error("{0}")]
    Io(String),
    #[error("config is not valid TOML. Fix the syntax in config.toml before saving.")]
    InvalidToml,
    #[error("skills.disabled is not an array. Set skills.disabled to an array of skill names in config.toml.")]
    DisabledNotArray,
    #[error(
        "model not in config. Add its id under [[models]] or [[providers.models]] in config.toml."
    )]
    ModelNotInConfig,
}

pub type SkillsDisabledError = ConfigWriteError;

pub fn write_skills_disabled(
    path: &Path,
    name: &str,
    enabled: bool,
) -> Result<(), ConfigWriteError> {
    with_config_lock(path, |path| {
        let original = match std::fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(ConfigWriteError::Io(err.to_string())),
        };
        let mut doc = match original.as_deref() {
            None => toml_edit::DocumentMut::new(),
            Some(text) => text
                .parse::<toml_edit::DocumentMut>()
                .map_err(|_| ConfigWriteError::InvalidToml)?,
        };
        let skills = doc
            .entry("skills")
            .or_insert(toml_edit::Item::Table(toml_edit::Table::new()));
        let table = skills.as_table_mut().ok_or(ConfigWriteError::InvalidToml)?;
        if table.contains_key("disabled") && !table["disabled"].is_array() {
            return Err(ConfigWriteError::DisabledNotArray);
        }
        let disabled = table
            .entry("disabled")
            .or_insert(toml_edit::value(toml_edit::Array::new()));
        let arr = disabled
            .as_array_mut()
            .ok_or(ConfigWriteError::DisabledNotArray)?;
        let key = {
            let normalized = skills::normalize_skill_name(name);
            if normalized.is_empty() {
                name.to_string()
            } else {
                normalized
            }
        };
        if enabled {
            arr.retain(|v| {
                v.as_str()
                    .map(|entry| skills::normalize_skill_name(entry) != key)
                    .unwrap_or(true)
            });
        } else {
            let mut matched = false;
            for i in 0..arr.len() {
                let Some(entry) = arr.get(i).and_then(|v| v.as_str()).map(str::to_owned) else {
                    continue;
                };
                if skills::normalize_skill_name(&entry) != key {
                    continue;
                }
                matched = true;
                if entry != key {
                    arr.replace(i, key.as_str());
                }
            }
            if !matched {
                arr.push(key.as_str());
            }
        }
        let has_key = document_has_api_key(&doc);
        write_config_atomic_unlocked(path, &doc.to_string(), has_key)
            .map_err(|err| ConfigWriteError::Io(err.to_string()))
    })
}

pub fn write_follow_up_behavior(
    path: &Path,
    behavior: FollowUpBehavior,
) -> Result<(), ConfigWriteError> {
    with_config_lock(path, |path| {
        let original = match std::fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(ConfigWriteError::Io(err.to_string())),
        };
        let mut doc = match original.as_deref() {
            None => toml_edit::DocumentMut::new(),
            Some(text) => text
                .parse::<toml_edit::DocumentMut>()
                .map_err(|_| ConfigWriteError::InvalidToml)?,
        };
        doc["follow_up_behavior"] = toml_edit::value(behavior.as_str());
        let has_key = document_has_api_key(&doc);
        write_config_atomic_unlocked(path, &doc.to_string(), has_key)
            .map_err(|err| ConfigWriteError::Io(err.to_string()))
    })
}

pub fn write_top_level_string(path: &Path, key: &str, value: &str) -> Result<(), ConfigWriteError> {
    write_top_level_item(path, key, toml_edit::value(value))
}

/// Write the startup model. `provider = None` with `clear_provider` removes a
/// `provider` key so the next launch does not look the model up inside it.
/// Validate the exact document being edited while holding the writer lock.
pub(crate) fn write_startup_selection(
    path: &Path,
    provider: Option<&str>,
    model: &str,
    clear_provider: bool,
    validate: impl FnOnce(Option<&str>) -> Result<(), ConfigWriteError>,
) -> Result<(), ConfigWriteError> {
    with_config_lock(path, |path| {
        let original = match std::fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(ConfigWriteError::Io(err.to_string())),
        };
        validate(original.as_deref())?;
        let mut doc = match original.as_deref() {
            None => toml_edit::DocumentMut::new(),
            Some(text) => text
                .parse::<toml_edit::DocumentMut>()
                .map_err(|_| ConfigWriteError::InvalidToml)?,
        };
        doc["model"] = toml_edit::value(model);
        if let Some(provider) = provider {
            doc["provider"] = toml_edit::value(provider);
        } else if clear_provider {
            doc.remove("provider");
        }
        let has_key = document_has_api_key(&doc);
        write_config_atomic_unlocked(path, &doc.to_string(), has_key)
            .map_err(|err| ConfigWriteError::Io(err.to_string()))
    })
}

/// Write `level` onto an existing model row. `default` is the implicit
/// provider's top-level `[[models]]`. A named route updates only that
/// provider. Missing rows are left uncreated so a stub cannot turn reasoning off.
pub fn write_model_thinking_level(
    path: &Path,
    route_name: &str,
    model_id: &str,
    level: ThinkingLevel,
) -> Result<(), ConfigWriteError> {
    let route_name = if route_name.is_empty() {
        "default"
    } else {
        route_name
    };
    let model_id = model_id.trim();
    if model_id.is_empty() {
        return Err(ConfigWriteError::ModelNotInConfig);
    }
    with_config_lock(path, |path| {
        let original = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(ConfigWriteError::ModelNotInConfig);
            }
            Err(err) => return Err(ConfigWriteError::Io(err.to_string())),
        };
        let mut doc = original
            .parse::<toml_edit::DocumentMut>()
            .map_err(|_| ConfigWriteError::InvalidToml)?;
        let level_name = level.as_str();
        let found = if route_name == "default" {
            match doc.get_mut("models") {
                Some(models) => assign_model_thinking(models, model_id, level_name)?,
                None => false,
            }
        } else {
            assign_named_provider_thinking(&mut doc, route_name, model_id, level_name)?
        };
        if !found {
            return Err(ConfigWriteError::ModelNotInConfig);
        }
        let has_key = document_has_api_key(&doc);
        write_config_atomic_unlocked(path, &doc.to_string(), has_key)
            .map_err(|err| ConfigWriteError::Io(err.to_string()))
    })
}

fn assign_named_provider_thinking(
    doc: &mut toml_edit::DocumentMut,
    route_name: &str,
    model_id: &str,
    level: &str,
) -> Result<bool, ConfigWriteError> {
    let Some(providers) = doc.get_mut("providers") else {
        return Ok(false);
    };
    if let Some(tables) = providers.as_array_of_tables_mut() {
        let mut found = false;
        for provider in tables.iter_mut() {
            if item_id(provider.get("id")).as_deref() != Some(route_name) {
                continue;
            }
            if let Some(models) = provider.get_mut("models") {
                if assign_model_thinking(models, model_id, level)? {
                    found = true;
                }
            }
        }
        return Ok(found);
    }
    if let Some(array) = providers.as_array_mut() {
        let mut found = false;
        for value in array.iter_mut() {
            let Some(provider) = value.as_inline_table_mut() else {
                continue;
            };
            if value_id(provider.get("id")).as_deref() != Some(route_name) {
                continue;
            }
            if let Some(models) = provider
                .get_mut("models")
                .and_then(toml_edit::Value::as_array_mut)
            {
                if assign_inline_models_thinking(models, model_id, level) {
                    found = true;
                }
            }
        }
        return Ok(found);
    }
    Err(ConfigWriteError::InvalidToml)
}

fn assign_model_thinking(
    models: &mut toml_edit::Item,
    model_id: &str,
    level: &str,
) -> Result<bool, ConfigWriteError> {
    if let Some(tables) = models.as_array_of_tables_mut() {
        let mut found = false;
        for table in tables.iter_mut() {
            if item_id(table.get("id")).as_deref() == Some(model_id) {
                table["thinking_level"] = toml_edit::value(level);
                found = true;
            }
        }
        return Ok(found);
    }
    if let Some(array) = models.as_array_mut() {
        return Ok(assign_inline_models_thinking(array, model_id, level));
    }
    Err(ConfigWriteError::InvalidToml)
}

fn assign_inline_models_thinking(
    models: &mut toml_edit::Array,
    model_id: &str,
    level: &str,
) -> bool {
    let mut found = false;
    for value in models.iter_mut() {
        let Some(table) = value.as_inline_table_mut() else {
            continue;
        };
        if value_id(table.get("id")).as_deref() == Some(model_id) {
            table.insert("thinking_level", level.into());
            found = true;
        }
    }
    found
}

fn item_id(item: Option<&toml_edit::Item>) -> Option<String> {
    item.and_then(toml_edit::Item::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

fn value_id(value: Option<&toml_edit::Value>) -> Option<String> {
    value
        .and_then(toml_edit::Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

pub fn write_top_level_u8(path: &Path, key: &str, value: u8) -> Result<(), ConfigWriteError> {
    write_top_level_item(path, key, toml_edit::value(i64::from(value)))
}

/// Persist `[worktree].mode` (`ask`, `always`, or `never`) into `config.toml`.
pub fn write_worktree_mode(path: &Path, mode: WorktreePreference) -> Result<(), ConfigWriteError> {
    write_table_item(path, "worktree", "mode", toml_edit::value(mode.as_str()))
}

/// Persist `[worktree].clone_deps` (`true` or `false`) into `config.toml`.
pub fn write_worktree_clone_deps(path: &Path, enabled: bool) -> Result<(), ConfigWriteError> {
    write_table_item(path, "worktree", "clone_deps", toml_edit::value(enabled))
}

/// Persist or clear `[small_model]` (`provider` and `model`) in `config.toml`.
pub fn write_small_model(
    path: &Path,
    selection: Option<(&str, &str)>,
) -> Result<(), ConfigWriteError> {
    let normalized = match selection {
        None => None,
        Some((provider, model)) => {
            let model = model.trim();
            if model.is_empty() {
                return Err(ConfigWriteError::ModelNotInConfig);
            }
            let provider = provider.trim();
            let provider = if provider.is_empty() {
                "default"
            } else {
                provider
            };
            Some((provider.to_string(), model.to_string()))
        }
    };
    with_config_lock(path, |path| {
        let Some((provider, model)) = normalized else {
            let text = match std::fs::read_to_string(path) {
                Ok(text) => text,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(err) => return Err(ConfigWriteError::Io(err.to_string())),
            };
            let mut doc = text
                .parse::<toml_edit::DocumentMut>()
                .map_err(|_| ConfigWriteError::InvalidToml)?;
            if doc.remove("small_model").is_some() {
                let has_key = document_has_api_key(&doc);
                write_config_atomic_unlocked(path, &doc.to_string(), has_key)
                    .map_err(|err| ConfigWriteError::Io(err.to_string()))?;
            }
            return Ok(());
        };
        let mut doc = read_document(path)?;
        if let Some(table) = doc
            .get_mut("small_model")
            .and_then(toml_edit::Item::as_table_mut)
        {
            let stale: Vec<String> = table
                .iter()
                .map(|(key, _)| key.to_string())
                .filter(|key| key != "provider" && key != "model")
                .collect();
            for key in stale {
                table.remove(&key);
            }
            table["provider"] = toml_edit::value(provider);
            table["model"] = toml_edit::value(model);
        } else {
            let mut table = toml_edit::Table::new();
            table["provider"] = toml_edit::value(provider);
            table["model"] = toml_edit::value(model);
            doc["small_model"] = toml_edit::Item::Table(table);
        }
        let has_key = document_has_api_key(&doc);
        write_config_atomic_unlocked(path, &doc.to_string(), has_key)
            .map_err(|err| ConfigWriteError::Io(err.to_string()))
    })
}

/// Validate the preview with the same transport rules used when loading the file.
pub(crate) fn new_mcp_http_entry(name: &str, url: &str) -> Result<toml_edit::Item, &'static str> {
    if url.contains(['?', '#']) || url.chars().any(char::is_whitespace) {
        return Err("Remove query, fragment or spaces from the URL.");
    }
    let mut server = toml_edit::InlineTable::new();
    server.insert("url", url.into());
    let item = toml_edit::Item::Value(server.into());
    let value = super::mcp_servers::recovery_value(&item).map_err(|_| "Invalid server entry")?;
    super::parse_one_mcp_server(name, value, None)
        .map_err(|_| "Use HTTPS or local HTTP without credentials.")?;
    Ok(item)
}

/// Do not replace an existing (even invalid) entry.
pub(crate) fn add_mcp_server(path: &Path, name: &str, url: &str) -> Result<(), ConfigWriteError> {
    let item =
        new_mcp_http_entry(name, url).map_err(|err| ConfigWriteError::Session(err.into()))?;
    edit_table(path, "mcp_servers", |table| {
        if table.contains_key(name) {
            return Err(ConfigWriteError::Session(
                "Server already configured".into(),
            ));
        }
        table.insert(name, item);
        Ok(())
    })
}

fn write_table_item(
    path: &Path,
    table_name: &str,
    key: &str,
    value: toml_edit::Item,
) -> Result<(), ConfigWriteError> {
    edit_table(path, table_name, |table| {
        table.insert(key, value);
        Ok(())
    })
}

fn edit_table(
    path: &Path,
    table_name: &str,
    edit: impl FnOnce(&mut dyn toml_edit::TableLike) -> Result<(), ConfigWriteError>,
) -> Result<(), ConfigWriteError> {
    with_config_lock(path, |path| {
        let mut doc = read_document(path)?;
        let entry = doc
            .entry(table_name)
            .or_insert(toml_edit::Item::Table(toml_edit::Table::new()));
        edit(
            entry
                .as_table_like_mut()
                .ok_or(ConfigWriteError::InvalidToml)?,
        )?;
        let has_key = document_has_api_key(&doc);
        write_config_atomic_unlocked(path, &doc.to_string(), has_key)
            .map_err(|err| ConfigWriteError::Io(err.to_string()))
    })
}

fn read_document(path: &Path) -> Result<toml_edit::DocumentMut, ConfigWriteError> {
    match std::fs::read_to_string(path) {
        Ok(text) => text.parse().map_err(|_| ConfigWriteError::InvalidToml),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(toml_edit::DocumentMut::new()),
        Err(err) => Err(ConfigWriteError::Io(err.to_string())),
    }
}

fn contains_root(
    table: &dyn toml_edit::TableLike,
    key: &str,
    root: &Path,
) -> Result<bool, ConfigWriteError> {
    let Some(item) = table.get(key) else {
        return Ok(false);
    };
    let entries = item.as_array().ok_or(ConfigWriteError::InvalidToml)?;
    let mut found = false;
    for entry in entries {
        let path = Path::new(entry.as_str().ok_or(ConfigWriteError::InvalidToml)?);
        found |= path == root
            || (path.is_absolute() && path.canonicalize().ok().as_deref() == Some(root));
    }
    Ok(found)
}

/// Restricted roots only suppress the startup question. The trust source alone grants access.
pub(crate) fn workspace_choice_pending(path: &Path, root: &Path) -> Result<bool, ConfigWriteError> {
    let doc = read_document(path)?;
    let Some(item) = doc.get("workspace") else {
        return Ok(true);
    };
    let table = item.as_table_like().ok_or(ConfigWriteError::InvalidToml)?;
    Ok(!contains_root(table, "restricted_roots", root)?
        && !contains_root(table, "trusted_roots", root)?)
}

pub(crate) fn write_workspace_choice(
    path: &Path,
    root: &Path,
    trust: bool,
) -> Result<(), ConfigWriteError> {
    edit_table(path, "workspace", |table| {
        if !root.is_absolute()
            || !root.is_dir()
            || root.canonicalize().ok().as_deref() != Some(root)
        {
            return Err(ConfigWriteError::Session("Workspace path changed".into()));
        }
        let (key, other) = if trust {
            ("trusted_roots", "restricted_roots")
        } else {
            ("restricted_roots", "trusted_roots")
        };
        if contains_root(table, other, root)? {
            return Err(ConfigWriteError::Session(
                "Workspace choice changed in another session".into(),
            ));
        }
        if !contains_root(table, key, root)? {
            let entries = table
                .entry(key)
                .or_insert(toml_edit::value(toml_edit::Array::new()));
            entries
                .as_array_mut()
                .ok_or(ConfigWriteError::InvalidToml)?
                .push(root.to_str().ok_or_else(|| {
                    ConfigWriteError::Session("Workspace path is not UTF-8".into())
                })?);
        }
        Ok(())
    })
}

fn write_top_level_item(
    path: &Path,
    key: &str,
    value: toml_edit::Item,
) -> Result<(), ConfigWriteError> {
    with_config_lock(path, |path| {
        let original = match std::fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(ConfigWriteError::Io(err.to_string())),
        };
        let mut doc = match original.as_deref() {
            None => toml_edit::DocumentMut::new(),
            Some(text) => text
                .parse::<toml_edit::DocumentMut>()
                .map_err(|_| ConfigWriteError::InvalidToml)?,
        };
        doc[key] = value;
        let has_key = document_has_api_key(&doc);
        write_config_atomic_unlocked(path, &doc.to_string(), has_key)
            .map_err(|err| ConfigWriteError::Io(err.to_string()))
    })
}

pub fn read_startup_model(path: &Path) -> Result<String, ConfigWriteError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DEFAULT_MODEL.to_string());
        }
        Err(err) => return Err(ConfigWriteError::Io(err.to_string())),
    };
    let doc = ConfigDocument::parse(Some(&text)).map_err(|_| ConfigWriteError::InvalidToml)?;
    Ok(doc
        .top_level_text("model")
        .unwrap_or(DEFAULT_MODEL)
        .to_owned())
}

fn document_has_api_key(doc: &toml_edit::DocumentMut) -> bool {
    table_has_api_key(doc.as_table())
}

fn table_has_api_key(table: &toml_edit::Table) -> bool {
    table
        .iter()
        .any(|(key, item)| key == "api_key" || item_has_api_key(item))
}

fn item_has_api_key(item: &toml_edit::Item) -> bool {
    if let Some(table) = item.as_table() {
        return table_has_api_key(table);
    }
    if let Some(tables) = item.as_array_of_tables() {
        return tables.iter().any(table_has_api_key);
    }
    if let Some(array) = item.as_array() {
        return array.iter().any(value_has_api_key);
    }
    if let Some(table) = item.as_inline_table() {
        return inline_table_has_api_key(table);
    }
    false
}

fn inline_table_has_api_key(table: &toml_edit::InlineTable) -> bool {
    table
        .iter()
        .any(|(key, value)| key == "api_key" || value_has_api_key(value))
}

fn value_has_api_key(value: &toml_edit::Value) -> bool {
    if let Some(table) = value.as_inline_table() {
        return inline_table_has_api_key(table);
    }
    if let Some(array) = value.as_array() {
        return array.iter().any(value_has_api_key);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::super::load_provider_catalog;
    use super::{
        add_mcp_server, read_startup_model, write_config_atomic, write_follow_up_behavior,
        write_model_thinking_level, write_skills_disabled, write_small_model,
        write_top_level_string, write_top_level_u8, write_worktree_clone_deps, write_worktree_mode,
        ConfigWriteError, FollowUpBehavior, WorktreePreference,
    };
    use protocol::ThinkingLevel;

    #[test]
    fn empty_setup_mcp_server_preserves_config_and_rejects_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "# keep\nmodel = 'demo'\n[mcp_servers.old]\ncommand = 'old'\n",
        )
        .unwrap();
        add_mcp_server(&path, "docs", "https://example.com/mcp").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep"));
        let doc: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(doc["model"].as_str(), Some("demo"));
        assert_eq!(doc["mcp_servers"]["old"]["command"].as_str(), Some("old"));
        assert_eq!(
            doc["mcp_servers"]["docs"]["url"].as_str(),
            Some("https://example.com/mcp")
        );
        assert!(add_mcp_server(&path, "docs", "https://other.example.com").is_err());
        assert!(add_mcp_server(&path, "bad", "not a URL").is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), text);
    }

    #[test]
    fn write_follow_up_behavior_roundtrip_preserves_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "model = \"gpt-5\"\n").unwrap();
        write_follow_up_behavior(&path, FollowUpBehavior::Steer).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("model = \"gpt-5\""));
        assert!(text.contains("follow_up_behavior = \"steer\""));
        write_follow_up_behavior(&path, FollowUpBehavior::Queue).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("follow_up_behavior = \"queue\""));
    }

    #[test]
    fn write_model_thinking_level_updates_named_provider_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = r#"
provider = "xisoft"
model = "instruct_model"

[[providers]]
id = "xisoft"
api_key = "secret"
base_url = "http://example.invalid/v1"

[[providers.models]]
id = "instruct_model"
name = "Qwen"
reasoning = true
thinking_level = "medium"

[providers.models.thinking_level_map]
off = "none"
medium = "medium"
high = "high"

[[providers.models]]
id = "other"
reasoning = true
thinking_level = "low"

[providers.models.thinking_level_map]
low = "low"

[[providers]]
id = "other-host"
api_key = "other"
base_url = "http://other.invalid/v1"

[[providers.models]]
id = "instruct_model"
reasoning = true
thinking_level = "low"

[providers.models.thinking_level_map]
low = "low"
high = "high"
"#;
        std::fs::write(&path, original).unwrap();
        write_model_thinking_level(
            &path,
            "xisoft",
            "instruct_model",
            protocol::ThinkingLevel::High,
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("provider = \"xisoft\""));
        assert!(text.contains("model = \"instruct_model\""));
        assert!(text.contains("api_key = \"secret\""));
        assert!(text.contains("name = \"Qwen\""));
        assert!(text.contains("off = \"none\""));
        let catalog = load_provider_catalog(Some(&text), "instruct_model").unwrap();
        let xisoft = catalog
            .providers
            .iter()
            .find(|provider| provider.route_name == "xisoft")
            .unwrap();
        assert_eq!(
            xisoft
                .models
                .iter()
                .find(|model| model.id == "instruct_model")
                .unwrap()
                .startup_thinking,
            Some(protocol::ThinkingLevel::High)
        );
        assert_eq!(
            xisoft
                .models
                .iter()
                .find(|model| model.id == "other")
                .unwrap()
                .startup_thinking,
            Some(protocol::ThinkingLevel::Low)
        );
        let other = catalog
            .providers
            .iter()
            .find(|provider| provider.route_name == "other-host")
            .unwrap();
        assert_eq!(
            other.models[0].startup_thinking,
            Some(protocol::ThinkingLevel::Low)
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn write_model_thinking_level_updates_implicit_models_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
model = "gpt-5"
api_key = "k"

[[models]]
id = "gpt-5"
reasoning = true
thinking_level = "low"
thinking_level_map = { low = "low", high = "high" }

[[models]]
id = "gpt-5-mini"
reasoning = true
thinking_level = "medium"
thinking_level_map = { medium = "medium", high = "high" }

[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1"
api_key = "named"

[[providers.models]]
id = "gpt-5"
reasoning = true
thinking_level = "low"
thinking_level_map = { low = "low", high = "high" }
"#,
        )
        .unwrap();
        write_model_thinking_level(&path, "default", "gpt-5", protocol::ThinkingLevel::High)
            .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let catalog = load_provider_catalog(Some(&text), "gpt-5").unwrap();
        let implicit = catalog
            .providers
            .iter()
            .find(|provider| provider.route_name == "default")
            .unwrap();
        assert_eq!(
            implicit
                .models
                .iter()
                .find(|model| model.id == "gpt-5")
                .unwrap()
                .startup_thinking,
            Some(protocol::ThinkingLevel::High)
        );
        assert_eq!(
            implicit
                .models
                .iter()
                .find(|model| model.id == "gpt-5-mini")
                .unwrap()
                .startup_thinking,
            Some(protocol::ThinkingLevel::Medium)
        );
        let named = catalog
            .providers
            .iter()
            .find(|provider| provider.route_name == "openai")
            .unwrap();
        assert_eq!(
            named.models[0].startup_thinking,
            Some(protocol::ThinkingLevel::Low)
        );
    }

    #[test]
    fn write_model_thinking_level_updates_inline_provider_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = r#"
# Keep the startup selection and the other providers unchanged.
provider = "named"
model = "m"
auth = "none"
models = [{ id = "m", reasoning = true, thinking_level = "low", thinking_level_map = { low = "low", high = "high" } }]
providers = [
    { id = "named", base_url = "https://named.example/v1", auth = "none", api_key = "secret", models = [{ id = "m", name = "Named model", context_window = 123000, reasoning = true, thinking_level = "low", thinking_level_map = { low = "low", high = "high" } }, { id = "other", reasoning = true, thinking_level = "low", thinking_level_map = { low = "low", high = "high" } }] },
    { id = "other-host", base_url = "https://other.example/v1", auth = "none", models = [{ id = "m", reasoning = true, thinking_level = "low", thinking_level_map = { low = "low", high = "high" } }] },
]
"#;
        std::fs::write(&path, original).unwrap();
        write_model_thinking_level(&path, "named", "m", ThinkingLevel::High).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# Keep the startup selection"));
        let doc: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(doc["provider"].as_str(), Some("named"));
        assert_eq!(doc["model"].as_str(), Some("m"));
        let catalog = load_provider_catalog(Some(&text), "m").unwrap();
        let levels: Vec<_> = catalog
            .providers
            .iter()
            .flat_map(|provider| {
                provider.models.iter().map(|model| {
                    (
                        provider.route_name.as_str(),
                        model.id.as_str(),
                        model.startup_thinking,
                    )
                })
            })
            .collect();
        assert_eq!(
            levels,
            vec![
                ("default", "m", Some(ThinkingLevel::Low)),
                ("named", "m", Some(ThinkingLevel::High)),
                ("named", "other", Some(ThinkingLevel::Low)),
                ("other-host", "m", Some(ThinkingLevel::Low)),
            ]
        );
        let named = &catalog.providers[1];
        assert_eq!(named.api_key.as_deref(), Some("secret"));
        assert_eq!(named.models[0].name, "Named model");
        assert_eq!(named.models[0].context_window, Some(123000));
        assert_eq!(named.models[0].thinking_map[&ThinkingLevel::Low], "low");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn write_model_thinking_level_skips_unrelated_invalid_inline_models() {
        let cases = [
            (
                "default",
                r#"auth = "none"
models = [false, { id = "m", reasoning = true, thinking_level = "low", thinking_level_map = { low = "low", high = "high" } }, false]
"#,
            ),
            (
                "test",
                r#"[[providers]]
id = "test"
base_url = "https://example.invalid/v1"
auth = "none"
models = [false, { id = "m", reasoning = true, thinking_level = "low", thinking_level_map = { low = "low", high = "high" } }, false]
"#,
            ),
            (
                "test",
                r#"providers = [false, { id = "test", base_url = "https://example.invalid/v1", auth = "none", models = [false, { id = "m", reasoning = true, thinking_level = "low", thinking_level_map = { low = "low", high = "high" } }, false] }]
"#,
            ),
        ];
        for (route, original) in cases {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            let before = load_provider_catalog(Some(original), "m").unwrap();
            assert_eq!(before.providers[0].route_name, route);
            assert_eq!(before.providers[0].models.len(), 1);
            assert_eq!(before.providers[0].models[0].id, "m");
            std::fs::write(&path, original).unwrap();
            write_model_thinking_level(&path, route, "m", ThinkingLevel::High).unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            let after = load_provider_catalog(Some(&text), "m").unwrap();
            assert_eq!(
                after.providers[0].models[0].startup_thinking,
                Some(ThinkingLevel::High)
            );
            let doc: toml::Value = toml::from_str(&text).unwrap();
            let models = if route == "default" {
                &doc["models"]
            } else {
                let provider_index = if doc["providers"][0].is_bool() { 1 } else { 0 };
                &doc["providers"][provider_index]["models"]
            };
            assert_eq!(models[0].as_bool(), Some(false));
            assert_eq!(models[2].as_bool(), Some(false));
            assert_eq!(
                write_model_thinking_level(&path, route, "missing", ThinkingLevel::High),
                Err(ConfigWriteError::ModelNotInConfig)
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
    }

    #[test]
    fn write_model_thinking_level_missing_row_leaves_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "model = \"gpt-5\"\n";
        std::fs::write(&path, original).unwrap();
        let err =
            write_model_thinking_level(&path, "default", "gpt-5", protocol::ThinkingLevel::High)
                .unwrap_err();
        assert_eq!(err, ConfigWriteError::ModelNotInConfig);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        let missing = dir.path().join("absent.toml");
        let err = write_model_thinking_level(
            &missing,
            "xisoft",
            "instruct_model",
            protocol::ThinkingLevel::High,
        )
        .unwrap_err();
        assert_eq!(err, ConfigWriteError::ModelNotInConfig);
        assert!(!missing.exists());
    }

    #[test]
    fn settings_write_theme_preserves_other_keys() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "model = \"gpt-5\"\napi_key = \"secret\"\n").unwrap();
        write_top_level_string(&path, "theme", "terminal").unwrap();
        write_top_level_string(&path, "run_edit_cards", "collapsed").unwrap();
        write_top_level_u8(&path, "auto_compact_threshold_percent", 90).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("model = \"gpt-5\""));
        assert!(text.contains("api_key = \"secret\""));
        assert!(text.contains("theme = \"terminal\""));
        assert!(text.contains("run_edit_cards = \"collapsed\""));
        assert!(text.contains("auto_compact_threshold_percent = 90"));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn settings_read_startup_model_defaults_and_rejects_bad_toml() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.toml");
        assert_eq!(read_startup_model(&missing).unwrap(), "gpt-5");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "api_key = \"x\"\n").unwrap();
        assert_eq!(read_startup_model(&path).unwrap(), "gpt-5");
        std::fs::write(&path, "model = \"gpt-5-mini\"\n").unwrap();
        assert_eq!(read_startup_model(&path).unwrap(), "gpt-5-mini");
        std::fs::write(&path, "model = [\n").unwrap();
        assert_eq!(
            read_startup_model(&path),
            Err(ConfigWriteError::InvalidToml)
        );
    }

    #[test]
    fn provider_catalog_nested_api_key_keeps_mode_0600() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[[providers]]\nid = \"openai\"\napi_key = \"secret\"\n",
        )
        .unwrap();
        write_top_level_string(&path, "theme", "terminal").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("theme = \"terminal\""));
        assert!(text.contains("api_key = \"secret\""));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn write_config_atomic_creates_0600_without_leftover_tmp() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        write_config_atomic(&path, "api_key = \"sk-test\"\n", true).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "api_key = \"sk-test\"\n"
        );
        #[cfg(unix)]
        {
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let leftover: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp"))
            .collect();
        assert!(leftover.is_empty(), "leftover tmp files: {leftover:?}");
    }

    #[test]
    fn concurrent_read_modify_writes_preserve_both_updates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "model = \"gpt-5\"\n").unwrap();

        let p1 = path.clone();
        let p2 = path.clone();
        let t1 = std::thread::spawn(move || {
            for i in 0..10 {
                write_skills_disabled(&p1, &format!("skill-{i}"), false).unwrap();
            }
        });
        let t2 = std::thread::spawn(move || {
            for i in 0..10 {
                let behavior = if i % 2 == 0 {
                    FollowUpBehavior::Steer
                } else {
                    FollowUpBehavior::Queue
                };
                write_follow_up_behavior(&p2, behavior).unwrap();
            }
        });
        t1.join().unwrap();
        t2.join().unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        let doc: toml_edit::DocumentMut = text.parse().unwrap();
        assert_eq!(doc["follow_up_behavior"].as_str(), Some("queue"));
        let disabled = doc["skills"]["disabled"].as_array().unwrap();
        assert_eq!(disabled.len(), 10, "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn write_worktree_settings_roundtrip_preserves_keys_and_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "model = \"gpt-5\"\napi_key = \"secret\"\n").unwrap();
        write_worktree_mode(&path, WorktreePreference::Always).unwrap();
        write_worktree_clone_deps(&path, false).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("model = \"gpt-5\""), "{text}");
        assert!(text.contains("api_key = \"secret\""), "{text}");
        assert!(text.contains("[worktree]"), "{text}");
        assert!(text.contains("mode = \"always\""), "{text}");
        assert!(text.contains("clone_deps = false"), "{text}");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        write_worktree_mode(&path, WorktreePreference::Ask).unwrap();
        write_worktree_clone_deps(&path, true).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("mode = \"ask\""), "{text}");
        assert!(text.contains("clone_deps = true"), "{text}");
    }

    #[test]
    fn write_small_model_sets_updates_clears_and_preserves_config() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.toml");
        write_small_model(&missing, None).unwrap();
        assert!(
            !missing.exists(),
            "clearing missing config must not create a file"
        );

        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "# keep comment\nprovider = \"main\"\nmodel = \"main-model\"\n\n[[providers]]\nid = \"main\"\napi = \"chat_completions\"\nbase_url = \"https://example.com/v1\"\napi_key = \"secret\"\nmodels = [{ id = \"main-model\" }]\n\n[[providers]]\nid = \"ollama\"\napi = \"chat_completions\"\nbase_url = \"http://127.0.0.1:11434/v1\"\nauth = \"none\"\nmodels = [{ id = \"qwen3:8b\" }]\n\n[small_model]\nprovider = \"old\"\nmodel = \"old-model\"\nextra_bad = true\n",
        )
        .unwrap();

        write_small_model(&path, Some(("ollama", "qwen3:8b"))).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep comment"), "{text}");
        assert!(text.contains("model = \"main-model\""), "{text}");
        assert!(!text.contains("extra_bad"), "{text}");
        #[cfg(unix)]
        {
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let loaded = super::super::load_config_from_path(
            &super::super::test_support::settings_cli(),
            &super::super::EnvSnapshot::default(),
            &path,
        )
        .unwrap();
        assert!(
            loaded.catalog.warnings.is_empty(),
            "{:?}",
            loaded.catalog.warnings
        );
        assert!(matches!(
            loaded.small_model,
            Some(ref route) if route.route_name == "ollama" && route.model_id == "qwen3:8b"
        ));

        write_small_model(&path, None).unwrap();
        let cleared_text = std::fs::read_to_string(&path).unwrap();
        assert!(!cleared_text.contains("[small_model]"), "{cleared_text}");
        assert!(
            cleared_text.contains("model = \"main-model\""),
            "{cleared_text}"
        );
        let cleared = super::super::load_config_from_path(
            &super::super::test_support::settings_cli(),
            &super::super::EnvSnapshot::default(),
            &path,
        )
        .unwrap();
        assert!(cleared.small_model.is_none());

        write_small_model(&path, Some(("", "qwen3:8b"))).unwrap();
        let default_text = std::fs::read_to_string(&path).unwrap();
        let doc: toml_edit::DocumentMut = default_text.parse().unwrap();
        assert_eq!(doc["small_model"]["provider"].as_str(), Some("default"));
        assert_eq!(doc["small_model"]["model"].as_str(), Some("qwen3:8b"));
        assert_eq!(
            write_small_model(&path, Some(("ollama", "  "))),
            Err(ConfigWriteError::ModelNotInConfig)
        );
    }
}
