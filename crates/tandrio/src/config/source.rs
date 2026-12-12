use std::collections::{btree_map::Entry, BTreeMap};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::Arc;

use protocol::{AuthScheme, PromptCacheOverrides};
use shell::{
    definition_fingerprint, ConfigRef, ConfigSourceRef, CredentialRef, ProviderOrigin,
    ReloadConfigError,
};
use toml_edit::{ImDocument, InlineTable, Item, Table, Value};

use crate::cli::Cli;

use super::mcp_servers::recovery_value;
use super::prompt_cache::merge_cache_overrides;
use super::providers::{resolve_provider_headers_with_key, CatalogFile};
use super::{merge_headers, ConfigDocument, EnvSnapshot, ProviderCatalog};

#[cfg(test)]
pub(crate) type ConfigReader = dyn Fn(&Path) -> std::io::Result<String> + Send + Sync;

/// File snapshots shared by the references in one recovery attempt.
#[derive(Default)]
pub(crate) struct RecoveryConfigFiles {
    documents: BTreeMap<PathBuf, ConfigDocument>,
    #[cfg(test)]
    read_config: Option<Arc<ConfigReader>>,
}

impl RecoveryConfigFiles {
    #[cfg(test)]
    pub(crate) fn with_reader(read_config: Arc<ConfigReader>) -> Self {
        Self {
            read_config: Some(read_config),
            ..Self::default()
        }
    }

    pub(crate) fn document(
        &mut self,
        source: &ConfigSourceRef,
    ) -> Result<&ConfigDocument, ReloadConfigError> {
        let path = match source {
            ConfigSourceRef::File { path } => path,
            ConfigSourceRef::Ephemeral => return Err(ReloadConfigError::EphemeralConfig),
            ConfigSourceRef::Builtin { .. } => return Err(ReloadConfigError::ConfigChanged),
        };
        Ok(match self.documents.entry(path.clone()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                #[cfg(not(test))]
                let text = std::fs::read_to_string(path);
                #[cfg(test)]
                let text = match &self.read_config {
                    Some(read) => read(path),
                    None => std::fs::read_to_string(path),
                };
                let text = text.map_err(|_| ReloadConfigError::SourceMissing)?;
                let document = ConfigDocument::parse(Some(&text))
                    .map_err(|_| ReloadConfigError::ConfigChanged)?;
                entry.insert(document)
            }
        })
    }
}

#[derive(Default)]
pub(crate) struct ProviderRequest {
    pub(crate) base_url: Option<String>,
    pub(crate) api_key: Option<String>,
    pub(crate) models_url: Option<String>,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) query_params: Vec<(String, String)>,
    pub(crate) models_inherit_request_config: bool,
    pub(crate) prompt_cache_overrides: PromptCacheOverrides,
}

/// Locate, verify, and decode the definitions selected from one document.
pub(crate) struct ConfigSources<'a> {
    doc: &'a ConfigDocument,
}

impl<'a> ConfigSources<'a> {
    pub(crate) fn new(doc: &'a ConfigDocument) -> Self {
        Self { doc }
    }

    pub(crate) fn provider_origins(
        &self,
        path: Option<&Path>,
        catalog: &ProviderCatalog,
        env: &EnvSnapshot,
        cli: &Cli,
    ) -> BTreeMap<String, ProviderOrigin> {
        let Some((path, projection)) =
            path.and_then(|path| Some((path, self.doc.catalog_projection().ok()?)))
        else {
            return Self::ephemeral_provider_origins(catalog);
        };
        let doc = self.doc.source();
        catalog
            .providers
            .iter()
            .map(|provider| {
                let id = &provider.route_name;
                let origin = if id == "default" && process_base_url_override(cli, env) {
                    None
                } else {
                    provider_view(doc, id, projection.file.provider_source_index(id)).and_then(
                        |view| {
                            let definition = view.definition(doc.raw())?;
                            let config_ref = file_ref(path, format!("provider:{id}"), &definition);
                            let credential_refs = if id == "default" {
                                implicit_credentials(doc, env, provider.auth, &config_ref)
                            } else {
                                named_credentials(view, provider.auth, &config_ref)
                            };
                            Some(ProviderOrigin {
                                config_ref,
                                credential_refs,
                            })
                        },
                    )
                };
                (
                    id.clone(),
                    origin.unwrap_or_else(|| ephemeral_provider(id, provider.auth)),
                )
            })
            .collect()
    }

