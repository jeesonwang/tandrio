use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::de::DeserializeOwned;
use toml_edit::{ImDocument, InlineTable, Item, Table, Value};

use super::providers::{catalog_source, CatalogProjection};
use super::{sanitize_config_diagnostic, ConfigError, ConfigLocation, ConfigValueOrigin};

/// One configuration snapshot, with source spans and lazy projections.
pub(crate) struct ConfigDocument {
    source: ImDocument<String>,
    source_path: Option<PathBuf>,
    line_starts: Vec<usize>,
    values: OnceLock<Result<toml::Table, ConfigError>>,
    catalog: OnceLock<Result<CatalogProjection, ConfigError>>,
}

impl fmt::Debug for ConfigDocument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfigDocument")
            .field("source_path", &self.source_path)
            .finish_non_exhaustive()
    }
}

impl ConfigDocument {
    pub(crate) fn parse(text: Option<&str>) -> Result<Self, ConfigError> {
        Self::parse_with_path(text, None).map_err(ConfigError::into_legacy_root)
    }

    pub(crate) fn parse_with_path(
        text: Option<&str>,
        path: Option<&Path>,
    ) -> Result<Self, ConfigError> {
        let raw = text.unwrap_or_default();
        let line_starts = compute_line_starts(raw);
        let source = raw.parse::<ImDocument<String>>().map_err(|err| {
            let sanitized = if err.message().starts_with("invalid basic string") {
                "unterminated or invalid string. Check the closing double quote and escape sequences".to_owned()
            } else {
                sanitize_config_diagnostic(err.message())
            };
            let message = if sanitized.is_empty() {
                "malformed TOML syntax".to_string()
            } else {
                sanitized
            };
            // Syntax failures have no document yet. Only echo known field names.
            let key = err.span().and_then(|span| {
                let line = raw.get(..span.start)?.rsplit('\n').next()?;
                let key = line.split_once('=')?.0.trim();
                super::CONNECTION_KEYS.contains(&key).then_some(key)
            });
            let message = match key {
                Some(key @ ("api_key" | "api" | "base_url" | "models_url" | "auth")) => {
                    if err.span().is_some_and(|span| {
                        raw.get(..span.start).and_then(|prefix| prefix.rsplit('\n').next())
                            .and_then(|line| line.split_once('='))
                            .is_some_and(|(_, value)| value.trim().parse::<Value>().is_ok())
                    }) {
                        format!("unexpected text after {key}. Remove trailing text or start a comment with #")
                    } else {
                        format!("invalid {key}. Use a quoted string for {key}")
                    }
                }
                Some(key) => format!("{message} in field {key}"),
                None => message,
            };
            let detail = ConfigError::InvalidTomlDetail { message };
            match path {
                Some(path) => {
                    let (line, column) = match err.span() {
                        Some(span) => line_col_from_starts(raw, &line_starts, span.start),
                        None => (1, 1),
                    };
                    detail.with_origin(ConfigValueOrigin::File(ConfigLocation {
                        path: path.to_path_buf(),
                        line,
                        column,
                    }))
                }
                None => detail,
            }
        })?;
        Ok(Self {
            source,
            source_path: path.map(Path::to_path_buf),
            line_starts,
            values: OnceLock::new(),
            catalog: OnceLock::new(),
        })
    }

    pub(crate) fn source(&self) -> &ImDocument<String> {
        &self.source
    }

    pub(crate) fn source_path(&self) -> Option<&Path> {
        self.source_path.as_deref()
    }

    pub(crate) fn location_for_span(&self, span: Option<Range<usize>>) -> Option<ConfigLocation> {
        let path = self.source_path.as_ref()?;
        let (line, column) = match span {
            Some(span) => line_col_from_starts(self.source.raw(), &self.line_starts, span.start),
            None => (1, 1),
        };
        Some(ConfigLocation {
            path: path.clone(),
            line,
            column,
        })
    }

