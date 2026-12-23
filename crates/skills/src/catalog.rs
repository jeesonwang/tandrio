use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::PathBuf;

use crate::parse::normalize_skill_name;
use crate::types::{
    SkillDiagnostic, SkillDiagnosticKind, SkillError, SkillInfo, MAX_MODEL_LISTING_BYTES,
};

/// A model-visible skill listing together with the source ranges of its entries.
pub type ModelListingWithRanges = (String, Vec<(String, Range<usize>)>);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillCatalog {
    pub(crate) skills: BTreeMap<String, SkillInfo>,
    pub(crate) diagnostics: Vec<SkillDiagnostic>,
    pub(crate) muted_at_discovery: BTreeSet<PathBuf>,
}

impl SkillCatalog {
    pub fn from_error(error: SkillError) -> Self {
        let (kind, message) = match error {
            SkillError::Limit(message) => (SkillDiagnosticKind::Limit, message),
            SkillError::Io(message) => (SkillDiagnosticKind::Io, message),
            other => (SkillDiagnosticKind::Io, other.to_string()),
        };
        Self {
            skills: BTreeMap::new(),
            muted_at_discovery: BTreeSet::new(),
            diagnostics: vec![SkillDiagnostic {
                path: PathBuf::from("<discover>"),
                kind,
                message,
            }],
        }
    }

    pub fn resolve(&self, name: &str) -> Result<&SkillInfo, SkillError> {
        let key = normalize_skill_name(name);
        if key.is_empty() {
            return Err(SkillError::NotFound(name.to_string()));
        }
        match self.skills.get(&key) {
            Some(skill) if skill.enabled => Ok(skill),
            Some(_) => Err(SkillError::Disabled(key)),
            None => Err(SkillError::NotFound(key)),
        }
    }

    pub fn get(&self, name: &str) -> Option<&SkillInfo> {
        let key = normalize_skill_name(name);
        if key.is_empty() {
            return None;
        }
        self.skills.get(&key)
    }

    pub fn skills(&self) -> impl Iterator<Item = &SkillInfo> {
        self.skills.values()
    }

    pub fn diagnostics(&self) -> &[SkillDiagnostic] {
        &self.diagnostics
    }

    /// Diagnostics for the initial scan, excluding paths ignored or disabled at
    /// discovery time. Explicit status queries still see every diagnostic.
    pub fn startup_diagnostics(&self) -> impl Iterator<Item = &SkillDiagnostic> {
        self.diagnostics.iter().filter(|d| {
            d.kind != SkillDiagnosticKind::Ignored && !self.muted_at_discovery.contains(&d.path)
        })
    }

    pub fn len(&self) -> usize {
        self.skills.len()
    }

    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    pub fn has_model_invocable(&self) -> bool {
        self.skills
            .values()
            .any(|skill| skill.enabled && !skill.disable_model_invocation)
    }

    pub fn expose_load_skill(&self) -> bool {
        self.has_model_invocable() && self.model_listing().is_ok()
    }

    pub fn user_invocable(&self, name: &str) -> Option<&SkillInfo> {
        self.get(name)
            .filter(|skill| skill.enabled && skill.user_invocable)
    }

    pub fn with_skill_enabled(&self, name: &str, enabled: bool) -> Self {
        let mut next = self.clone();
        let key = normalize_skill_name(name);
        if key.is_empty() {
            return next;
        }
        if let Some(skill) = next.skills.get_mut(&key) {
            skill.enabled = enabled;
        }
        next
    }

    pub fn apply_disabled_set(&self, disabled: &[String]) -> Self {
        let disabled_set: std::collections::HashSet<String> = disabled
            .iter()
            .map(|n| normalize_skill_name(n))
            .filter(|n| !n.is_empty())
            .collect();
        let mut next = self.clone();
        for skill in next.skills.values_mut() {
            let key = normalize_skill_name(&skill.name);
            skill.enabled = !disabled_set.contains(&key);
        }
        next
    }

    pub fn model_listing(&self) -> Result<String, SkillError> {
        self.model_listing_with_ranges().map(|(listing, _)| listing)
    }

    pub fn model_listing_with_ranges(&self) -> Result<ModelListingWithRanges, SkillError> {
        let mut out = String::new();
        let mut ranges = Vec::new();
        for skill in self.skills.values() {
            if !skill.enabled || skill.disable_model_invocation {
                continue;
            }
            let entry = format!(
                "<skill>\n<name>{}</name>\n<description>{}</description>\n<source>{}</source>\n</skill>\n",
                escape_listing_field(&skill.name),
                escape_listing_field(&skill.description),
                escape_listing_field(&skill.model_source),
            );
            if out.len().saturating_add(entry.len()) > MAX_MODEL_LISTING_BYTES {
                return Err(SkillError::Limit(format!(
                    "model skill listing exceeds {MAX_MODEL_LISTING_BYTES} bytes"
                )));
            }
            let start = out.len();
            out.push_str(&entry);
            ranges.push((skill.name.clone(), start..out.len()));
        }
        Ok((out, ranges))
    }
}