    pub(crate) fn ephemeral_provider_origins(
        catalog: &ProviderCatalog,
    ) -> BTreeMap<String, ProviderOrigin> {
        catalog
            .providers
            .iter()
            .map(|provider| {
                let id = &provider.route_name;
                (id.clone(), ephemeral_provider(id, provider.auth))
            })
            .collect()
    }

    pub(crate) fn mcp_origin(&self, path: &Path, name: &str) -> Option<ConfigRef> {
        let doc = self.doc.source();
        let definition = mcp_definition(doc.raw(), doc, name)?;
        Some(file_ref(path, format!("mcp:{name}"), &definition))
    }

    pub(crate) fn verify(&self, reference: &ConfigRef) -> Result<(), ReloadConfigError> {
        let doc = self.doc.source();
        let (kind, id) = reference
            .selector
            .split_once(':')
            .ok_or(ReloadConfigError::ConfigChanged)?;
        let definition = match kind {
            "provider" => self.provider(id)?.0.definition(doc.raw()),
            "mcp" => mcp_definition(doc.raw(), doc, id),
            _ => None,
        }
        .ok_or(ReloadConfigError::ConfigChanged)?;
        if definition_fingerprint(&definition) == reference.revision {
            Ok(())
        } else {
            Err(ReloadConfigError::ConfigChanged)
        }
    }

    pub(crate) fn provider_request(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> Result<ProviderRequest, ReloadConfigError> {
        let (view, source) = self.provider(provider_id)?;
        let legacy_extra = view_map_with_mode(view, "extra_headers", false)?;
        let legacy_env = view_map_with_mode(view, "env_http_headers", false)?;
        let provider_map = view_map_with_mode(view, "headers", true)?;
        let provider_headers =
            resolve_provider_headers_with_key(&legacy_extra, &legacy_env, &provider_map)
                .map_err(|_| ReloadConfigError::ConfigChanged)?;
        let (provider_cache, models, raw_count) = source
            .parsed_models_for(provider_id, model_id)
            .ok_or(ReloadConfigError::ConfigChanged)?;
        if raw_count > 0 && models.is_empty() {
            return Err(ReloadConfigError::ConfigChanged);
        }
        let model_discovery = view_bool(view, "model_discovery").unwrap_or(true);
        let (model_headers, prompt_cache_overrides) =
            match models.iter().find(|model| model.id == model_id) {
                Some(model) => (
                    model.headers.as_slice(),
                    merge_cache_overrides(&provider_cache, &model.prompt_cache_overrides),
                ),
                None if provider_id == "default" || model_discovery => (&[][..], provider_cache),
                None => return Err(ReloadConfigError::ConfigChanged),
            };
        Ok(ProviderRequest {
            base_url: view_str(view, "base_url"),
            api_key: view_str(view, "api_key"),
            models_url: view_str(view, "models_url"),
            headers: merge_headers(&provider_headers, model_headers),
            query_params: view_map(view, "query_params").into_iter().collect(),
            models_inherit_request_config: view_bool(view, "models_inherit_request_config")
                .unwrap_or(false),
            prompt_cache_overrides,
        })
    }

    pub(crate) fn provider_api_key(
        &self,
        provider_id: &str,
    ) -> Result<Option<String>, ReloadConfigError> {
        let (view, _) = self.provider(provider_id)?;
        Ok(view_str(view, "api_key"))
    }

    pub(crate) fn mcp_value(&self, name: &str) -> Result<toml::Value, ReloadConfigError> {
        let item = self
            .doc
            .source()
            .get("mcp_servers")
            .and_then(Item::as_table_like)
            .and_then(|servers| servers.get(name))
            .ok_or(ReloadConfigError::ConfigChanged)?;
        recovery_value(item)
    }

    fn provider(&self, id: &str) -> Result<(ProviderView<'a>, &'a CatalogFile), ReloadConfigError> {
        let catalog = &self
            .doc
            .catalog_projection()
            .map_err(|_| ReloadConfigError::ConfigChanged)?
            .file;
        let view = provider_view(self.doc.source(), id, catalog.provider_source_index(id))
            .ok_or(ReloadConfigError::ConfigChanged)?;
        Ok((view, catalog))
    }
}

fn file_ref(path: &Path, selector: String, definition: &str) -> ConfigRef {
    ConfigRef {
        source: ConfigSourceRef::File {
            path: path.to_path_buf(),
        },
        selector,
        revision: definition_fingerprint(definition),
    }
}

/// Top-level keys that build the implicit `default` provider.
const TOP_LEVEL_DEFINITION_KEYS: &[&str] = &[
    "supports_prompt_cache_key",
    "shared_prompt_cache",
    "supports_prompt_cache_breakpoints",
    "prompt_cache_key",
    "prompt_cache_session_header",
    "prompt_cache_mode",
    "prompt_cache_ttl",
    "prompt_cache_breakpoint",
    "api",
    "base_url",
    "api_key",
    "auth_scheme",
    "headers",
    "extra_headers",
    "query_params",
    "env_http_headers",
    "model_discovery",
    "models_url",
    "models_inherit_request_config",
    "include_stream_options",
    "models",
    "context_window",
    "max_completion_tokens",
    "model",
    "provider",
];

fn process_base_url_override(cli: &Cli, env: &EnvSnapshot) -> bool {
    let cli_set = cli
        .base_url
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());
    let env_set = env
        .base_url
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());
    cli_set || env_set
}