    pub(crate) fn field_location(&self, key_path: &[&str]) -> Option<ConfigLocation> {
        if self.source_path.is_none() || key_path.is_empty() {
            return None;
        }
        let span = field_spans::find_table_path_span(self.source.as_table(), key_path)?;
        self.location_for_span(span)
    }

    pub(crate) fn file_origin(&self, key_path: &[&str]) -> Option<ConfigValueOrigin> {
        self.field_location(key_path).map(ConfigValueOrigin::File)
    }

    pub(crate) fn first_file_origin(&self, candidates: &[&[&str]]) -> Option<ConfigValueOrigin> {
        candidates.iter().find_map(|path| self.file_origin(path))
    }

    pub(crate) fn decode<T: DeserializeOwned>(&self) -> Result<T, ConfigError> {
        toml_edit::de::from_document(self.source.clone()).map_err(|err| {
            let Some(loc) = self.location_for_span(err.span()) else {
                return ConfigError::InvalidToml;
            };
            let field = err
                .span()
                .and_then(|span| diagnostic_field(self.source.as_table(), span.start));
            let sanitized = match (field, err.message().rsplit_once(", expected ")) {
                (Some(path), Some((_, shape))) => {
                    let expected = match path.rsplit('.').next().unwrap_or_default() {
                        "headers" | "query_params" => "a table of string values",
                        "context_window" | "max_completion_tokens" => "a positive integer",
                        "auto_compact_threshold_percent" => "an integer from 1 to 100",
                        "writable_roots" => "an array of directory paths",
                        "models" => "an array of tables with a string id",
                        _ => shape,
                    };
                    format!(
                        "invalid {path}. Set {path} to {}",
                        sanitize_config_diagnostic(expected)
                    )
                }
                _ => sanitize_config_diagnostic(&err.to_string()),
            };
            let message = if sanitized.is_empty() {
                "malformed TOML value".to_string()
            } else {
                sanitized
            };
            ConfigError::InvalidTomlDetail { message }.with_origin(ConfigValueOrigin::File(loc))
        })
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
                    _ => match self.location_for_span(None) {
                        Some(loc) => Err(ConfigError::InvalidTomlDetail {
                            message: "root document must be a table".to_string(),
                        }
                        .with_origin(ConfigValueOrigin::File(loc))),
                        None => Err(ConfigError::InvalidToml),
                    },
                }
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    pub(crate) fn catalog_projection(&self) -> Result<&CatalogProjection, ConfigError> {
        self.catalog
            .get_or_init(|| {
                let values = self.values()?;
                // Reject the removed field before a provider can silently fall back to API key auth.
                if values.contains_key("auth_scheme") {
                    return Err(ConfigError::RemovedAuthScheme
                        .with_optional_origin(self.file_origin(&["auth_scheme"])));
                }
                if let Some(index) = values
                    .get("providers")
                    .and_then(toml::Value::as_array)
                    .and_then(|providers| {
                        providers
                            .iter()
                            .position(|p| p.get("auth_scheme").is_some())
                    })
                {
                    return Err(ConfigError::RemovedAuthScheme.with_optional_origin(
                        self.file_origin(&["providers", &index.to_string(), "auth_scheme"]),
                    ));
                }
                catalog_source(values).map_err(|err| match err {
                    ConfigError::InvalidToml => match self.location_for_span(None) {
                        Some(loc) => ConfigError::InvalidTomlDetail {
                            message: "malformed catalog structure".to_string(),
                        }
                        .with_origin(ConfigValueOrigin::File(loc)),
                        None => ConfigError::InvalidToml,
                    },
                    other => other,
                })
            })
            .as_ref()
            .map_err(Clone::clone)
    }
}