fn escape_listing_field(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn info(
        name: &str,
        description: &str,
        enabled: bool,
        disable_model_invocation: bool,
    ) -> SkillInfo {
        SkillInfo {
            name: name.into(),
            description: description.into(),
            path: PathBuf::from(format!("/{name}/SKILL.md")),
            base_directory: PathBuf::from(format!("/{name}")),
            model_base_directory: format!("/{name}"),
            source: "project".into(),
            model_source: "project".into(),
            hash: "h".into(),
            enabled,
            user_invocable: true,
            disable_model_invocation,
            argument_hint: None,
        }
    }

    #[test]
    fn model_listing_filters_and_escapes() {
        let mut catalog = SkillCatalog::default();
        catalog.skills.insert(
            "review".into(),
            info("review", "break </skill_catalog> <script>", true, false),
        );
        catalog
            .skills
            .insert("off".into(), info("off", "disabled", false, false));
        catalog
            .skills
            .insert("silent".into(), info("silent", "user only", true, true));
        let listing = catalog.model_listing().unwrap();
        assert!(listing.contains("<name>review</name>"));
        assert!(listing.contains("project"));
        assert!(!listing.contains("</skill_catalog>"));
        assert!(!listing.contains("<script>"));
        assert!(!listing.contains("off"));
        assert!(!listing.contains("silent"));
        assert!(!listing.contains("SECRET_BODY"));
        assert!(catalog.has_model_invocable());
        assert!(catalog.user_invocable("review").is_some());
        assert!(catalog.user_invocable("silent").is_some());
        assert!(catalog.user_invocable("off").is_none());
    }

    #[test]
    fn model_listing_ranges_follow_only_enabled_model_entries() {
        let mut catalog = SkillCatalog::default();
        catalog
            .skills
            .insert("on".into(), info("on", "enabled", true, false));
        catalog
            .skills
            .insert("off".into(), info("off", "disabled", false, false));
        catalog
            .skills
            .insert("silent".into(), info("silent", "user only", true, true));

        let (listing, ranges) = catalog.model_listing_with_ranges().unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].0, "on");
        assert_eq!(
            &listing[ranges[0].1.clone()],
            "<skill>\n<name>on</name>\n<description>enabled</description>\n<source>project</source>\n</skill>\n"
        );
    }

    #[test]
    fn model_listing_limit_rejects_oversized_catalog() {
        let mut catalog = SkillCatalog::default();
        let description = "x".repeat(400);
        for i in 0..200 {
            let name = format!("s{i:03}");
            catalog
                .skills
                .insert(name.clone(), info(&name, &description, true, false));
        }
        assert!(matches!(catalog.model_listing(), Err(SkillError::Limit(_))));
    }

    #[test]
    fn with_skill_enabled_toggles_only_that_name() {
        let mut cat = SkillCatalog::default();
        // 用现有 info() helper 插入 on/off
        cat.skills.insert("on".into(), info("on", "d", true, false));
        cat.skills
            .insert("off".into(), info("off", "d", false, false));
        let next = cat.with_skill_enabled("on", false);
        assert!(!next.get("on").unwrap().enabled);
        assert!(!next.get("off").unwrap().enabled);
        assert!(cat.get("on").unwrap().enabled); // 原 catalog 不变
        assert!(next.user_invocable("on").is_none());
        assert!(!next.has_model_invocable());
    }

    #[test]
    fn lookup_normalizes_query() {
        let mut catalog = SkillCatalog::default();
        catalog.skills.insert(
            "presentations".into(),
            info("presentations", "slides", true, false),
        );
        assert_eq!(
            catalog.get("Presentations").map(|s| s.name.as_str()),
            Some("presentations")
        );
        assert!(catalog.resolve("Presentations").is_ok());
        assert!(catalog.user_invocable("Presentations").is_some());
        let off = catalog.with_skill_enabled("Presentations", false);
        assert!(!off.get("presentations").unwrap().enabled);
        assert!(matches!(
            catalog.resolve("!!!"),
            Err(SkillError::NotFound(name)) if name == "!!!"
        ));
        assert!(catalog.get("!!!").is_none());
    }

    #[test]
    fn resolve_disabled_uses_canonical_name() {
        let mut catalog = SkillCatalog::default();
        catalog.skills.insert(
            "presentations".into(),
            info("presentations", "slides", false, false),
        );
        assert!(matches!(
            catalog.resolve("Presentations"),
            Err(SkillError::Disabled(name)) if name == "presentations"
        ));
    }
}
