#[path = "shell_policy.rs"]
pub(crate) mod shell_policy;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use globset::{GlobBuilder, GlobMatcher};
use serde::{Deserialize, Serialize};

use crate::paths::{canonicalize_nearest_existing, normalize_lexically, path_to_unix};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RuleAction {
    #[default]
    Deny,
    Allow,
    Ask,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleTool {
    Any,
    Bash,
    Edit,
    Read,
    Mcp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRule {
    #[serde(default)]
    pub action: RuleAction,
    pub tool: RuleTool,
    pub pattern: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolAccess {
    Bash(String),
    Edit(PathBuf),
    Read(Option<PathBuf>),
    Mcp { server: String, tool: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyVerdict {
    Allow,
    Deny(String),
    Ask(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalScope {
    Exact(PathBuf),
    CallWide,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskMatch {
    pub rule_index: usize,
    pub scope: ApprovalScope,
}

#[derive(Debug, Clone, Default)]
pub struct PolicyEvaluation {
    pub verdict: Option<PolicyVerdict>,
    pub ask_matches: Vec<AskMatch>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedAccess {
    pub rule_index: usize,
    pub tool_call_id: String,
    pub tool: String,
    pub scope: ApprovalScope,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApprovedAccessSet {
    entries: Vec<ApprovedAccess>,
}

impl ApprovedAccessSet {
    pub fn for_call(tool_call_id: &str, tool: &str, matches: &[AskMatch]) -> Self {
        Self {
            entries: matches
                .iter()
                .map(|m| ApprovedAccess {
                    rule_index: m.rule_index,
                    tool_call_id: tool_call_id.to_string(),
                    tool: tool.to_string(),
                    scope: m.scope.clone(),
                })
                .collect(),
        }
    }

    fn allows_rule_call_wide(&self, rule_index: usize) -> bool {
        self.entries.iter().any(|entry| {
            entry.rule_index == rule_index && matches!(entry.scope, ApprovalScope::CallWide)
        })
    }

    fn allows(&self, rule_index: usize, canonical: &Path) -> bool {
        self.entries.iter().any(|entry| {
            entry.rule_index == rule_index
                && match &entry.scope {
                    ApprovalScope::CallWide => true,
                    ApprovalScope::Exact(path) => path == canonical,
                }
        })
    }
}

#[derive(Debug, Clone, Default)]
pub enum ReadGuardPhase {
    #[default]
    Preview,
    Execute(ApprovedAccessSet),
    /// Backend write may not read file contents, including an optional receipt snapshot.
    WriteOnly,
}

#[derive(Debug, thiserror::Error)]
pub enum PolicyCompileError {
    #[error("invalid glob in permission rule {index}: {pattern}: {source}")]
    InvalidGlob {
        index: usize,
        pattern: String,
        #[source]
        source: globset::Error,
    },
}

#[derive(Clone)]
struct CompiledRule {
    action: RuleAction,
    tool: RuleTool,
    path_matchers: Vec<GlobMatcher>,
    command_matcher: Option<GlobMatcher>,
    mcp_matcher: Option<GlobMatcher>,
    raw_pattern: Option<String>,
}

#[derive(Clone, Default)]
pub struct PermissionPolicy {
    layers: Arc<Vec<Vec<CompiledRule>>>,
    remote_paths: bool,
}

impl std::fmt::Debug for PermissionPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let rule_count: usize = self.layers.iter().map(Vec::len).sum();
        f.debug_struct("PermissionPolicy")
            .field("rule_count", &rule_count)
            .field("layer_count", &self.layers.len())
            .finish()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BashEnforcement {
    #[default]
    Unrestricted,
    RequireSandbox,
}

#[derive(Clone, Debug, Default)]
pub struct SessionPolicy {
    pub policy: PermissionPolicy,
    pub writable_roots: Vec<PathBuf>,
    pub enforce_workspace_boundary: bool,
    pub bash_enforcement: BashEnforcement,
    pub sandbox_available: bool,
}

#[derive(Clone)]
pub struct ReadPathGuard {
    policy: PermissionPolicy,
    cwd: PathBuf,
}

#[derive(Clone)]
pub struct WritePathGuard {
    policy: PermissionPolicy,
    cwd: PathBuf,
    writable_roots: Vec<PathBuf>,
    enforce_workspace_boundary: bool,
    approved_target: Option<PathBuf>,
    approved_remote_identity: Option<crate::PathIdentity>,
    pub(crate) preview_digest: Option<[u8; 32]>,
    create_only: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadPathAccess {
    Allowed,
    Denied,
    Unapproved,
}

impl ReadPathGuard {
    pub fn from_policy(session: &SessionPolicy, cwd: PathBuf) -> Self {
        Self {
            policy: session.policy.clone(),
            cwd,
        }
    }

    pub fn blocked_read_globs(&self, phase: &ReadGuardPhase) -> Vec<String> {
        self.policy.blocked_read_globs(phase)
    }

    pub fn is_read_denied(&self, path: &Path) -> bool {
        self.access(path, &ReadGuardPhase::Preview) == ReadPathAccess::Denied
    }

    /// A prepared create is bound to a directory entry. A newly appeared
    /// symlink must not hide a denial of that entry or its current target.
    pub fn is_create_read_denied(&self, path: &Path, approved: Option<&Path>) -> bool {
        let denies_entry = |path: &Path, cwd: &Path| {
            matches!(
                self.policy
                    .evaluate_path_in_mode(path, cwd, RuleTool::Read, true)
                    .verdict,
                Some(PolicyVerdict::Deny(_))
            )
        };
        denies_entry(path, &self.cwd)
            || (!self.policy.uses_remote_paths()
                && (approved.is_some_and(|entry| {
                    canonicalize_nearest_existing(&self.cwd)
                        .is_ok_and(|cwd| denies_entry(entry, &cwd))
                }) || self.is_read_denied(path)))
    }

    pub fn blocks_read(&self, path: &Path, phase: &ReadGuardPhase) -> bool {
        self.access(path, phase) != ReadPathAccess::Allowed
    }

    pub(crate) fn access(&self, path: &Path, phase: &ReadGuardPhase) -> ReadPathAccess {
        if matches!(phase, ReadGuardPhase::WriteOnly) {
            return ReadPathAccess::Denied;
        }
        let evaluated = self
            .policy
            .evaluate_path_inner(path, &self.cwd, RuleTool::Read);
        match evaluated.verdict {
            Some(PolicyVerdict::Deny(_)) => ReadPathAccess::Denied,
            Some(PolicyVerdict::Ask(_)) => {
                if let ReadGuardPhase::Execute(set) = phase {
                    let canonical = self.policy.path_identity(path);
                    if evaluated
                        .ask_matches
                        .iter()
                        .all(|m| set.allows(m.rule_index, &canonical))
                    {
                        return ReadPathAccess::Allowed;
                    }
                }
                ReadPathAccess::Unapproved
            }
            Some(PolicyVerdict::Allow) | None => ReadPathAccess::Allowed,
        }
    }
}

impl WritePathGuard {
    pub fn from_policy(session: &SessionPolicy, cwd: PathBuf) -> Self {
        Self {
            policy: session.policy.clone(),
            cwd,
            writable_roots: session.writable_roots.clone(),
            enforce_workspace_boundary: session.enforce_workspace_boundary,
            approved_target: None,
            approved_remote_identity: None,
            preview_digest: None,
            create_only: false,
        }
    }

    /// Bind a call to the directory entry selected before permission was requested.
    pub fn with_approved_target(mut self, target: PathBuf) -> Self {
        self.approved_target = Some(target);
        self
    }

    /// Bind a remote call to the resolved `PathIdentity` inspected before permission was granted.
    pub fn with_approved_remote_identity(mut self, identity: crate::PathIdentity) -> Self {
        self.approved_remote_identity = Some(identity);
        self
    }

    /// Limit a first exact edit to the version shown in its approval preview.
    /// This does not grant read coverage or survive the current invocation.
    pub fn with_preview_digest(mut self, digest: [u8; 32]) -> Self {
        self.preview_digest = Some(digest);
        self
    }

    /// Keep the approved creation conditional until the backend publishes it.
    pub fn with_create_only(mut self) -> Self {
        self.create_only = true;
        self
    }

    pub(crate) fn create_only(&self) -> bool {
        self.create_only
    }

    pub(crate) fn approved_target(&self) -> Option<&Path> {
        self.approved_target.as_deref()
    }

    pub(crate) fn approved_remote_identity(&self) -> Option<&crate::PathIdentity> {
        self.approved_remote_identity.as_ref()
    }

    pub fn target_identity(&self, path: &Path) -> Result<PathBuf, String> {
        crate::paths::canonical_directory_entry(path).map_err(|err| err.to_string())
    }

    fn check_approved_target(&self, path: &Path) -> Result<(), String> {
        if let Some(expected) = &self.approved_target {
            if self.target_identity(path)? != *expected {
                return Err(
                    "edit target changed after permission was requested; retry the edit".into(),
                );
            }
        }
        Ok(())
    }

    pub fn check(&self, path: &Path) -> Result<(), String> {
        self.check_approved_target(path)?;
        if let Some(PolicyVerdict::Deny(reason)) = self
            .policy
            .evaluate(&ToolAccess::Edit(path.to_path_buf()), &self.cwd)
        {
            return Err(reason);
        }
        if self.enforce_workspace_boundary
            && !self
                .policy
                .contains_write_path(path, &self.cwd, &self.writable_roots)
        {
            return Err("path is outside configured writable roots".into());
        }
        Ok(())
    }

    /// Authorize creating a directory entry, without following its leaf to a different target.
    pub(crate) fn check_create(&self, path: &Path) -> Result<(), String> {
        self.check_approved_target(path)?;
        if self.policy.uses_remote_paths() {
            return self.check(path);
        }
        let entry = crate::paths::canonical_directory_entry(path).map_err(|err| err.to_string())?;
        let cwd = canonicalize_nearest_existing(&self.cwd).map_err(|err| err.to_string())?;
        let policy = self.policy.clone().with_remote_paths();
        for (candidate, root) in [(path, self.cwd.as_path()), (entry.as_path(), cwd.as_path())] {
            if let Some(PolicyVerdict::Deny(reason)) =
                policy.evaluate(&ToolAccess::Edit(candidate.to_path_buf()), root)
            {
                return Err(reason);
            }
        }
        if self.enforce_workspace_boundary
            && !entry.starts_with(&cwd)
            && !self.writable_roots.iter().any(|root| {
                canonicalize_nearest_existing(root).is_ok_and(|root| entry.starts_with(root))
            })
        {
            return Err("path is outside configured writable roots".into());
        }
        Ok(())
    }

    pub fn write_root(&self, path: &Path) -> Option<PathBuf> {
        std::iter::once(self.cwd.as_path())
            .chain(self.writable_roots.iter().map(PathBuf::as_path))
            .find(|root| crate::anchored::relative_to_root(root, path).is_ok())
            .map(Path::to_path_buf)
    }

    pub fn lexical_write_root(&self, path: &Path) -> Option<PathBuf> {
        std::iter::once(self.cwd.as_path())
            .chain(self.writable_roots.iter().map(PathBuf::as_path))
            .find(|root| crate::anchored::is_lexical_under(root, path))
            .map(Path::to_path_buf)
    }

    pub(crate) fn create_target(&self, path: &Path, expected: &str) -> Option<(PathBuf, PathBuf)> {
        crate::anchored::create_target(
            path,
            expected,
            std::iter::once(self.cwd.as_path())
                .chain(self.writable_roots.iter().map(PathBuf::as_path)),
        )
    }

    pub fn enforces_boundary(&self) -> bool {
        self.enforce_workspace_boundary
    }
}

impl PermissionPolicy {
    pub fn compile(rules: &[PermissionRule]) -> Result<Self, PolicyCompileError> {
        let compiled = Self::compile_layer(0, rules)?;
        Ok(Self {
            layers: Arc::new(vec![compiled]),
            remote_paths: false,
        })
    }

    pub fn compile_layers(layers: &[Vec<PermissionRule>]) -> Result<Self, PolicyCompileError> {
        let mut compiled_layers = Vec::with_capacity(layers.len());
        let mut offset = 0usize;
        for layer in layers {
            compiled_layers.push(Self::compile_layer(offset, layer)?);
            offset += layer.len();
        }
        Ok(Self {
            layers: Arc::new(compiled_layers),
            remote_paths: false,
        })
    }

    fn compile_layer(
        offset: usize,
        rules: &[PermissionRule],
    ) -> Result<Vec<CompiledRule>, PolicyCompileError> {
        let mut compiled = Vec::with_capacity(rules.len());
        for (index, rule) in rules.iter().enumerate() {
            compiled.push(compile_rule(offset + index, rule)?);
        }
        Ok(compiled)
    }

    /// Match logical paths for an independently verified remote workspace.
    pub fn with_remote_paths(mut self) -> Self {
        self.remote_paths = true;
        self
    }

    /// Workspace identity, not persisted policy data, selects the path mode.
    pub fn with_workspace_path_mode(mut self, remote: bool) -> Self {
        self.remote_paths = remote;
        self
    }

    pub fn uses_remote_paths(&self) -> bool {
        self.remote_paths
    }

    pub fn path_identity(&self, path: &Path) -> PathBuf {
        if self.remote_paths {
            normalize_lexically(path)
        } else {
            canonicalize_nearest_existing(path).unwrap_or_else(|_| normalize_lexically(path))
        }
    }

    pub fn contains_write_path(&self, path: &Path, cwd: &Path, roots: &[PathBuf]) -> bool {
        if !self.remote_paths {
            return within_write_boundary(path, cwd, roots);
        }
        let target = normalize_lexically(path);
        std::iter::once(cwd)
            .chain(roots.iter().map(PathBuf::as_path))
            .any(|root| target.starts_with(normalize_lexically(root)))
    }

    /// Rules this policy was compiled from, in order across all layers. Glob matchers stay private.
    pub fn source_rules(&self) -> Vec<PermissionRule> {
        self.layers
            .iter()
            .flatten()
            .map(Self::to_source_rule)
            .collect()
    }

    /// Rule layers this policy was compiled from, preserving meet boundaries.
    pub fn source_rule_layers(&self) -> Vec<Vec<PermissionRule>> {
        self.layers
            .iter()
            .map(|layer| layer.iter().map(Self::to_source_rule).collect())
            .collect()
    }

    fn to_source_rule(rule: &CompiledRule) -> PermissionRule {
        PermissionRule {
            action: rule.action,
            tool: rule.tool,
            pattern: rule.raw_pattern.clone(),
        }
    }

    fn layers_equal(a: &[CompiledRule], b: &[CompiledRule]) -> bool {
        a.len() == b.len()
            && a.iter().zip(b.iter()).all(|(x, y)| {
                x.action == y.action && x.tool == y.tool && x.raw_pattern == y.raw_pattern
            })
    }

    /// Compare the effective ordered rules and the policy's path interpretation.
    pub fn same_configuration(&self, other: &Self) -> bool {
        self.remote_paths == other.remote_paths
            && (Arc::ptr_eq(&self.layers, &other.layers)
                || (self.layers.len() == other.layers.len()
                    && self
                        .layers
                        .iter()
                        .zip(other.layers.iter())
                        .all(|(a, b)| Self::layers_equal(a, b))))
    }

    /// Combine two policies using strict lattice meet (`Deny > Ask > None > Allow`).
    pub fn tighten_with(&self, live: &PermissionPolicy) -> PermissionPolicy {
        let empty = Vec::new();
        let left = if self.layers.is_empty() {
            std::slice::from_ref(&empty)
        } else {
            self.layers.as_slice()
        };
        let right = if live.layers.is_empty() {
            std::slice::from_ref(&empty)
        } else {
            live.layers.as_slice()
        };
        let mut combined = Vec::with_capacity(left.len() + right.len());
        combined.extend(left.iter().cloned());
        for layer in right {
            if !combined
                .iter()
                .any(|existing| Self::layers_equal(existing, layer))
            {
                combined.push(layer.clone());
            }
        }
        PermissionPolicy {
            layers: Arc::new(combined),
            remote_paths: self.remote_paths || live.remote_paths,
        }
    }

    pub fn blocked_read_globs(&self, phase: &ReadGuardPhase) -> Vec<String> {
        if matches!(phase, ReadGuardPhase::WriteOnly) {
            return vec!["**/*".into()];
        }
        let mut out = Vec::new();
        let mut offset = 0usize;
        for layer in self.layers.iter() {
            for (local_idx, rule) in layer.iter().enumerate() {
                let index = offset + local_idx;
                if !matches!(rule.tool, RuleTool::Read | RuleTool::Any) {
                    continue;
                }
                let Some(pattern) = rule.raw_pattern.clone() else {
                    continue;
                };
                let exclude = match rule.action {
                    RuleAction::Deny => true,
                    RuleAction::Ask => match phase {
                        ReadGuardPhase::Preview | ReadGuardPhase::WriteOnly => true,
                        ReadGuardPhase::Execute(set) => !set.allows_rule_call_wide(index),
                    },
                    RuleAction::Allow => false,
                };
                if exclude {
                    out.push(pattern);
                }
            }
            offset += layer.len();
        }
        out
    }

    pub fn evaluate(&self, access: &ToolAccess, cwd: &Path) -> Option<PolicyVerdict> {
        self.evaluate_all(std::slice::from_ref(access), cwd).verdict
    }

    pub fn evaluate_all(&self, accesses: &[ToolAccess], cwd: &Path) -> PolicyEvaluation {
        let has_non_read = accesses
            .iter()
            .any(|access| !matches!(access, ToolAccess::Read(_)));
        combine_evaluations(accesses.iter().map(|access| match access {
            ToolAccess::Bash(command) => PolicyEvaluation {
                verdict: self.evaluate_bash(command),
                ask_matches: Vec::new(),
            },
            ToolAccess::Edit(path) => self.evaluate_path_inner(path, cwd, RuleTool::Edit),
            ToolAccess::Read(Some(path)) => {
                let mut ev = self.evaluate_path_inner(path, cwd, RuleTool::Read);
                if has_non_read && ev.verdict.is_none() {
                    ev.verdict = Some(PolicyVerdict::Allow);
                }
                ev
            }
            ToolAccess::Read(None) => {
                let mut ev = self.evaluate_pathless(RuleTool::Read);
                if has_non_read && ev.verdict.is_none() {
                    ev.verdict = Some(PolicyVerdict::Allow);
                }
                ev
            }
            ToolAccess::Mcp { server, tool } => self.evaluate_mcp(server, tool),
        }))
    }

    fn evaluate_layers<F>(&self, mut eval_layer: F) -> PolicyEvaluation
    where
        F: FnMut(&[CompiledRule], usize) -> PolicyEvaluation,
    {
        let mut offset = 0usize;
        combine_evaluations(self.layers.iter().map(|layer| {
            let ev = eval_layer(layer, offset);
            offset += layer.len();
            ev
        }))
    }

    fn evaluate_path_inner(&self, path: &Path, cwd: &Path, tool: RuleTool) -> PolicyEvaluation {
        self.evaluate_path_in_mode(path, cwd, tool, self.remote_paths)
    }

    fn evaluate_path_in_mode(
        &self,
        path: &Path,
        cwd: &Path,
        tool: RuleTool,
        remote_paths: bool,
    ) -> PolicyEvaluation {
        let canonical = if remote_paths {
            None
        } else {
            canonicalize_nearest_existing(path).ok()
        };
        let exact = canonical
            .clone()
            .unwrap_or_else(|| normalize_lexically(path));
        self.evaluate_layers(|layer, offset| {
            Self::evaluate_path_layer(
                layer,
                offset,
                path,
                cwd,
                canonical.as_deref(),
                &exact,
                tool,
                remote_paths,
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn evaluate_path_layer(
        rules: &[CompiledRule],
        offset: usize,
        path: &Path,
        cwd: &Path,
        canonical: Option<&Path>,
        exact: &Path,
        tool: RuleTool,
        remote: bool,
    ) -> PolicyEvaluation {
        let mut verdict = None;
        let mut ask_matches = Vec::new();
        for (local_idx, rule) in rules.iter().enumerate() {
            let index = offset + local_idx;
            if !tool_applies(rule.tool, tool) {
                continue;
            }
            if !path_rule_matches(rule, path, cwd, canonical, remote) {
                continue;
            }
            match rule.action {
                RuleAction::Deny => {
                    verdict = Some(PolicyVerdict::Deny(rule_reason(rule, index, "denied")));
                }
                RuleAction::Ask => {
                    let scope = if rule.raw_pattern.is_none() {
                        ApprovalScope::CallWide
                    } else {
                        ApprovalScope::Exact(exact.to_path_buf())
                    };
                    ask_matches.push(AskMatch {
                        rule_index: index,
                        scope,
                    });
                    if !matches!(verdict, Some(PolicyVerdict::Deny(_))) {
                        verdict = Some(PolicyVerdict::Ask(rule_reason(rule, index, "ask")));
                    }
                }
                RuleAction::Allow => {
                    if verdict.is_none() {
                        verdict = Some(PolicyVerdict::Allow);
                    }
                }
            }
        }
        if matches!(verdict, Some(PolicyVerdict::Deny(_))) {
            ask_matches.clear();
        }
        PolicyEvaluation {
            verdict,
            ask_matches,
        }
    }

    fn evaluate_pathless(&self, tool: RuleTool) -> PolicyEvaluation {
        self.evaluate_layers(|layer, offset| Self::evaluate_pathless_layer(layer, offset, tool))
    }

    fn evaluate_pathless_layer(
        rules: &[CompiledRule],
        offset: usize,
        tool: RuleTool,
    ) -> PolicyEvaluation {
        let mut verdict = None;
        let mut ask_matches = Vec::new();
        for (local_idx, rule) in rules.iter().enumerate() {
            let index = offset + local_idx;
            if !tool_applies(rule.tool, tool) {
                continue;
            }
            if rule.raw_pattern.is_some() {
                continue;
            }
            match rule.action {
                RuleAction::Deny => {
                    verdict = Some(PolicyVerdict::Deny(rule_reason(rule, index, "denied")));
                }
                RuleAction::Ask => {
                    ask_matches.push(AskMatch {
                        rule_index: index,
                        scope: ApprovalScope::CallWide,
                    });
                    if !matches!(verdict, Some(PolicyVerdict::Deny(_))) {
                        verdict = Some(PolicyVerdict::Ask(rule_reason(rule, index, "ask")));
                    }
                }
                RuleAction::Allow => {
                    if verdict.is_none() {
                        verdict = Some(PolicyVerdict::Allow);
                    }
                }
            }
        }
        if matches!(verdict, Some(PolicyVerdict::Deny(_))) {
            ask_matches.clear();
        }
        PolicyEvaluation {
            verdict,
            ask_matches,
        }
    }

    fn evaluate_mcp(&self, server: &str, tool: &str) -> PolicyEvaluation {
        self.evaluate_layers(|layer, offset| Self::evaluate_mcp_layer(layer, offset, server, tool))
    }

    fn evaluate_mcp_layer(
        rules: &[CompiledRule],
        offset: usize,
        server: &str,
        tool: &str,
    ) -> PolicyEvaluation {
        let qualified = format!("{server}__{tool}");
        let mut verdict = None;
        for (local_idx, rule) in rules.iter().enumerate() {
            let index = offset + local_idx;
            if !tool_applies(rule.tool, RuleTool::Mcp) {
                continue;
            }
            if !mcp_rule_matches(rule, &qualified) {
                continue;
            }
            match rule.action {
                RuleAction::Deny => {
                    verdict = Some(PolicyVerdict::Deny(rule_reason(rule, index, "denied")));
                }
                RuleAction::Ask => {
                    if !matches!(verdict, Some(PolicyVerdict::Deny(_))) {
                        verdict = Some(PolicyVerdict::Ask(rule_reason(rule, index, "ask")));
                    }
                }
                RuleAction::Allow => {
                    if verdict.is_none() {
                        verdict = Some(PolicyVerdict::Allow);
                    }
                }
            }
        }
        PolicyEvaluation {
            verdict,
            ask_matches: Vec::new(),
        }
    }

    fn evaluate_bash(&self, command: &str) -> Option<PolicyVerdict> {
        self.evaluate_layers(|layer, offset| PolicyEvaluation {
            verdict: Self::evaluate_bash_layer(layer, offset, command),
            ask_matches: Vec::new(),
        })
        .verdict
    }

    fn evaluate_bash_layer(
        rules: &[CompiledRule],
        offset: usize,
        command: &str,
    ) -> Option<PolicyVerdict> {
        match split_shell_commands(command) {
            None => {
                if rules.iter().any(|r| {
                    matches!(r.action, RuleAction::Deny)
                        && matches!(r.tool, RuleTool::Bash | RuleTool::Any)
                }) {
                    Some(PolicyVerdict::Deny(
                        "command could not be parsed, fail closed".to_string(),
                    ))
                } else if rules.iter().any(|r| {
                    matches!(r.action, RuleAction::Ask)
                        && matches!(r.tool, RuleTool::Bash | RuleTool::Any)
                }) {
                    Some(PolicyVerdict::Ask(
                        "command could not be parsed".to_string(),
                    ))
                } else {
                    None
                }
            }
            Some(segments) if segments.is_empty() => {
                Self::evaluate_bash_segment_layer(rules, offset, "")
            }
            Some(segments) => {
                combine_evaluations(segments.into_iter().map(|segment| PolicyEvaluation {
                    verdict: Self::evaluate_bash_segment_layer(rules, offset, &segment),
                    ask_matches: Vec::new(),
                }))
                .verdict
            }
        }
    }

    fn evaluate_bash_segment_layer(
        rules: &[CompiledRule],
        offset: usize,
        segment: &str,
    ) -> Option<PolicyVerdict> {
        let command = segment.trim_start();
        let mut verdict = None;
        for (local_idx, rule) in rules.iter().enumerate() {
            let index = offset + local_idx;
            if !matches!(rule.tool, RuleTool::Bash | RuleTool::Any) {
                continue;
            }
            if !command_rule_matches(rule, command) {
                continue;
            }
            match rule.action {
                RuleAction::Deny => {
                    return Some(PolicyVerdict::Deny(rule_reason(rule, index, "denied")));
                }
                RuleAction::Ask => {
                    if !matches!(verdict, Some(PolicyVerdict::Deny(_))) {
                        verdict = Some(PolicyVerdict::Ask(rule_reason(rule, index, "ask")));
                    }
                }
                RuleAction::Allow => {
                    if verdict.is_none() {
                        verdict = Some(PolicyVerdict::Allow);
                    }
                }
            }
        }
        verdict
    }
}

impl SessionPolicy {
    pub fn bash_verdict(&self) -> Option<PolicyVerdict> {
        if self.bash_enforcement == BashEnforcement::RequireSandbox && !self.sandbox_available {
            Some(PolicyVerdict::Deny(
                "bash disabled: bash_requires_sandbox is set and no OS sandbox is available".into(),
            ))
        } else {
            None
        }
    }

    pub fn tighten_with(&self, live: &SessionPolicy) -> SessionPolicy {
        let bash_enforcement = match (self.bash_enforcement, live.bash_enforcement) {
            (BashEnforcement::RequireSandbox, _) | (_, BashEnforcement::RequireSandbox) => {
                BashEnforcement::RequireSandbox
            }
            (BashEnforcement::Unrestricted, BashEnforcement::Unrestricted) => {
                BashEnforcement::Unrestricted
            }
        };
        let sandbox_available = self.sandbox_available && live.sandbox_available;
        let enforce_workspace_boundary =
            self.enforce_workspace_boundary || live.enforce_workspace_boundary;

        let policy = self.policy.tighten_with(&live.policy);
        let normalize_roots = |roots: &[PathBuf]| -> Vec<PathBuf> {
            roots
                .iter()
                .map(|root| policy.path_identity(root))
                .collect()
        };
        let self_canon = normalize_roots(&self.writable_roots);
        let live_canon = normalize_roots(&live.writable_roots);
        let mut candidates = Vec::new();
        for s in &self_canon {
            for l in &live_canon {
                let candidate = if s == l || s.starts_with(l) {
                    Some(s.clone())
                } else if l.starts_with(s) {
                    Some(l.clone())
                } else {
                    None
                };
                if let Some(c) = candidate {
                    if !candidates.contains(&c) {
                        candidates.push(c);
                    }
                }
            }
        }
        let writable_roots = candidates
            .iter()
            .enumerate()
            .filter(|(i, c)| {
                !candidates
                    .iter()
                    .enumerate()
                    .any(|(j, other)| *i != j && c.starts_with(other))
            })
            .map(|(_, c)| c.clone())
            .collect();

        SessionPolicy {
            policy,
            writable_roots,
            enforce_workspace_boundary,
            bash_enforcement,
            sandbox_available,
        }
    }
}

fn compile_rule(index: usize, rule: &PermissionRule) -> Result<CompiledRule, PolicyCompileError> {
    let Some(pattern) = rule.pattern.as_deref() else {
        return Ok(CompiledRule {
            action: rule.action,
            tool: rule.tool,
            path_matchers: Vec::new(),
            command_matcher: None,
            mcp_matcher: None,
            raw_pattern: None,
        });
    };
    let map_err = |source| PolicyCompileError::InvalidGlob {
        index,
        pattern: pattern.to_string(),
        source,
    };
    let mut path_matchers = Vec::new();
    let mut command_matcher = None;
    let mut mcp_matcher = None;
    if matches!(rule.tool, RuleTool::Read | RuleTool::Edit | RuleTool::Any) {
        path_matchers.push(
            GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .map_err(map_err)?
                .compile_matcher(),
        );
        if let Some(stripped) = pattern.strip_prefix("**/") {
            if !stripped.is_empty() {
                path_matchers.push(
                    GlobBuilder::new(stripped)
                        .literal_separator(true)
                        .build()
                        .map_err(map_err)?
                        .compile_matcher(),
                );
            }
        }
    }
    if matches!(rule.tool, RuleTool::Bash | RuleTool::Any) {
        command_matcher = Some(
            GlobBuilder::new(pattern)
                .literal_separator(false)
                .build()
                .map_err(map_err)?
                .compile_matcher(),
        );
    }
    if matches!(rule.tool, RuleTool::Mcp | RuleTool::Any) {
        mcp_matcher = Some(
            GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .map_err(map_err)?
                .compile_matcher(),
        );
    }
    Ok(CompiledRule {
        action: rule.action,
        tool: rule.tool,
        path_matchers,
        command_matcher,
        mcp_matcher,
        raw_pattern: Some(pattern.to_string()),
    })
}

fn tool_applies(rule: RuleTool, context: RuleTool) -> bool {
    matches!(rule, RuleTool::Any) || rule == context
}

fn path_rule_matches(
    rule: &CompiledRule,
    path: &Path,
    cwd: &Path,
    canonical: Option<&Path>,
    remote: bool,
) -> bool {
    if rule.raw_pattern.is_none() {
        return true;
    }
    if rule.path_matchers.is_empty() {
        return false;
    }
    let matches = |candidate: &Path, root: &Path| {
        path_match_forms(candidate, root).iter().any(|form| {
            rule.path_matchers
                .iter()
                .any(|matcher| matcher.is_match(form))
        })
    };
    // A native alias must not hide a restriction on the requested spelling.
    // Only the resolved target may confer an Allow through a symlink.
    let requested = normalize_lexically(path);
    if remote {
        return matches(&requested, &normalize_lexically(cwd));
    }
    if rule.action != RuleAction::Allow && matches(&requested, &normalize_lexically(cwd)) {
        return true;
    }
    let root = canonicalize_nearest_existing(cwd).unwrap_or_else(|_| normalize_lexically(cwd));
    if matches(canonical.unwrap_or(&requested), &root) {
        return true;
    }
    // A physical request under a symlink cwd can have aliases in both the
    // parent and leaf. Keep the requested leaf with either parent spelling.
    rule.action != RuleAction::Allow
        && canonical.is_some_and(|target| target != requested)
        && (matches(&requested, &root)
            || crate::paths::canonical_directory_entry(&requested)
                .is_ok_and(|entry| matches(&entry, &root)))
}

fn command_rule_matches(rule: &CompiledRule, command: &str) -> bool {
    match &rule.raw_pattern {
        None => true,
        Some(_) => rule
            .command_matcher
            .as_ref()
            .is_some_and(|matcher| matcher.is_match(command)),
    }
}

fn mcp_rule_matches(rule: &CompiledRule, qualified: &str) -> bool {
    match &rule.raw_pattern {
        None => true,
        Some(_) => rule
            .mcp_matcher
            .as_ref()
            .is_some_and(|matcher| matcher.is_match(qualified)),
    }
}

fn path_match_forms(path: &Path, cwd: &Path) -> Vec<String> {
    let mut forms = vec![path_to_unix(path)];
    if let Ok(rel) = path.strip_prefix(cwd) {
        let rel_s = path_to_unix(rel);
        if rel_s.is_empty() || rel_s == "." {
            forms.push(".".into());
            forms.push("./".into());
        } else {
            forms.push(rel_s.clone());
            forms.push(format!("./{rel_s}"));
        }
    }
    forms
}

fn rule_reason(rule: &CompiledRule, index: usize, kind: &str) -> String {
    match &rule.raw_pattern {
        Some(pattern) => format!("{kind} by permission rule {index} ({pattern})"),
        None => format!("{kind} by permission rule {index}"),
    }
}

fn combine_evaluations<I>(evals: I) -> PolicyEvaluation
where
    I: IntoIterator<Item = PolicyEvaluation>,
{
    let mut total = 0usize;
    let mut deny: Option<String> = None;
    let mut ask_reason: Option<String> = None;
    let mut ask_matches = Vec::new();
    let mut allow_count = 0usize;
    for ev in evals {
        total += 1;
        match ev.verdict {
            Some(PolicyVerdict::Deny(reason)) => {
                if deny.is_none() {
                    deny = Some(reason);
                }
            }
            Some(PolicyVerdict::Ask(reason)) => {
                if ask_reason.is_none() {
                    ask_reason = Some(reason);
                }
                ask_matches.extend(ev.ask_matches);
            }
            Some(PolicyVerdict::Allow) => {
                allow_count += 1;
            }
            None => {}
        }
    }
    if total == 0 {
        return PolicyEvaluation {
            verdict: None,
            ask_matches: Vec::new(),
        };
    }
    if let Some(reason) = deny {
        return PolicyEvaluation {
            verdict: Some(PolicyVerdict::Deny(reason)),
            ask_matches: Vec::new(),
        };
    }
    if let Some(reason) = ask_reason {
        return PolicyEvaluation {
            verdict: Some(PolicyVerdict::Ask(reason)),
            ask_matches,
        };
    }
    if allow_count == total {
        return PolicyEvaluation {
            verdict: Some(PolicyVerdict::Allow),
            ask_matches: Vec::new(),
        };
    }
    PolicyEvaluation {
        verdict: None,
        ask_matches: Vec::new(),
    }
}

pub fn split_shell_commands(command: &str) -> Option<Vec<String>> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut chars = command.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some(escaped) => {
                    current.push(ch);
                    current.push(escaped);
                }
                None => current.push(ch),
            }
            continue;
        }
        if in_single {
            current.push(ch);
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        if in_double {
            if ch == '`' || (ch == '$' && chars.peek() == Some(&'(')) {
                return None;
            }
            current.push(ch);
            if ch == '"' {
                in_double = false;
            }
            continue;
        }
        match ch {
            '\'' => {
                in_single = true;
                current.push(ch);
            }
            '"' => {
                in_double = true;
                current.push(ch);
            }
            '`' => return None,
            '$' if chars.peek() == Some(&'(') => return None,
            ';' | '\n' | '\r' => push_segment(&mut segments, &mut current),
            '&' => {
                if chars.peek() == Some(&'&') {
                    chars.next();
                }
                push_segment(&mut segments, &mut current);
            }
            '|' => {
                if chars.peek() == Some(&'|') {
                    chars.next();
                }
                push_segment(&mut segments, &mut current);
            }
            _ => current.push(ch),
        }
    }
    if in_single || in_double {
        return None;
    }
    push_segment(&mut segments, &mut current);
    Some(segments)
}

fn push_segment(segments: &mut Vec<String>, current: &mut String) {
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        segments.push(trimmed.to_string());
    }
    current.clear();
}

pub fn accesses_for(cwd: &Path, tool: &str, args: &serde_json::Value) -> Vec<ToolAccess> {
    accesses_for_with_home(cwd, None, tool, args)
}

pub fn accesses_for_with_home(
    cwd: &Path,
    session_home: Option<&Path>,
    tool: &str,
    args: &serde_json::Value,
) -> Vec<ToolAccess> {
    match tool {
        "write_file" => args
            .get("path")
            .and_then(|v| v.as_str())
            .map(|p| {
                vec![ToolAccess::Edit(crate::paths::resolve_session_path(
                    cwd,
                    session_home,
                    p,
                ))]
            })
            .unwrap_or_default(),
        "edit_file" => args
            .get("file_path")
            .and_then(|v| v.as_str())
            .map(|p| {
                let path = crate::paths::resolve_session_path(cwd, session_home, p);
                vec![ToolAccess::Read(Some(path.clone())), ToolAccess::Edit(path)]
            })
            .unwrap_or_default(),
        "bash" => args
            .get("command")
            .and_then(|v| v.as_str())
            .map(|c| vec![ToolAccess::Bash(c.to_string())])
            .unwrap_or_default(),
        "get_task_output" | "kill_task" => vec![],
        "read_file" => args
            .get("target_file")
            .and_then(|v| v.as_str())
            .map(|p| {
                vec![ToolAccess::Read(Some(crate::paths::resolve_session_path(
                    cwd,
                    session_home,
                    p,
                )))]
            })
            .unwrap_or_default(),
        "list_dir" => args
            .get("target_directory")
            .and_then(|v| v.as_str())
            .map(|p| {
                vec![ToolAccess::Read(Some(crate::paths::resolve_session_path(
                    cwd,
                    session_home,
                    p,
                )))]
            })
            .unwrap_or_default(),
        "grep" => vec![ToolAccess::Read(
            args.get("path")
                .and_then(|v| v.as_str())
                .map(|p| crate::paths::resolve_session_path(cwd, session_home, p)),
        )],
        _ => vec![],
    }
}

pub fn within_write_boundary(path: &Path, cwd: &Path, writable_roots: &[PathBuf]) -> bool {
    let Ok(target) = canonicalize_nearest_existing(path) else {
        return false;
    };
    std::iter::once(cwd)
        .chain(writable_roots.iter().map(PathBuf::as_path))
        .any(|root| {
            canonicalize_nearest_existing(root)
                .is_ok_and(|canonical_root| target.starts_with(&canonical_root))
        })
}

/// Native membership test. It canonicalizes on this machine; do not use it to
/// prove a remote workspace identity.
pub fn path_within_roots(path: &Path, roots: &[PathBuf]) -> bool {
    let Some((primary, extra)) = roots.split_first() else {
        return false;
    };
    within_write_boundary(path, primary, extra)
}

/// Root to anchor a no-follow walk. Lexical containment wins so a symlink leaf
/// is not rewritten to its target before `O_NOFOLLOW`.
pub fn anchored_workspace_root<'a>(path: &Path, roots: &'a [PathBuf]) -> Option<&'a Path> {
    if let Some(root) = roots
        .iter()
        .find(|root| crate::anchored::is_lexical_under(root, path))
    {
        return Some(root.as_path());
    }
    roots
        .iter()
        .find(|root| crate::anchored::relative_to_root(root, path).is_ok())
        .map(PathBuf::as_path)
}

pub fn default_sensitive_rules() -> Vec<PermissionRule> {
    const PATTERNS: &[&str] = &[
        "**/.env",
        "**/.env.*",
        "**/*.pem",
        "**/*.key",
        "**/.ssh/**",
        "**/.aws/**",
    ];
    let mut rules = Vec::with_capacity(PATTERNS.len() * 2);
    for pattern in PATTERNS {
        for tool in [RuleTool::Read, RuleTool::Edit] {
            rules.push(PermissionRule {
                action: RuleAction::Deny,
                tool,
                pattern: Some((*pattern).to_string()),
            });
        }
    }
    rules
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_alias_checks_requested_and_stored_spellings() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::write(cwd.join("Foo.rs"), "old").unwrap();
        let requested = cwd.join("foo.rs");
        let aliases = requested.try_exists().unwrap();
        for (pattern, denied) in [("foo.rs", true), ("Foo.rs", aliases)] {
            let policy = PermissionPolicy::compile(&[PermissionRule {
                action: RuleAction::Deny,
                tool: RuleTool::Edit,
                pattern: Some(pattern.into()),
            }])
            .unwrap();
            let verdict = policy.evaluate(&ToolAccess::Edit(requested.clone()), cwd);
            assert_eq!(matches!(verdict, Some(PolicyVerdict::Deny(_))), denied);
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_cwd_checks_requested_leaf_under_physical_root_for_restrictions() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let physical = root.join("real");
        let cwd = root.join("link");
        std::fs::create_dir(&physical).unwrap();
        symlink(&physical, &cwd).unwrap();
        std::fs::write(physical.join("Foo.rs"), "old").unwrap();
        let requested = physical.join("foo.rs");
        if !requested.try_exists().unwrap() {
            // Exercise the same requested vs resolved spelling on case-sensitive volumes.
            symlink("Foo.rs", &requested).unwrap();
        }
        std::fs::create_dir(physical.join("Src")).unwrap();
        std::fs::write(physical.join("Src/Foo.rs"), "old").unwrap();
        if !physical.join("src").try_exists().unwrap() {
            symlink("Src", physical.join("src")).unwrap();
        }
        if !physical.join("src/foo.rs").try_exists().unwrap() {
            symlink("Foo.rs", physical.join("Src/foo.rs")).unwrap();
        }
        for (relative, pattern) in [
            ("foo.rs", "foo.rs"),
            ("foo.rs", "./foo.rs"),
            ("src/foo.rs", "src/foo.rs"),
            ("src/foo.rs", "./src/foo.rs"),
            ("src/foo.rs", "Src/foo.rs"),
            ("src/foo.rs", "./Src/foo.rs"),
        ] {
            let absolute = ToolAccess::Edit(physical.join(relative));
            for action in [RuleAction::Deny, RuleAction::Ask, RuleAction::Allow] {
                let policy = PermissionPolicy::compile(&[PermissionRule {
                    action,
                    tool: RuleTool::Edit,
                    pattern: Some(pattern.into()),
                }])
                .unwrap();
                let verdict = policy.evaluate(&absolute, &cwd);
                assert_eq!(
                    verdict,
                    policy.evaluate(&ToolAccess::Edit(cwd.join(relative)), &cwd)
                );
                match action {
                    RuleAction::Deny => assert!(matches!(verdict, Some(PolicyVerdict::Deny(_)))),
                    RuleAction::Ask => assert!(matches!(verdict, Some(PolicyVerdict::Ask(_)))),
                    RuleAction::Allow => assert_eq!(verdict, None),
                }
                assert_eq!(policy.with_remote_paths().evaluate(&absolute, &cwd), None);
            }
        }
    }

    #[test]
    fn deny_beats_allow_regardless_of_rule_order() {
        let policy = PermissionPolicy::compile(&[
            PermissionRule {
                action: RuleAction::Allow,
                tool: RuleTool::Edit,
                pattern: Some("**/*.rs".into()),
            },
            PermissionRule {
                action: RuleAction::Deny,
                tool: RuleTool::Edit,
                pattern: Some("**/secret.rs".into()),
            },
        ])
        .unwrap();
        let cwd = std::env::temp_dir();
        let verdict = policy.evaluate(&ToolAccess::Edit(cwd.join("src/secret.rs")), &cwd);
        assert!(matches!(verdict, Some(PolicyVerdict::Deny(_))));
        let verdict = policy.evaluate(&ToolAccess::Edit(cwd.join("src/main.rs")), &cwd);
        assert!(matches!(verdict, Some(PolicyVerdict::Allow)));
    }

    #[test]
    fn deny_applies_to_read_tools_too() {
        let policy = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Read,
            pattern: Some("**/.env".into()),
        }])
        .unwrap();
        let cwd = std::env::temp_dir();
        assert!(matches!(
            policy.evaluate(&ToolAccess::Read(Some(cwd.join(".env"))), &cwd),
            Some(PolicyVerdict::Deny(_))
        ));
    }

    #[test]
    fn bash_chain_is_denied_when_any_segment_matches() {
        let policy = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Bash,
            pattern: Some("rm *".into()),
        }])
        .unwrap();
        let cwd = std::env::temp_dir();
        let verdict = policy.evaluate(&ToolAccess::Bash("echo ok && rm -rf /tmp/x".into()), &cwd);
        assert!(matches!(verdict, Some(PolicyVerdict::Deny(_))));
    }

    #[test]
    fn undecomposable_bash_with_deny_rule_fails_closed_to_deny() {
        let policy = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Bash,
            pattern: Some("rm *".into()),
        }])
        .unwrap();
        let cwd = std::env::temp_dir();
        let verdict = policy.evaluate(&ToolAccess::Bash("$(cat /etc/passwd)".into()), &cwd);
        assert!(matches!(verdict, Some(PolicyVerdict::Deny(_))));
    }

    #[test]
    fn undecomposable_bash_with_only_ask_rule_is_ask() {
        let policy = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Ask,
            tool: RuleTool::Bash,
            pattern: Some("rm *".into()),
        }])
        .unwrap();
        let cwd = std::env::temp_dir();
        let verdict = policy.evaluate(&ToolAccess::Bash("$(cat /etc/passwd)".into()), &cwd);
        assert!(matches!(verdict, Some(PolicyVerdict::Ask(_))));
    }

    #[test]
    fn invalid_deny_glob_rejects_policy_compilation() {
        let result = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Read,
            pattern: Some("[".into()),
        }]);
        assert!(result.is_err());
    }

    #[test]
    fn gitignore_glob_matches_nested_and_cwd_env() {
        let policy = PermissionPolicy::compile(&[
            PermissionRule {
                action: RuleAction::Deny,
                tool: RuleTool::Read,
                pattern: Some("**/.env".into()),
            },
            PermissionRule {
                action: RuleAction::Deny,
                tool: RuleTool::Read,
                pattern: Some("**/*.pem".into()),
            },
        ])
        .unwrap();
        let cwd = std::env::temp_dir();
        for path in [
            cwd.join(".env"),
            cwd.join("src/.env"),
            cwd.join("a/b/.env"),
            cwd.join("x.pem"),
        ] {
            assert!(
                matches!(
                    policy.evaluate(&ToolAccess::Read(Some(path.clone())), &cwd),
                    Some(PolicyVerdict::Deny(_))
                ),
                "expected deny for {}",
                path.display()
            );
        }
        assert!(matches!(
            policy.evaluate(&ToolAccess::Read(Some(cwd.join("./.env"))), &cwd),
            Some(PolicyVerdict::Deny(_))
        ));
    }

    #[test]
    fn basename_only_forms_are_not_used() {
        let policy = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Read,
            pattern: Some("id_rsa".into()),
        }])
        .unwrap();
        let cwd = std::env::temp_dir();
        assert!(policy
            .evaluate(&ToolAccess::Read(Some(cwd.join("id_rsa"))), &cwd)
            .is_some());
        assert!(
            policy
                .evaluate(&ToolAccess::Read(Some(cwd.join("src/id_rsa"))), &cwd)
                .is_none(),
            "must not match nested basename-only"
        );
    }

    #[test]
    fn default_path_policy_does_not_disable_bash() {
        let policy = PermissionPolicy::compile(&default_sensitive_rules()).unwrap();
        let session = SessionPolicy {
            policy,
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: BashEnforcement::Unrestricted,
            sandbox_available: false,
        };
        assert!(session.bash_verdict().is_none());
        let cwd = std::env::temp_dir();
        assert!(session
            .policy
            .evaluate(&ToolAccess::Bash("echo hi".into()), &cwd)
            .is_none());
        assert!(matches!(
            session
                .policy
                .evaluate(&ToolAccess::Read(Some(cwd.join(".env"))), &cwd),
            Some(PolicyVerdict::Deny(_))
        ));
    }

    #[test]
    fn explicit_bash_requires_sandbox_denies_all_bash_without_sandbox() {
        let session = SessionPolicy {
            policy: PermissionPolicy::default(),
            writable_roots: vec![],
            enforce_workspace_boundary: false,
            bash_enforcement: BashEnforcement::RequireSandbox,
            sandbox_available: false,
        };
        assert!(matches!(
            session.bash_verdict(),
            Some(PolicyVerdict::Deny(_))
        ));
    }

    #[test]
    fn write_boundary_contains_cwd_and_extra_roots() {
        let cwd = std::env::temp_dir();
        assert!(within_write_boundary(&cwd.join("a/b.rs"), &cwd, &[]));
        assert!(!within_write_boundary(
            std::path::Path::new("/etc/passwd"),
            &cwd,
            &[]
        ));
        assert!(within_write_boundary(
            std::path::Path::new("/etc/hosts"),
            &cwd,
            &[std::path::PathBuf::from("/etc")],
        ));
    }

    #[test]
    fn write_boundary_rejects_dotdot_and_symlink_escape() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        assert!(!within_write_boundary(&cwd.join("../outside.rs"), cwd, &[]));
        let inside = cwd.join("inside");
        std::fs::create_dir(&inside).unwrap();
        let link = cwd.join("link");
        std::os::unix::fs::symlink("/etc", &link).unwrap();
        assert!(!within_write_boundary(&link.join("passwd"), cwd, &[]));
        let dangling = cwd.join("dangling");
        std::os::unix::fs::symlink("/tmp/tandrio-missing-root", &dangling).unwrap();
        assert!(!within_write_boundary(&dangling.join("file.txt"), cwd, &[]));
    }

    #[test]
    fn patternless_read_matches_pathless_grep_only() {
        let policy = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Ask,
            tool: RuleTool::Read,
            pattern: None,
        }])
        .unwrap();
        let cwd = std::env::temp_dir();
        assert!(matches!(
            policy.evaluate(&ToolAccess::Read(None), &cwd),
            Some(PolicyVerdict::Ask(_))
        ));
        let patterned = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Read,
            pattern: Some("**/.env".into()),
        }])
        .unwrap();
        assert!(patterned.evaluate(&ToolAccess::Read(None), &cwd).is_none());
    }

    #[test]
    fn edit_file_accesses_include_read_and_edit() {
        let cwd = std::env::temp_dir();
        let accesses = accesses_for(
            &cwd,
            "edit_file",
            &serde_json::json!({"file_path": "note.txt"}),
        );
        assert_eq!(accesses.len(), 2);
        assert!(matches!(accesses[0], ToolAccess::Read(Some(_))));
        assert!(matches!(accesses[1], ToolAccess::Edit(_)));
    }

    #[test]
    fn tighten_with_merges_strictly_and_ignores_live_allow_rules() {
        let dir = tempfile::tempdir().unwrap();
        let root_a = dir.path().join("a");
        let root_b = dir.path().join("b");
        let root_b_sub = root_b.join("sub");
        let root_c = dir.path().join("c");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b_sub).unwrap();
        std::fs::create_dir_all(&root_c).unwrap();
        let link_b = dir.path().join("link_b");
        std::os::unix::fs::symlink(&root_b, &link_b).unwrap();

        let saved = SessionPolicy {
            policy: PermissionPolicy::compile(&[
                PermissionRule {
                    action: RuleAction::Allow,
                    tool: RuleTool::Edit,
                    pattern: Some("src/**".into()),
                },
                PermissionRule {
                    action: RuleAction::Ask,
                    tool: RuleTool::Bash,
                    pattern: Some("git *".into()),
                },
            ])
            .unwrap(),
            writable_roots: vec![root_a.clone(), link_b],
            enforce_workspace_boundary: false,
            bash_enforcement: BashEnforcement::Unrestricted,
            sandbox_available: true,
        };

        let live = SessionPolicy {
            policy: PermissionPolicy::compile(&[
                // Looser Allow must NOT be copied onto saved.
                PermissionRule {
                    action: RuleAction::Allow,
                    tool: RuleTool::Bash,
                    pattern: Some("git *".into()),
                },
                PermissionRule {
                    action: RuleAction::Allow,
                    tool: RuleTool::Read,
                    pattern: Some("**/*.secret".into()),
                },
                // Stricter Ask and Deny MUST be appended.
                PermissionRule {
                    action: RuleAction::Deny,
                    tool: RuleTool::Edit,
                    pattern: Some("src/locked.rs".into()),
                },
                PermissionRule {
                    action: RuleAction::Ask,
                    tool: RuleTool::Edit,
                    pattern: Some("src/main.rs".into()),
                },
            ])
            .unwrap(),
            writable_roots: vec![root_b_sub.clone(), root_c],
            enforce_workspace_boundary: true,
            bash_enforcement: BashEnforcement::RequireSandbox,
            sandbox_available: false,
        };

        let tightened = saved.tighten_with(&live);
        assert_eq!(tightened.bash_enforcement, BashEnforcement::RequireSandbox);
        assert!(!tightened.sandbox_available);
        assert!(tightened.enforce_workspace_boundary);
        assert!(matches!(
            tightened.bash_verdict(),
            Some(PolicyVerdict::Deny(_))
        ));
        assert_eq!(
            tightened.writable_roots,
            vec![canonicalize_nearest_existing(&root_b_sub).unwrap()]
        );

        let cwd = dir.path();
        assert!(matches!(
            tightened
                .policy
                .evaluate(&ToolAccess::Bash("git status".into()), cwd),
            Some(PolicyVerdict::Ask(_))
        ));
        assert!(tightened
            .policy
            .evaluate(&ToolAccess::Read(Some(cwd.join("x.secret"))), cwd)
            .is_none());
        assert!(matches!(
            tightened
                .policy
                .evaluate(&ToolAccess::Edit(cwd.join("src/locked.rs")), cwd),
            Some(PolicyVerdict::Deny(_))
        ));
        assert!(matches!(
            tightened
                .policy
                .evaluate(&ToolAccess::Edit(cwd.join("src/main.rs")), cwd),
            Some(PolicyVerdict::Ask(_))
        ));
        // Live did not carry saved's `Allow(Edit, "src/**")`, so strict meet revokes
        // the auto-allow and falls back to default approval (`None`).
        assert!(tightened
            .policy
            .evaluate(&ToolAccess::Edit(cwd.join("src/other.rs")), cwd)
            .is_none());
    }

    #[test]
    fn tighten_with_enforces_strict_lattice_meet_for_allow_and_ask_layers() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();

        let make_policy = |rules: Vec<PermissionRule>| SessionPolicy {
            policy: PermissionPolicy::compile(&rules).unwrap(),
            writable_roots: vec![cwd.to_path_buf()],
            enforce_workspace_boundary: true,
            bash_enforcement: BashEnforcement::Unrestricted,
            sandbox_available: true,
        };

        let saved_broad = make_policy(vec![PermissionRule {
            action: RuleAction::Allow,
            tool: RuleTool::Edit,
            pattern: Some("src/**".into()),
        }]);
        let live_narrow = make_policy(vec![PermissionRule {
            action: RuleAction::Allow,
            tool: RuleTool::Edit,
            pattern: Some("src/safe/**".into()),
        }]);
        let live_revoked = make_policy(vec![]);

        let narrowed = saved_broad.tighten_with(&live_narrow);
        assert!(matches!(
            narrowed
                .policy
                .evaluate(&ToolAccess::Edit(cwd.join("src/safe/ok.rs")), cwd),
            Some(PolicyVerdict::Allow)
        ));
        assert!(
            narrowed
                .policy
                .evaluate(&ToolAccess::Edit(cwd.join("src/other.rs")), cwd)
                .is_none(),
            "narrowed live policy must revoke Allow outside intersection"
        );

        let revoked = saved_broad.tighten_with(&live_revoked);
        assert!(
            revoked
                .policy
                .evaluate(&ToolAccess::Edit(cwd.join("src/safe/ok.rs")), cwd)
                .is_none(),
            "empty live policy must revoke saved Allow"
        );

        let default_tightened = SessionPolicy {
            policy: PermissionPolicy::default(),
            ..live_narrow.clone()
        }
        .tighten_with(&live_narrow);
        assert!(default_tightened
            .policy
            .evaluate(&ToolAccess::Edit(cwd.join("src/safe/ok.rs")), cwd)
            .is_none());

        // Independent Ask rules across two layers must emit distinct global rule_index values
        // so ReadGuardPhase / ApprovedAccessSet cannot conflate them.
        let layer0 = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Ask,
            tool: RuleTool::Read,
            pattern: Some("secrets/**".into()),
        }])
        .unwrap();
        let layer1 = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Ask,
            tool: RuleTool::Read,
            pattern: Some("secrets/prod/**".into()),
        }])
        .unwrap();
        let multi = layer0.tighten_with(&layer1);
        let ev = multi.evaluate_all(
            &[ToolAccess::Read(Some(cwd.join("secrets/prod/key.txt")))],
            cwd,
        );
        assert!(matches!(ev.verdict, Some(PolicyVerdict::Ask(_))));
        assert_eq!(ev.ask_matches.len(), 2);
        assert_ne!(
            ev.ask_matches[0].rule_index, ev.ask_matches[1].rule_index,
            "layered ask_matches must preserve disjoint global rule indices"
        );
    }

    #[test]
    fn compound_bash_and_multi_access_and_tighten_enforce_strict_meet() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();

        let bash_echo_only = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Allow,
            tool: RuleTool::Bash,
            pattern: Some("echo *".into()),
        }])
        .unwrap();
        assert_eq!(
            bash_echo_only.evaluate(&ToolAccess::Bash("echo ok".into()), cwd),
            Some(PolicyVerdict::Allow)
        );
        assert_eq!(
            bash_echo_only.evaluate(
                &ToolAccess::Bash("echo ok && rm -rf /tmp/target".into()),
                cwd
            ),
            None,
            "compound bash command with uncovered segment must not be auto-allowed"
        );

        let read_all_only = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Allow,
            tool: RuleTool::Read,
            pattern: Some("**".into()),
        }])
        .unwrap();
        let path = cwd.join("src/lib.rs");
        assert_eq!(
            read_all_only
                .evaluate_all(
                    &[ToolAccess::Read(Some(path.clone())), ToolAccess::Edit(path)],
                    cwd
                )
                .verdict,
            None,
            "Allow(Read) must not auto-allow multi-access tool containing Edit"
        );

        let bash_ls_only = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Allow,
            tool: RuleTool::Bash,
            pattern: Some("ls *".into()),
        }])
        .unwrap();
        let tightened = bash_echo_only.tighten_with(&bash_ls_only);
        assert_eq!(
            tightened.evaluate(&ToolAccess::Bash("echo ok && ls -la".into()), cwd),
            None,
            "tighten_with of disjoint bash allow rules must not allow compound join"
        );
    }

    #[test]
    fn edit_file_allow_edit_allows_while_read_deny_ask_and_read_only_allow_still_hold() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let target = cwd.join("src/lib.rs");

        let allow_edit = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Allow,
            tool: RuleTool::Edit,
            pattern: Some("src/**".into()),
        }])
        .unwrap();
        assert_eq!(
            allow_edit
                .evaluate_all(
                    &[
                        ToolAccess::Read(Some(target.clone())),
                        ToolAccess::Edit(target.clone())
                    ],
                    cwd
                )
                .verdict,
            Some(PolicyVerdict::Allow),
            "Allow(Edit) must auto-allow edit_file when Read has no explicit rule"
        );
        assert_eq!(
            allow_edit.evaluate(&ToolAccess::Read(Some(target.clone())), cwd),
            None,
            "pure Read without explicit rule must remain None"
        );

        let deny_read_allow_edit = PermissionPolicy::compile(&[
            PermissionRule {
                action: RuleAction::Deny,
                tool: RuleTool::Read,
                pattern: Some("src/**".into()),
            },
            PermissionRule {
                action: RuleAction::Allow,
                tool: RuleTool::Edit,
                pattern: Some("src/**".into()),
            },
        ])
        .unwrap();
        assert!(matches!(
            deny_read_allow_edit
                .evaluate_all(
                    &[
                        ToolAccess::Read(Some(target.clone())),
                        ToolAccess::Edit(target.clone())
                    ],
                    cwd
                )
                .verdict,
            Some(PolicyVerdict::Deny(_))
        ));

        let ask_read_allow_edit = PermissionPolicy::compile(&[
            PermissionRule {
                action: RuleAction::Ask,
                tool: RuleTool::Read,
                pattern: Some("src/**".into()),
            },
            PermissionRule {
                action: RuleAction::Allow,
                tool: RuleTool::Edit,
                pattern: Some("src/**".into()),
            },
        ])
        .unwrap();
        assert!(matches!(
            ask_read_allow_edit
                .evaluate_all(
                    &[
                        ToolAccess::Read(Some(target.clone())),
                        ToolAccess::Edit(target)
                    ],
                    cwd
                )
                .verdict,
            Some(PolicyVerdict::Ask(_))
        ));
    }

    #[test]
    fn empty_or_separator_only_bash_respects_patternless_deny_and_ask() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();

        let deny_bash = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Bash,
            pattern: None,
        }])
        .unwrap();
        let ask_any = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Ask,
            tool: RuleTool::Any,
            pattern: None,
        }])
        .unwrap();

        for cmd in ["", "   ", ";", "&&", "\n"] {
            assert!(
                matches!(
                    deny_bash.evaluate(&ToolAccess::Bash(cmd.into()), cwd),
                    Some(PolicyVerdict::Deny(_))
                ),
                "empty/separator command {cmd:?} must be denied"
            );
            assert!(
                matches!(
                    ask_any.evaluate(&ToolAccess::Bash(cmd.into()), cwd),
                    Some(PolicyVerdict::Ask(_))
                ),
                "empty/separator command {cmd:?} must ask"
            );
        }
    }
}
