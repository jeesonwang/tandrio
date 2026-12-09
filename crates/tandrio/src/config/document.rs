use std::sync::OnceLock;

use toml_edit::ImDocument;

use super::providers::{catalog_source, CatalogProjection};
use super::ConfigError;

/// One configuration snapshot, with the source spans and its decoded values.
pub(crate) struct ConfigDocument {
    source: ImDocument<String>,
    values: toml::Table,
    catalog: OnceLock<Result<CatalogProjection, ConfigError>>,
}

impl ConfigDocument {
    pub(crate) fn parse(text: Option<&str>) -> Result<Self, ConfigError> {
        let source = text
            .unwrap_or_default()
            .parse::<ImDocument<String>>()
            .map_err(|_| ConfigError::InvalidToml)?;
        let values =
            toml_edit::de::from_document(source.clone()).map_err(|_| ConfigError::InvalidToml)?;
        Ok(Self {
            source,
            values,
            catalog: OnceLock::new(),
        })
    }

    pub(crate) fn source(&self) -> &ImDocument<String> {
        &self.source
    }

    pub(crate) fn values(&self) -> &toml::Table {
        &self.values
    }

    pub(crate) fn catalog_projection(&self) -> Result<&CatalogProjection, ConfigError> {
        self.catalog
            .get_or_init(|| catalog_source(&self.values))
            .as_ref()
            .map_err(Clone::clone)
    }
}