fn ephemeral_provider(route_name: &str, auth: AuthScheme) -> ProviderOrigin {
    ProviderOrigin {
        config_ref: ConfigRef {
            source: ConfigSourceRef::Ephemeral,
            selector: format!("provider:{route_name}"),
            revision: definition_fingerprint(""),
        },
        credential_refs: missing_credentials(auth),
    }
}

fn missing_credentials(auth: AuthScheme) -> Vec<CredentialRef> {
    if auth == AuthScheme::None {
        Vec::new()
    } else {
        vec![CredentialRef::Unavailable]
    }
}

fn config_entry(reference: &ConfigRef) -> CredentialRef {
    CredentialRef::ConfigEntry {
        source: reference.source.clone(),
        selector: reference.selector.clone(),
        revision: reference.revision.clone(),
    }
}

fn implicit_credentials(
    doc: &ImDocument<String>,
    env: &EnvSnapshot,
    auth: AuthScheme,
    reference: &ConfigRef,
) -> Vec<CredentialRef> {
    if auth == AuthScheme::None {
        return Vec::new();
    }
    let file_key = doc.get("api_key").and_then(nonempty_item_str).is_some();
    let env_key = env
        .api_key
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());
    let legacy = doc.get("providers").is_none();
    if legacy && env_key {
        return vec![CredentialRef::Env {
            name: "TANDRIO_API_KEY".to_string(),
        }];
    }
    if file_key {
        return vec![config_entry(reference)];
    }
    if env_key {
        return vec![CredentialRef::Env {
            name: "TANDRIO_API_KEY".to_string(),
        }];
    }
    vec![CredentialRef::Unavailable]
}

fn named_credentials(
    view: ProviderView<'_>,
    auth: AuthScheme,
    reference: &ConfigRef,
) -> Vec<CredentialRef> {
    if auth == AuthScheme::None {
        return Vec::new();
    }
    if view_str(view, "api_key").is_some() {
        return vec![config_entry(reference)];
    }
    if let Some(name) = view_str(view, "api_key_env") {
        return vec![CredentialRef::Env { name }];
    }
    vec![CredentialRef::Unavailable]
}

fn mcp_definition(text: &str, doc: &ImDocument<String>, name: &str) -> Option<String> {
    let parent = doc.get("mcp_servers")?;
    if let Some(servers) = parent.as_table() {
        let item = servers.get(name)?;
        let mut bounds = None;
        if let Some(key) = servers.key(name) {
            consider(&mut bounds, key.span());
        }
        extend_item(item, &mut bounds);
        return span_text(text, bounds).or_else(|| nonempty_rendered(&item.to_string()));
    }
    let servers = parent.as_inline_table()?;
    let value = servers.get(name)?;
    let mut bounds = None;
    if let Some(key) = servers.key(name) {
        consider(&mut bounds, key.span());
    }
    consider(&mut bounds, value.span());
    if let Some(nested) = value.as_inline_table() {
        extend_inline(nested, &mut bounds);
    }
    span_text(text, bounds).or_else(|| nonempty_rendered(&value.to_string()))
}