// Restrict diagnostics to field names. Header and query maps have user-defined keys.
fn diagnostic_field(table: &Table, offset: usize) -> Option<String> {
    for (name, item) in table.iter() {
        if !item.span().is_some_and(|span| span.contains(&offset)) {
            continue;
        }
        if matches!(
            name,
            "headers" | "query_params" | "env" | "extra_headers" | "env_http_headers"
        ) {
            return Some(name.to_owned());
        }
        let nested = match item {
            Item::Table(child) => diagnostic_field(child, offset),
            Item::ArrayOfTables(entries) => entries
                .iter()
                .find_map(|child| diagnostic_field(child, offset)),
            _ => None,
        };
        return Some(match nested {
            Some(field) => format!("{name}.{field}"),
            None => name.to_owned(),
        });
    }
    None
}

fn compute_line_starts(raw: &str) -> Vec<usize> {
    let mut starts = vec![0];
    for (idx, byte) in raw.bytes().enumerate() {
        if byte == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

fn line_col_from_starts(raw: &str, line_starts: &[usize], byte_offset: usize) -> (usize, usize) {
    let clamped = byte_offset.min(raw.len());
    let line_idx = line_starts
        .partition_point(|&start| start <= clamped)
        .saturating_sub(1);
    let line_start = line_starts[line_idx];
    let col = raw
        .get(line_start..clamped)
        .map(|prefix| prefix.chars().count() + 1)
        .unwrap_or_else(|| clamped.saturating_sub(line_start) + 1);
    (line_idx + 1, col)
}

mod field_spans {
    use super::*;

    pub(super) fn find_table_path_span(
        table: &Table,
        path: &[&str],
    ) -> Option<Option<Range<usize>>> {
        let (seg, rest) = path.split_first()?;
        let item = table.get(seg)?;
        if rest.is_empty() {
            return Some(
                table
                    .key(seg)
                    .and_then(|key| key.span())
                    .or_else(|| item_start_span(item)),
            );
        }
        find_item_path_span(item, rest)
    }

    fn find_inline_path_span(table: &InlineTable, path: &[&str]) -> Option<Option<Range<usize>>> {
        let (seg, rest) = path.split_first()?;
        let val = table.get(seg)?;
        if rest.is_empty() {
            return Some(
                table
                    .key(seg)
                    .and_then(|key| key.span())
                    .or_else(|| value_start_span(val)),
            );
        }
        find_value_path_span(val, rest)
    }

    fn find_item_path_span(item: &Item, path: &[&str]) -> Option<Option<Range<usize>>> {
        match item {
            Item::Table(table) => find_table_path_span(table, path),
            Item::Value(value) => find_value_path_span(value, path),
            Item::ArrayOfTables(tables) => {
                let (seg, rest) = path.split_first()?;
                let target = seg
                    .parse::<usize>()
                    .ok()
                    .and_then(|idx| tables.get(idx))
                    .or_else(|| {
                        tables.iter().find(|t| {
                            t.get("id")
                                .and_then(Item::as_str)
                                .is_some_and(|id| id == *seg || id.trim() == *seg)
                        })
                    })?;
                if rest.is_empty() {
                    Some(table_start_span(target))
                } else {
                    find_table_path_span(target, rest)
                }
            }
            Item::None => None,
        }
    }

    fn find_value_path_span(value: &Value, path: &[&str]) -> Option<Option<Range<usize>>> {
        match value {
            Value::InlineTable(table) => find_inline_path_span(table, path),
            Value::Array(array) => {
                let (seg, rest) = path.split_first()?;
                let target = seg
                    .parse::<usize>()
                    .ok()
                    .and_then(|idx| array.get(idx))
                    .or_else(|| {
                        array.iter().find(|entry| {
                            entry
                                .as_inline_table()
                                .and_then(|t| t.get("id"))
                                .and_then(Value::as_str)
                                .is_some_and(|id| id == *seg || id.trim() == *seg)
                        })
                    })?;
                if rest.is_empty() {
                    Some(value_start_span(target))
                } else {
                    find_value_path_span(target, rest)
                }
            }
            _ => None,
        }
    }

    fn item_start_span(item: &Item) -> Option<Range<usize>> {
        match item {
            Item::Table(table) => table_start_span(table),
            Item::Value(value) => value_start_span(value),
            Item::ArrayOfTables(tables) => tables.iter().next().and_then(table_start_span),
            Item::None => None,
        }
    }

    fn table_start_span(table: &Table) -> Option<Range<usize>> {
        table.span().or_else(|| {
            table
                .iter()
                .filter_map(|(k, v)| {
                    table
                        .key(k)
                        .and_then(|key| key.span())
                        .or_else(|| item_start_span(v))
                })
                .min_by_key(|span| span.start)
        })
    }

    fn value_start_span(value: &Value) -> Option<Range<usize>> {
        value.span().or_else(|| match value {
            Value::InlineTable(table) => table
                .iter()
                .filter_map(|(k, v)| {
                    table
                        .key(k)
                        .and_then(|key| key.span())
                        .or_else(|| value_start_span(v))
                })
                .min_by_key(|span| span.start),
            Value::Array(array) => array
                .iter()
                .filter_map(value_start_span)
                .min_by_key(|span| span.start),
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ConfigLocation, ConfigValueOrigin};
    use std::io::ErrorKind;
    use std::path::PathBuf;

    #[test]
    fn parse_with_path_records_source_path_and_lf_crlf_field_locations() {
        let path = PathBuf::from("/tmp/tandrio-test/config.toml");
        let lf = concat!(
            "model = \"gpt-5\"\n",
            "permission.disable_default_deny = true\n",
            "headers = { \"X-Foo\" = \"bar\" }\n",
            "\n",
            "[acp]\n",
            "active_profile = \"local\"\n",
            "\n",
            "[acp.limits]\n",
            "frame_bytes = 4096\n",
            "\n",
            "[[providers]]\n",
            "id = \"relay\"\n",
            "base_url = \"https://relay.example/v1\"\n",
            "\n",
            "[[providers.models]]\n",
            "id = \"m1\"\n",
            "context_window = 64000\n",
        );
        let doc = ConfigDocument::parse_with_path(Some(lf), Some(&path)).unwrap();
        assert_eq!(doc.source_path(), Some(path.as_path()));
        assert_eq!(
            doc.field_location(&["model"]),
            Some(ConfigLocation {
                path: path.clone(),
                line: 1,
                column: 1,
            })
        );
        assert_eq!(
            doc.field_location(&["permission", "disable_default_deny"]),
            Some(ConfigLocation {
                path: path.clone(),
                line: 2,
                column: 12,
            })
        );
        assert_eq!(
            doc.field_location(&["headers", "X-Foo"]),
            Some(ConfigLocation {
                path: path.clone(),
                line: 3,
                column: 13,
            })
        );
        assert_eq!(
            doc.field_location(&["acp", "active_profile"]),
            Some(ConfigLocation {
                path: path.clone(),
                line: 6,
                column: 1,
            })
        );
        assert_eq!(
            doc.field_location(&["acp", "limits", "frame_bytes"]),
            Some(ConfigLocation {
                path: path.clone(),
                line: 9,
                column: 1,
            })
        );
        assert_eq!(
            doc.field_location(&["providers", "0", "base_url"]),
            Some(ConfigLocation {
                path: path.clone(),
                line: 13,
                column: 1,
            })
        );
        assert_eq!(
            doc.field_location(&["providers", "relay", "base_url"]),
            Some(ConfigLocation {
                path: path.clone(),
                line: 13,
                column: 1,
            })
        );
        assert_eq!(
            doc.field_location(&["providers", "relay", "models", "m1", "context_window"]),
            Some(ConfigLocation {
                path: path.clone(),
                line: 17,
                column: 1,
            })
        );
        assert_eq!(doc.field_location(&["missing"]), None);
        assert_eq!(doc.field_location(&[]), None);
        assert_eq!(
            doc.location_for_span(None),
            Some(ConfigLocation {
                path: path.clone(),
                line: 1,
                column: 1,
            })
        );

        let crlf_line2 = "providers = [{ id = \"inline\", base_url = \"https://inline.example/v1\", models = [{ id = \"im\", context_window = 32000 }] }]";
        let crlf = format!("api_key = \"k\"\r\n{crlf_line2}\r\n");
        let crlf_doc = ConfigDocument::parse_with_path(Some(&crlf), Some(&path)).unwrap();
        assert_eq!(
            crlf_doc.field_location(&["providers", "inline", "base_url"]),
            Some(ConfigLocation {
                path: path.clone(),
                line: 2,
                column: crlf_line2.find("base_url").unwrap() + 1,
            })
        );
        assert_eq!(
            crlf_doc.field_location(&["providers", "0", "models", "im", "context_window"]),
            Some(ConfigLocation {
                path: path.clone(),
                line: 2,
                column: crlf_line2.find("context_window").unwrap() + 1,
            })
        );

        let pathless = ConfigDocument::parse_with_path(Some(lf), None).unwrap();
        assert_eq!(pathless.source_path(), None);
        assert_eq!(pathless.location_for_span(Some(0..5)), None);
        assert_eq!(pathless.field_location(&["model"]), None);
    }

    #[test]
    fn parse_with_path_invalid_toml_reports_1_based_span_and_sanitizes_secret() {
        let path = PathBuf::from("/tmp/tandrio-test/corrupt.toml");
        let raw = "model = \"gpt-5\"\r\n\r\napi_key = \"sk-secret-sentinel-987654\r\n";
        let err = ConfigDocument::parse_with_path(Some(raw), Some(&path)).unwrap_err();
        assert!(err.is_invalid_toml());
        assert_eq!(err.io_error_kind(), ErrorKind::InvalidData);
        let Some(ConfigValueOrigin::File(loc)) = err.origin() else {
            panic!("expected file origin, got {err:?}");
        };
        assert_eq!(loc.path, path);
        assert_eq!(loc.line, 3);
        assert!(loc.column >= 1);
        let msg = err.to_string();
        assert!(!msg.contains("sk-secret-sentinel-987654"), "{msg}");
        assert!(!msg.contains('\n'), "{msg}");
        assert!(matches!(err.root(), ConfigError::InvalidTomlDetail { .. }));

        let pathless_err = ConfigDocument::parse_with_path(Some(raw), None).unwrap_err();
        assert!(matches!(
            pathless_err,
            ConfigError::InvalidTomlDetail { .. }
        ));
        assert!(!pathless_err
            .to_string()
            .contains("sk-secret-sentinel-987654"));

        let legacy_err = ConfigDocument::parse(Some(raw)).unwrap_err();
        assert_eq!(legacy_err, ConfigError::InvalidToml);
    }

    #[test]
    fn file_backed_decode_error_attaches_location_and_sanitizes_secret() {
        let path = PathBuf::from("/tmp/tandrio-test/bad-type.toml");
        let raw = "model = \"gpt-5\"\nheaders = \"sk-secret-sentinel-987654\"\n";
        let doc = ConfigDocument::parse_with_path(Some(raw), Some(&path)).unwrap();
        let err = doc
            .decode::<crate::config::schema::FileConfig>()
            .err()
            .expect("expected decode error");
        assert!(err.is_invalid_toml());
        assert_eq!(err.io_error_kind(), ErrorKind::InvalidData);
        let Some(ConfigValueOrigin::File(loc)) = err.origin() else {
            panic!("expected file origin, got {err:?}");
        };
        assert_eq!(loc.path, path);
        assert_eq!(loc.line, 2);
        let diag = err.startup_diagnostic().format_single_line();
        assert!(!diag.contains("sk-secret-sentinel-987654"), "{diag}");
    }
}
