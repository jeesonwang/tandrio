use std::collections::BTreeMap;

use crate::types::{SkillDiagnostic, SkillError, SkillInfo};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillCatalog {
    pub(crate) skills: BTreeMap<String, SkillInfo>,
    pub(crate) diagnostics: Vec<SkillDiagnostic>,
}

impl SkillCatalog {
    pub fn resolve(&self, name: &str) -> Result<&SkillInfo, SkillError> {
        match self.skills.get(name) {
            Some(skill) if skill.enabled => Ok(skill),
            Some(_) => Err(SkillError::Disabled(name.to_string())),
            None => Err(SkillError::NotFound(name.to_string())),
        }
    }

    pub fn get(&self, name: &str) -> Option<&SkillInfo> {
        self.skills.get(name)
    }

    pub fn skills(&self) -> impl Iterator<Item = &SkillInfo> {
        self.skills.values()
    }

    pub fn diagnostics(&self) -> &[SkillDiagnostic] {
        &self.diagnostics
    }

    pub fn len(&self) -> usize {
        self.skills.len()
    }

    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }
}