#[derive(Clone, Copy)]
enum ProviderView<'a> {
    Table(&'a Table),
    Inline(&'a InlineTable),
    Top(&'a ImDocument<String>),
}

impl ProviderView<'_> {
    fn definition(self, text: &str) -> Option<String> {
        match self {
            Self::Table(table) => table_definition(text, table),
            Self::Inline(table) => inline_definition(text, table),
            Self::Top(doc) => nonempty_rendered(&top_level_definition(text, doc)),
        }
    }
}

fn provider_view<'a>(
    doc: &'a ImDocument<String>,
    id: &str,
    source_index: Option<usize>,
) -> Option<ProviderView<'a>> {
    if id == "default" {
        return Some(ProviderView::Top(doc));
    }
    // The lenient catalog retains original array positions when skipping malformed entries.
    // Use its selected entry for the fingerprint, provider headers, and credentials.
    let index = source_index?;
    let providers = doc.get("providers")?;
    if let Some(tables) = providers.as_array_of_tables() {
        return tables.iter().nth(index).map(ProviderView::Table);
    }
    providers
        .as_array()?
        .get(index)?
        .as_inline_table()
        .map(ProviderView::Inline)
}

fn view_str(view: ProviderView<'_>, key: &str) -> Option<String> {
    let raw = match view {
        ProviderView::Table(table) => table.get(key).and_then(|item| item.as_str()),
        ProviderView::Inline(table) => table.get(key).and_then(|value| value.as_str()),
        ProviderView::Top(doc) => doc.get(key).and_then(|item| item.as_str()),
    };
    raw.map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn view_map(view: ProviderView<'_>, key: &str) -> BTreeMap<String, String> {
    view_map_with_mode(view, key, false).unwrap_or_default()
}

fn view_map_with_mode(
    view: ProviderView<'_>,
    key: &str,
    strict: bool,
) -> Result<BTreeMap<String, String>, ReloadConfigError> {
    match view {
        ProviderView::Table(table) => map_from_item(table.get(key), strict),
        ProviderView::Inline(table) => match table.get(key) {
            Some(value) => map_from_value(value, strict),
            None => Ok(BTreeMap::new()),
        },
        ProviderView::Top(doc) => map_from_item(doc.get(key), strict),
    }
}

fn view_bool(view: ProviderView<'_>, key: &str) -> Option<bool> {
    match view {
        ProviderView::Table(table) => table.get(key).and_then(Item::as_bool),
        ProviderView::Inline(table) => table.get(key).and_then(Value::as_bool),
        ProviderView::Top(doc) => doc.get(key).and_then(Item::as_bool),
    }
}

fn top_level_definition(text: &str, doc: &ImDocument<String>) -> String {
    let table = doc.as_table();
    let mut parts = Vec::new();
    for (key, item) in table.iter() {
        if !TOP_LEVEL_DEFINITION_KEYS.contains(&key) {
            continue;
        }
        let mut bounds = None;
        if let Some(key) = table.key(key) {
            consider(&mut bounds, key.span());
        }
        extend_item(item, &mut bounds);
        if let Some(slice) = span_text(text, bounds) {
            parts.push(slice);
        }
    }
    parts.concat()
}

fn table_definition(text: &str, table: &Table) -> Option<String> {
    let mut bounds = None;
    extend_table(table, &mut bounds);
    span_text(text, bounds).or_else(|| nonempty_rendered(&table.to_string()))
}

fn inline_definition(text: &str, table: &InlineTable) -> Option<String> {
    let mut bounds = None;
    extend_inline(table, &mut bounds);
    span_text(text, bounds).or_else(|| nonempty_rendered(&table.to_string()))
}

fn span_text(text: &str, bounds: Option<(usize, usize)>) -> Option<String> {
    let (start, end) = bounds?;
    text.get(start..end)
        .filter(|slice| !slice.is_empty())
        .map(str::to_string)
}

fn nonempty_rendered(rendered: &str) -> Option<String> {
    if rendered.is_empty() {
        None
    } else {
        Some(rendered.to_string())
    }
}

fn consider(bounds: &mut Option<(usize, usize)>, span: Option<std::ops::Range<usize>>) {
    let Some(span) = span else {
        return;
    };
    if span.start > span.end {
        return;
    }
    match bounds {
        Some((start, end)) => {
            if span.start < *start {
                *start = span.start;
            }
            if span.end > *end {
                *end = span.end;
            }
        }
        None => *bounds = Some((span.start, span.end)),
    }
}

fn extend_item(item: &Item, bounds: &mut Option<(usize, usize)>) {
    consider(bounds, item.span());
    if let Some(table) = item.as_table() {
        extend_table(table, bounds);
    } else if let Some(tables) = item.as_array_of_tables() {
        for table in tables.iter() {
            extend_table(table, bounds);
        }
    } else if let Some(array) = item.as_array() {
        for value in array.iter() {
            consider(bounds, value.span());
            if let Some(table) = value.as_inline_table() {
                extend_inline(table, bounds);
            }
        }
    } else if let Some(table) = item.as_inline_table() {
        extend_inline(table, bounds);
    }
}

fn extend_table(table: &Table, bounds: &mut Option<(usize, usize)>) {
    consider(bounds, table.span());
    for (key, child) in table.iter() {
        if let Some(key) = table.key(key) {
            consider(bounds, key.span());
        }
        extend_item(child, bounds);
    }
}

fn extend_inline(table: &InlineTable, bounds: &mut Option<(usize, usize)>) {
    consider(bounds, table.span());
    for (key, value) in table.iter() {
        if let Some(key) = table.key(key) {
            consider(bounds, key.span());
        }
        consider(bounds, value.span());
        if let Some(nested) = value.as_inline_table() {
            extend_inline(nested, bounds);
        }
    }
}

fn nonempty_item_str(item: &Item) -> Option<String> {
    item.as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn map_from_item(
    item: Option<&Item>,
    strict: bool,
) -> Result<BTreeMap<String, String>, ReloadConfigError> {
    let Some(item) = item else {
        return Ok(BTreeMap::new());
    };
    if let Some(table) = item.as_inline_table() {
        return map_from_inline(table, strict);
    }
    if let Some(table) = item.as_table() {
        return collect_string_entries(table.iter().map(|(k, v)| (k, v.as_str())), strict);
    }
    if strict {
        Err(ReloadConfigError::ConfigChanged)
    } else {
        Ok(BTreeMap::new())
    }
}

fn map_from_value(
    value: &Value,
    strict: bool,
) -> Result<BTreeMap<String, String>, ReloadConfigError> {
    match value.as_inline_table() {
        Some(table) => map_from_inline(table, strict),
        None if strict => Err(ReloadConfigError::ConfigChanged),
        None => Ok(BTreeMap::new()),
    }
}

fn map_from_inline(
    table: &InlineTable,
    strict: bool,
) -> Result<BTreeMap<String, String>, ReloadConfigError> {
    collect_string_entries(table.iter().map(|(k, v)| (k, v.as_str())), strict)
}

fn collect_string_entries<'a>(
    entries: impl Iterator<Item = (&'a str, Option<&'a str>)>,
    strict: bool,
) -> Result<BTreeMap<String, String>, ReloadConfigError> {
    let mut pairs = BTreeMap::new();
    for (key, value) in entries {
        match value {
            Some(text) => {
                pairs.insert(key.to_string(), text.to_string());
            }
            None if strict => return Err(ReloadConfigError::ConfigChanged),
            None => {}
        }
    }
    Ok(pairs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{load_config_from_path, parse_one_mcp_server, test_support::settings_cli};

    #[test]
    fn source_revisions_match_the_legacy_loader() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let file = ConfigSourceRef::File { path: path.clone() };
        let cli = settings_cli();
        let env = EnvSnapshot::default();

        let implicit = "auth_scheme = \"none\"";
        std::fs::write(&path, implicit).unwrap();
        let cfg = load_config_from_path(&cli, &env, &path).unwrap();
        assert_eq!(
            cfg.subagent_origins().providers["default"].config_ref,
            ConfigRef {
                source: file.clone(),
                selector: "provider:default".into(),
                revision: "3b4c5bc37be39510eeebd91933347204ceb742388db3dbeb0ae77e29ac9823f7".into(),
            }
        );

        let array_provider = r#"[[providers]]
id = "probe"
base_url = "https://example.invalid/v1"
auth_scheme = "none"

[[providers.models]]
id = "probe-model""#;
        let table_mcp = "[mcp_servers.probe]\ncommand = \"mcp-recovery-probe\"";
        let inline_provider = r#"{ id = "probe", base_url = "https://example.invalid/v1", auth_scheme = "none", models = [{ id = "probe-model" }] }"#;
        let inline_mcp = r#"probe = { command = "mcp-recovery-probe" }"#;
        for (text, provider_fragment, mcp_fragment, provider_revision, mcp_revision) in [
            (
                format!("[[providers]]\nid = \"probe\"\napi = 0\n\n{array_provider}\n\n{table_mcp}\n"),
                array_provider,
                table_mcp,
                "60daffaedfc3c8f69d21f4bce74eb60636e0fc7b58a438dedf3d74a63bb31b9e",
                "4090452d6f24536e4f57bdb0a5173d84240d06ded9a1ed71c21807c4b0c1a5a6",
            ),
            (
                format!("providers = [{{ id = \"probe\", api = 0 }}, {inline_provider}]\nmcp_servers = {{ {inline_mcp} }}\n"),
                inline_provider,
                inline_mcp,
                "d93ee1129bd967eb53220d80a335d0917c69645cd6dff9d5a1085f7ea8dbe0cb",
                "5ebe5a71b0fed7471761ebd9327159b0231109056441d42f7b0be6d6951d6460",
            ),
        ] {
            std::fs::write(&path, &text).unwrap();
            let cfg = load_config_from_path(&cli, &env, &path).unwrap();
            let provider = &cfg.subagent_origins().providers["probe"].config_ref;
            let mcp = &cfg.subagent_origins().mcp["probe"];
            assert_eq!(provider.selector, "provider:probe");
            assert_eq!(mcp.selector, "mcp:probe");
            assert_eq!(provider.source, file);
            assert_eq!(mcp.source, file);
            assert_eq!(provider.revision, provider_revision);
            assert_eq!(mcp.revision, mcp_revision);

            let doc = ConfigDocument::parse(Some(&text)).unwrap();
            let sources = ConfigSources::new(&doc);
            let (view, _) = sources.provider("probe").unwrap();
            assert_eq!(view.definition(doc.source().raw()).as_deref(), Some(provider_fragment));
            assert_eq!(mcp_definition(doc.source().raw(), doc.source(), "probe").as_deref(), Some(mcp_fragment));
            sources.verify(provider).unwrap();
            sources.verify(mcp).unwrap();
        }
    }

    #[test]
    fn selected_mcp_value_ignores_unrelated_toml_and_preserves_legacy_table_body() {
        for servers in [
            r#"
[mcp_servers.probe]
command = 'mcp-recovery-probe'
args = ['original']
env.KEPT = 'visible'

[mcp_servers.probe.headers]
Ignored = 'nested table'
"#,
            "mcp_servers = { probe = { command = 'mcp-recovery-probe', args = ['original'], env.KEPT = 'visible' } }\n",
        ] {
            let text = format!("{servers}\n[unrelated]\n'$__toml_private_datetime' = 'invalid date'\n");
            let doc = ConfigDocument::parse(Some(&text)).unwrap();
            assert!(doc.values().is_err());
            let sources = ConfigSources::new(&doc);
            let origin = sources.mcp_origin(Path::new("config.toml"), "probe").unwrap();
            sources.verify(&origin).unwrap();
            let server = parse_one_mcp_server("probe", sources.mcp_value("probe").unwrap(), None).unwrap();
            assert_eq!(server.command.as_deref(), Some("mcp-recovery-probe"));
            assert_eq!(server.args, ["original"]);
            assert_eq!(server.env, BTreeMap::from([("KEPT".into(), "visible".into())]));
            assert!(server.headers.is_empty());
        }
    }

    #[test]
    fn provider_request_preserves_header_and_model_validation() {
        let valid_text = r#"
[[providers]]
id = "p"
api = "chat_completions"
base_url = "https://p.example/v1"
auth_scheme = "none"
headers = { "X-Ok" = "1" }
[[providers.models]]
id = "m1"
"#;
        let doc = ConfigDocument::parse(Some(valid_text)).unwrap();
        assert_eq!(
            ConfigSources::new(&doc)
                .provider_request("p", "m1")
                .map(|request| request.headers)
                .unwrap(),
            vec![("X-Ok".to_string(), "1".to_string())]
        );
        // Discovered/unlisted model inherits provider headers when model_discovery defaults to true.
        assert_eq!(
            ConfigSources::new(&doc)
                .provider_request("p", "discovered-model")
                .map(|request| request.headers)
                .unwrap(),
            vec![("X-Ok".to_string(), "1".to_string())]
        );
        // Unlisted named model with model_discovery = false maps to ConfigChanged.
        let closed_text = r#"
[[providers]]
id = "p"
api = "chat_completions"
base_url = "https://p.example/v1"
auth_scheme = "none"
model_discovery = false
headers = { "X-Ok" = "1" }
[[providers.models]]
id = "m1"
"#;
        let closed_doc = ConfigDocument::parse(Some(closed_text)).unwrap();
        assert_eq!(
            ConfigSources::new(&closed_doc)
                .provider_request("p", "missing-model")
                .map(|request| request.headers),
            Err(ReloadConfigError::ConfigChanged)
        );
        // All-invalid models on provider maps to ConfigChanged.
        let invalid_models_text = r#"
[[providers]]
id = "p"
api = "chat_completions"
base_url = "https://p.example/v1"
auth_scheme = "none"
headers = { "X-Ok" = "1" }
[[providers.models]]
id = "m1"
headers = { "bad model hdr" = "1" }
"#;
        let invalid_models_doc = ConfigDocument::parse(Some(invalid_models_text)).unwrap();
        assert_eq!(
            ConfigSources::new(&invalid_models_doc)
                .provider_request("p", "m1")
                .map(|request| request.headers),
            Err(ReloadConfigError::ConfigChanged)
        );
        // Missing named provider in CatalogFile maps to ConfigChanged.
        assert_eq!(
            ConfigSources::new(&doc)
                .provider_request("other", "m1")
                .map(|request| request.headers),
            Err(ReloadConfigError::ConfigChanged)
        );

        // Invalid header name on provider maps to ConfigChanged.
        let bad_name = r#"
[[providers]]
id = "p"
api = "chat_completions"
base_url = "https://p.example/v1"
auth_scheme = "none"
headers = { "bad name" = "1" }
[[providers.models]]
id = "m1"
"#;
        let doc_bad_name = ConfigDocument::parse(Some(bad_name)).unwrap();
        assert_eq!(
            ConfigSources::new(&doc_bad_name)
                .provider_request("p", "m1")
                .map(|request| request.headers),
            Err(ReloadConfigError::ConfigChanged)
        );

        // Non-string header value maps to ConfigChanged.
        let bad_val = r#"
[[providers]]
id = "p"
api = "chat_completions"
base_url = "https://p.example/v1"
auth_scheme = "none"
headers = { "X-Num" = 42 }
[[providers.models]]
id = "m1"
"#;
        let doc_bad_val = ConfigDocument::parse(Some(bad_val)).unwrap();
        assert_eq!(
            ConfigSources::new(&doc_bad_val)
                .provider_request("p", "m1")
                .map(|request| request.headers),
            Err(ReloadConfigError::ConfigChanged)
        );

        // Top-level default provider with non-table headers maps to ConfigChanged.
        let bad_top = r#"
api = "chat_completions"
base_url = "https://top.example/v1"
auth_scheme = "none"
headers = "not-a-table"
"#;
        let doc_bad_top = ConfigDocument::parse(Some(bad_top)).unwrap();
        assert_eq!(
            ConfigSources::new(&doc_bad_top)
                .provider_request("default", "gpt-5")
                .map(|request| request.headers),
            Err(ReloadConfigError::ConfigChanged)
        );
    }
}
