use std::sync::OnceLock;

use serde::de::DeserializeOwned;
use toml_edit::ImDocument;

use super::providers::{catalog_source, CatalogProjection};
use super::ConfigError;

/// One configuration snapshot, with source spans and lazy projections.
pub(crate) struct ConfigDocument {
    source: ImDocument<String>,
    values: OnceLock<Result<toml::Table, ConfigError>>,
    catalog: OnceLock<Result<CatalogProjection, ConfigError>>,
}

impl ConfigDocument {
    pub(crate) fn parse(text: Option<&str>) -> Result<Self, ConfigError> {
        let source = text
            .unwrap_or_default()
            .parse::<ImDocument<String>>()
            .map_err(|_| ConfigError::InvalidToml)?;
        Ok(Self {
            source,
            values: OnceLock::new(),
            catalog: OnceLock::new(),
        })
    }

    pub(crate) fn source(&self) -> &ImDocument<String> {
        &self.source
    }

    pub(crate) fn decode<T: DeserializeOwned>(&self) -> Result<T, ConfigError> {
        toml_edit::de::from_document(self.source.clone()).map_err(|_| ConfigError::InvalidToml)
    }

    pub(crate) fn top_level_text(&self, key: &str) -> Option<&str> {
        self.source
            .get(key)
            .and_then(toml_edit::Item::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    pub(crate) fn values(&self) -> Result<&toml::Table, ConfigError> {
        self.values
            .get_or_init(|| {
                // Preserve the legacy catalog's root classification before requiring a table.
                let root = self.decode::<toml::Value>()?;
                match root {
                    toml::Value::Table(table) => Ok(table),
                    _ => Err(ConfigError::InvalidToml),
                }
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    pub(crate) fn catalog_projection(&self) -> Result<&CatalogProjection, ConfigError> {
        self.catalog
            .get_or_init(|| catalog_source(self.values()?))
            .as_ref()
            .map_err(Clone::clone)
    }
}
