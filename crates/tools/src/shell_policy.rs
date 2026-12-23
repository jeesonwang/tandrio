//! Shell path policy uses only explicit evidence. Local metadata is collected
//! separately, at the actual file and command authority boundary.
use super::*;
use crate::shell_ast::access::CANDIDATE_LIMIT;
use crate::shell_ast::catastrophic::Effect;
use crate::{
    DirectoryEntryKind, NativeFileBackend, PathIdentity, ShellAccessKind, ShellAnalysis,
    ShellAnalysisIssue, ShellDestinationMode, ShellFileAccess, ShellPathExtent, ToolContext,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalShellPathEvidence {
    /// Requested spelling, resolved entry aliases, then the physical target.
    pub policy_paths: Vec<PathBuf>,
    /// None is a verified missing entry.
    pub kind: Option<DirectoryEntryKind>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedShellAccess {
    pub access: ShellFileAccess,
    // Source index for raw accesses and destination index for materialized writes.
    raw_access: usize,
    // Verified directory entry before dereferencing its final symlink.
    link_entry: Option<PathBuf>,
    pub identity: Option<PathIdentity>,
    pub local_evidence: Option<LocalShellPathEvidence>,
    /// Known policy candidates remain usable even when a complete proof failed.
    pub known_paths: Vec<PathBuf>,
    pub outside_write_boundary: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellDestinationEvidence {
    pub operation: usize,
    pub identity: PathIdentity,
    pub local_evidence: LocalShellPathEvidence,
}

#[derive(Debug, Default)]
pub struct ShellMaterialization {
    pub additional: Vec<ShellFileAccess>,
    destination_accesses: Vec<usize>,
    pub issues: Vec<ShellAnalysisIssue>,
}

#[derive(Debug, Default)]
pub struct ShellPolicyEvaluation {
    pub evaluation: PolicyEvaluation,
    pub unverifiable: Vec<ShellAnalysisIssue>,
    pub outside_write_boundary: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShellPathResolution {
    inspected_paths: std::collections::BTreeSet<PathBuf>,
    inspected_tree: bool,
    pub resolved: Vec<ResolvedShellAccess>,
    pub issues: Vec<ShellAnalysisIssue>,
    pub outside_write_boundary: bool,
}

fn issue(issues: &mut Vec<ShellAnalysisIssue>, reason: ShellAnalysisIssue) {
    if !issues.contains(&reason) {
        issues.push(reason);
    }
}

fn local_identity(identity: &PathIdentity, path: &Path) -> bool {
    matches!(identity.authority.as_str(), "native" | "local")
        && matches!(identity.namespace.as_str(), "native" | "local")
        && identity.logical_path == path
        && path.is_absolute()
}

impl ResolvedShellAccess {
    fn evidence(&self) -> Option<&LocalShellPathEvidence> {
        let evidence = self.local_evidence.as_ref()?;
        if self.access.identity_invalidated
            || !local_identity(self.identity.as_ref()?, &self.access.path)
            || evidence.policy_paths.first() != Some(&self.access.path)
        {
            return None;
        }
        Some(evidence)
    }
}

struct Budget(usize);
impl Budget {
    fn take(&mut self) -> Result<(), ShellAnalysisIssue> {
        self.0 = self
            .0
            .checked_sub(1)
            .ok_or(ShellAnalysisIssue::AnalysisLimit)?;
        Ok(())
    }
}

pub fn materialize_shell_accesses(
    analysis: &ShellAnalysis,
    destinations: &[ShellDestinationEvidence],
) -> ShellMaterialization {
    materialize(
        analysis,
        destinations,
        &mut Budget(CANDIDATE_LIMIT.saturating_sub(analysis.candidate_count)),
    )
}

fn materialize(
    analysis: &ShellAnalysis,
    destinations: &[ShellDestinationEvidence],
    budget: &mut Budget,
) -> ShellMaterialization {
    let mut result = ShellMaterialization::default();
    for (index, op) in analysis.deferred_writes.iter().enumerate() {
        if op.identity_invalidated {
            issue(&mut result.issues, ShellAnalysisIssue::IdentityMutation);
            continue;
        }
        let Some(proof) = destinations.iter().find(|p| {
            p.operation == index
                && local_identity(&p.identity, &op.destination)
                && p.local_evidence.policy_paths.first() == Some(&op.destination)
        }) else {
            issue(
                &mut result.issues,
                ShellAnalysisIssue::TargetProofUnavailable,
            );
            continue;
        };
        let directory = match proof.local_evidence.kind {
            Some(DirectoryEntryKind::Directory) => true,
            None | Some(DirectoryEntryKind::File) => false,
            _ => {
                issue(
                    &mut result.issues,
                    ShellAnalysisIssue::TargetProofUnavailable,
                );
                continue;
            }
        };
        let append = directory && op.mode != ShellDestinationMode::Exact;
        if op.source_accesses.is_empty()
            || (!append && op.source_accesses.len() != 1)
            || (op.mode == ShellDestinationMode::Directory && !directory)
        {
            issue(&mut result.issues, ShellAnalysisIssue::UnsupportedOptions);
            continue;
        }
        for idx in &op.source_accesses {
            let Some(src) = analysis
                .files
                .get(*idx)
                .filter(|a| a.kind == ShellAccessKind::Read)
            else {
                issue(
                    &mut result.issues,
                    ShellAnalysisIssue::TargetProofUnavailable,
                );
                continue;
            };
            let mut targets = Vec::with_capacity(2);
            if append {
                // file_name strips a terminal dot. Recursive cp of src/. copies
                // its contents into the destination, including src/./ and bare ".".
                let spelling = src.path.as_os_str().as_encoded_bytes();
                let separator = |b: &u8| *b == b'/' || cfg!(windows) && *b == b'\\';
                let dot =
                    spelling.rsplit(separator).find(|p| !p.is_empty()) == Some(b".".as_slice());
                let tree_copy = op.kind == crate::ShellTransferKind::Copy
                    && src.extent == ShellPathExtent::Tree;
                if tree_copy && (dot || spelling.last().is_some_and(separator)) {
                    // BSD also copies contents with a trailing slash alone.
                    targets.push(op.destination.clone());
                }
                if !dot {
                    if let Some(base) = src.path.file_name() {
                        targets.push(op.destination.join(base));
                    }
                }
                if targets.is_empty() {
                    issue(
                        &mut result.issues,
                        ShellAnalysisIssue::TargetProofUnavailable,
                    );
                }
            } else {
                targets.push(op.destination.clone());
            }
            for path in targets {
                if let Err(err) = budget.take() {
                    issue(&mut result.issues, err);
                    return result;
                }
                result.destination_accesses.push(op.destination_access);
                result.additional.push(ShellFileAccess {
                    effect: Effect::Write,
                    path,
                    kind: ShellAccessKind::Edit,
                    extent: src.extent,
                    source: op.source.clone(),
                    create_if_missing: false,
                    identity_invalidated: src.identity_invalidated,
                });
            }
        }
    }
    result
}

impl ShellPathResolution {
    /// A mandatory refusal, independent of configurable policy and approval mode.
    /// The resolver supplies aliases and materialized transfer targets only when
    /// supported by the actual command/file backend pair.
    pub fn catastrophic_refusal(&self, analysis: &ShellAnalysis) -> Option<String> {
        analysis
            .expanded_denial
            .clone()
            .or_else(|| analysis.static_refusal())
            .or_else(|| {
                self.resolved.iter().find_map(|record| {
                    let access = &record.access;
                    let check = |path: &PathBuf| analysis.protected_paths.refusal(access, path);
                    if access.effect == Effect::Remove {
                        // Unlinking a leaf symlink does not overwrite its referent.
                        if let Some(entry) = &record.link_entry {
                            return check(entry);
                        }
                    }
                    std::iter::once(&access.path)
                        .chain(&record.known_paths)
                        .chain(record.evidence().into_iter().flat_map(|e| &e.policy_paths))
                        .find_map(check)
                })
            })
    }

    /// Run only on the native file/command pair after resolving the declared
    /// targets. The resulting scope participates in the locked recheck.
    pub fn inspect_queries(
        &mut self,
        analysis: &ShellAnalysis,
        cwd: &Path,
        workspace: &Path,
        env: &[(String, String)],
        cancel: &tokio_util::sync::CancellationToken,
    ) {
        use ShellAnalysisIssue::{AnalysisLimit, OutsideDirectory, TargetProofUnavailable};
        for dir in &analysis.directories {
            // Bash normally applies '..' to logical PWD. A symlink can make
            // that differ from physical resolution; neither can stand in for both.
            let physical = dir.canonicalize().ok();
            let logical = normalize_lexically(dir).canonicalize().ok();
            if physical != logical
                || !physical.is_some_and(|p| p.starts_with(workspace) && p.is_dir())
            {
                issue(&mut self.issues, OutsideDirectory);
                return;
            }
        }
        if !analysis.issues.is_empty() || !self.issues.is_empty() || cancel.is_cancelled() {
            return;
        }
        if analysis.git_inspection {
            let cwd = analysis.git_cwd.as_deref().unwrap_or(cwd);
            match crate::shell_ast::inspection_paths(&analysis.git_queries, cwd, workspace, env) {
                Some(paths) => self.inspected_paths.extend(paths),
                None => issue(&mut self.issues, TargetProofUnavailable),
            }
        }
        if !matches!(analysis.file_inspection.as_deref(), Some("rg" | "grep")) {
            return;
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        for record in &self.resolved {
            if record.access.extent != ShellPathExtent::Tree {
                continue;
            }
            let Some(proof) = record.evidence() else {
                continue;
            };
            if proof.kind != Some(DirectoryEntryKind::Directory) {
                continue;
            }
            let Some(root) = proof
                .policy_paths
                .last()
                .filter(|path| path.starts_with(workspace))
            else {
                issue(&mut self.issues, TargetProofUnavailable);
                return;
            };
            let rg = analysis.file_inspection.as_deref() == Some("rg");
            let mut walk = ignore::WalkBuilder::new(root);
            // A custom ignore filename survives standard_filters(false).
            // Never apply it to a search that can re-include those entries.
            let honor_ignores = rg && !analysis.search_no_ignore;
            if honor_ignores {
                walk.add_custom_ignore_filename(".rgignore");
            }
            walk.standard_filters(honor_ignores)
                .hidden(rg && !analysis.search_hidden)
                .follow_links(false);
            for entry in walk.build() {
                if cancel.is_cancelled()
                    || self.inspected_paths.len() >= 32768
                    || std::time::Instant::now() > deadline
                {
                    issue(&mut self.issues, AnalysisLimit);
                    return;
                }
                let Ok(entry) = entry else {
                    issue(&mut self.issues, TargetProofUnavailable);
                    return;
                };
                if entry.error().is_some() {
                    issue(&mut self.issues, TargetProofUnavailable);
                    return;
                }
                if let Ok(relative) = entry.path().strip_prefix(root) {
                    for alias in &proof.policy_paths {
                        self.inspected_paths.insert(alias.join(relative));
                    }
                }
            }
        }
        self.inspected_tree = true;
    }

    pub fn evaluate(
        &self,
        command: &str,
        analysis: &ShellAnalysis,
        policy: &SessionPolicy,
        cwd: &Path,
    ) -> ShellPolicyEvaluation {
        let mut result = policy.policy.evaluate_shell_files(
            command,
            analysis,
            &self.resolved,
            cwd,
            false,
            self.inspected_tree,
        );
        if !self.inspected_paths.is_empty() {
            result.evaluation = combine_evaluations(std::iter::once(result.evaluation).chain(
                self.inspected_paths.iter().map(|path| {
                    policy
                        .policy
                        .shell_entry(path, path, ShellAccessKind::Read, cwd)
                }),
            ));
        }
        for reason in &self.issues {
            issue(&mut result.unverifiable, *reason);
        }
        result.outside_write_boundary = self.outside_write_boundary;
        result
    }
}

fn rule_tool(kind: ShellAccessKind) -> RuleTool {
    match kind {
        ShellAccessKind::Edit => RuleTool::Edit,
        ShellAccessKind::Read => RuleTool::Read,
    }
}

impl PermissionPolicy {
    // Pass already verified candidate paths to the existing glob matcher. In
    // lexical mode it performs no host I/O. Every virtual Ask binds its exact
    // file target, including an Ask rule without a pattern.
    fn shell_entry(
        &self,
        path: &Path,
        exact: &Path,
        kind: ShellAccessKind,
        cwd: &Path,
    ) -> PolicyEvaluation {
        let mut ev = self.evaluate_layers(|layer, offset| {
            Self::evaluate_path_layer(layer, offset, path, cwd, None, exact, rule_tool(kind), true)
        });
        for ask in &mut ev.ask_matches {
            ask.scope = ApprovalScope::Exact(exact.to_path_buf());
        }
        ev
    }

    pub fn evaluate_shell_tree(
        &self,
        root: &Path,
        kind: ShellAccessKind,
        cwd: &Path,
    ) -> ShellPolicyEvaluation {
        let mut result = ShellPolicyEvaluation::default();
        let mut evals = vec![self.shell_entry(root, root, kind, cwd)];
        for (index, rule) in self.layers.iter().flatten().enumerate() {
            if !tool_applies(rule.tool, rule_tool(kind))
                || rule.action == RuleAction::Allow
                || path_rule_matches(rule, root, cwd, None, true)
            {
                continue;
            }
            let Some(pattern) = &rule.raw_pattern else {
                continue;
            };
            let mut prefix = PathBuf::new();
            let mut suffix = PathBuf::new();
            let mut wildcard = false;
            for part in pattern.split('/') {
                if part.chars().any(|c| "*?[{\\".contains(c)) {
                    wildcard = true;
                    suffix.clear();
                } else {
                    if !wildcard {
                        prefix.push(part);
                    }
                    suffix.push(part);
                }
            }
            let prefix = if Path::new(pattern).is_absolute() {
                Path::new("/").join(prefix)
            } else {
                cwd.join(prefix)
            };
            let prefix = normalize_lexically(&prefix);
            let root = normalize_lexically(root);
            // Literal prefixes disprove an intersection only at a path component boundary.
            if !prefix.starts_with(&root)
                && !root.starts_with(&prefix)
                && pattern
                    .split('/')
                    .next()
                    .is_some_and(|part| !part.chars().any(|c| "*?[{\\".contains(c)))
            {
                continue;
            }
            let base = if prefix.starts_with(&root) {
                &prefix
            } else {
                &root
            };
            // An actual glob match against a descendant is a witness; an unsuccessful
            // sample can never prove disjointness for a wildcard expression.
            let example: PathBuf = pattern
                .split('/')
                .skip_while(|s| !s.contains(['*', '?', '[', '{', '\\']))
                .filter(|s| *s != "**")
                .map(|s| s.replace(['*', '?'], "x"))
                .collect();
            let candidates = [
                base.join(example),
                prefix.clone(),
                base.join(&suffix),
                base.join("x").join(&suffix),
            ];
            if let Some(path) = candidates
                .iter()
                .find(|p| p.starts_with(&root) && path_rule_matches(rule, p, cwd, None, true))
            {
                let verdict = if rule.action == RuleAction::Deny {
                    PolicyVerdict::Deny(rule_reason(rule, index, "denied"))
                } else {
                    PolicyVerdict::Ask(rule_reason(rule, index, "ask"))
                };
                evals.push(PolicyEvaluation {
                    verdict: Some(verdict),
                    ask_matches: vec![AskMatch {
                        rule_index: index,
                        scope: ApprovalScope::Exact(path.clone()),
                    }],
                });
                if rule.action == RuleAction::Ask && wildcard {
                    issue(
                        &mut result.unverifiable,
                        ShellAnalysisIssue::TargetProofUnavailable,
                    );
                }
            } else if wildcard {
                issue(
                    &mut result.unverifiable,
                    ShellAnalysisIssue::TargetProofUnavailable,
                );
            }
        }
        result.evaluation = combine_evaluations(evals);
        result
    }

    pub fn evaluate_shell_accesses(
        &self,
        command: &str,
        analysis: &ShellAnalysis,
        resolved: &[ResolvedShellAccess],
        cwd: &Path,
    ) -> ShellPolicyEvaluation {
        self.evaluate_shell_files(command, analysis, resolved, cwd, true, false)
    }

    fn evaluate_shell_files(
        &self,
        command: &str,
        analysis: &ShellAnalysis,
        resolved: &[ResolvedShellAccess],
        cwd: &Path,
        check_materialization: bool,
        inspected_tree: bool,
    ) -> ShellPolicyEvaluation {
        let mut result = ShellPolicyEvaluation {
            unverifiable: analysis.issues.clone(),
            outside_write_boundary: resolved
                .iter()
                .any(|r| r.outside_write_boundary && !r.access.identity_invalidated),
            ..Default::default()
        };
        let bash = self.evaluate_bash(command);
        let mut evals = vec![PolicyEvaluation {
            verdict: bash.clone(),
            ask_matches: vec![],
        }];
        // A raw access without a resolution still participates (including a raw transfer target).
        let known = resolved.iter().map(|r| (r.raw_access, &r.access, Some(r)));
        let missing = analysis
            .files
            .iter()
            .enumerate()
            .filter(|(i, raw)| {
                !resolved
                    .iter()
                    .any(|r| r.raw_access == *i && same_access(&r.access, raw))
            })
            .map(|(i, raw)| (i, raw, None));
        for (index, access, record) in known.chain(missing) {
            let possible_edit = analysis.possible_edits.contains(&index);
            let evidence = record
                .and_then(ResolvedShellAccess::evidence)
                .filter(|_| !self.remote_paths);
            if access.identity_invalidated || record.is_some_and(|r| r.access.identity_invalidated)
            {
                issue(
                    &mut result.unverifiable,
                    ShellAnalysisIssue::IdentityMutation,
                );
            } else if evidence.is_none() {
                issue(
                    &mut result.unverifiable,
                    ShellAnalysisIssue::TargetProofUnavailable,
                );
            }
            if access.create_if_missing
                && evidence.is_some_and(|e| e.kind == Some(DirectoryEntryKind::Directory))
            {
                continue;
            }
            if access.kind == ShellAccessKind::Edit
                && access.extent == ShellPathExtent::Tree
                && evidence.is_some_and(|e| e.kind == Some(DirectoryEntryKind::Directory))
                && record
                    .and_then(|r| analysis.files.get(r.raw_access))
                    .is_some_and(|raw| !same_access(raw, access))
            {
                // A recursive transfer into an existing destination may merge
                // through entries below the root. No subtree snapshot exists.
                issue(
                    &mut result.unverifiable,
                    ShellAnalysisIssue::TargetProofUnavailable,
                );
            }
            let exact = evidence
                .and_then(|e| e.policy_paths.last())
                .unwrap_or(&access.path);
            let paths = std::iter::once(&access.path)
                .chain(evidence.into_iter().flat_map(|e| &e.policy_paths))
                .chain(
                    record
                        .filter(|r| {
                            !self.remote_paths
                                && !r.access.identity_invalidated
                                && r.identity
                                    .as_ref()
                                    .is_none_or(|id| local_identity(id, &access.path))
                        })
                        .into_iter()
                        .flat_map(|r| &r.known_paths),
                );
            for path in paths {
                let mut entry = self.shell_entry(path, exact, access.kind, cwd);
                if possible_edit {
                    evals.push(entry);
                    entry = self.shell_entry(path, exact, ShellAccessKind::Edit, cwd);
                }
                if (access.kind == ShellAccessKind::Edit || possible_edit) && evidence.is_some() {
                    if let Some(link) = record.and_then(|r| r.link_entry.as_ref()) {
                        // Replacing/unlinking this leaf can affect a different
                        // entry than writing through it. Bind both identities.
                        let leaf_matches: Vec<_> = entry
                            .ask_matches
                            .iter()
                            .map(|m| AskMatch {
                                rule_index: m.rule_index,
                                scope: ApprovalScope::Exact(link.clone()),
                            })
                            .collect();
                        entry.ask_matches.extend(leaf_matches);
                    }
                }
                evals.push(entry);
                if access.extent == ShellPathExtent::Tree
                    && !(access.kind == ShellAccessKind::Read
                        && inspected_tree
                        && matches!(analysis.file_inspection.as_deref(), Some("rg" | "grep"))
                        && evidence.is_some())
                    && (evidence.is_some_and(|e| e.kind == Some(DirectoryEntryKind::Directory))
                        || (!analysis.files.iter().any(|a| same_access(a, access))
                            && transfer_has_directory_source(analysis, resolved, access)))
                {
                    let tree = self.evaluate_shell_tree(path, access.kind, cwd);
                    evals.push(tree.evaluation);
                    for reason in tree.unverifiable {
                        issue(&mut result.unverifiable, reason);
                    }
                }
            }
        }
        if check_materialization {
            let destinations = destination_evidence(analysis, resolved, self.remote_paths);
            let proofs = resolved
                .iter()
                .filter_map(ResolvedShellAccess::evidence)
                .map(|p| p.policy_paths.len())
                .sum::<usize>();
            let mut budget = Budget(
                CANDIDATE_LIMIT
                    .saturating_sub(analysis.candidate_count)
                    .saturating_sub(proofs),
            );
            let required = materialize(analysis, &destinations, &mut budget);
            for reason in required.issues {
                issue(&mut result.unverifiable, reason);
            }
            for access in required.additional {
                if !resolved.iter().any(|r| same_access(&r.access, &access)) {
                    evals.push(self.shell_entry(&access.path, &access.path, access.kind, cwd));
                    issue(
                        &mut result.unverifiable,
                        ShellAnalysisIssue::TargetProofUnavailable,
                    );
                }
            }
        }
        result.evaluation = combine_evaluations(evals.into_iter().filter(|ev| {
            matches!(
                ev.verdict,
                Some(PolicyVerdict::Ask(_) | PolicyVerdict::Deny(_))
            )
        }));
        if result.evaluation.verdict.is_none() {
            result.evaluation.verdict = bash;
        }
        let mut unique = vec![];
        for m in result.evaluation.ask_matches.drain(..) {
            if !unique.contains(&m) {
                unique.push(m);
            }
        }
        result.evaluation.ask_matches = unique;
        result
    }
}

// A missing target created by a recursive transfer inherits its source tree.
fn transfer_has_directory_source(
    analysis: &ShellAnalysis,
    resolved: &[ResolvedShellAccess],
    access: &ShellFileAccess,
) -> bool {
    analysis
        .deferred_writes
        .iter()
        .filter(|op| op.source == access.source)
        .any(|op| {
            op.source_accesses
                .iter()
                .filter_map(|idx| analysis.files.get(*idx))
                .any(|src| {
                    (access.path == op.destination
                        || src
                            .path
                            .file_name()
                            .is_some_and(|base| op.destination.join(base) == access.path))
                        && resolved
                            .iter()
                            .find(|r| same_access(&r.access, src))
                            .and_then(ResolvedShellAccess::evidence)
                            .is_some_and(|e| e.kind == Some(DirectoryEntryKind::Directory))
                })
        })
}

fn same_access(a: &ShellFileAccess, b: &ShellFileAccess) -> bool {
    a.kind == b.kind
        && a.path == b.path
        && a.source == b.source
        && a.extent == b.extent
        && a.create_if_missing == b.create_if_missing
}

fn destination_evidence(
    analysis: &ShellAnalysis,
    resolved: &[ResolvedShellAccess],
    remote: bool,
) -> Vec<ShellDestinationEvidence> {
    if remote {
        return vec![];
    }
    analysis
        .deferred_writes
        .iter()
        .enumerate()
        .filter_map(|(operation, op)| {
            let raw = analysis.files.get(op.destination_access)?;
            let record = resolved
                .iter()
                .find(|r| r.raw_access == op.destination_access && same_access(&r.access, raw))?;
            Some(ShellDestinationEvidence {
                operation,
                identity: record.identity.clone()?,
                local_evidence: record.evidence()?.clone(),
            })
        })
        .collect()
}

struct LocalRoot {
    // Original and physical root spellings, only for the selected backend.
    declared: PathBuf,
    physical: PathBuf,
    proves_read: bool,
}

struct LocalRoots {
    roots: Vec<LocalRoot>,
    writes: Vec<PathBuf>,
    native_boundary: Vec<PathBuf>,
    enforce: bool,
    authority: &'static str,
    namespace: String,
}

fn push_path(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.contains(&path) {
        paths.push(path);
    }
}

impl LocalRoots {
    fn new(
        ctx: &ToolContext,
        policy: &SessionPolicy,
        native: Option<&Arc<NativeFileBackend>>,
        budget: &mut Budget,
    ) -> Result<Self, ShellAnalysisIssue> {
        use ShellAnalysisIssue::TargetProofUnavailable as Unknown;
        let (declared, read_scope, authority) = match (ctx.files.as_ref(), native) {
            (None, None) => {
                let mut paths = ctx
                    .workspace
                    .as_ref()
                    .map(|ws| ws.roots().to_vec())
                    .unwrap_or_else(|| vec![ctx.cwd.clone()]);
                for path in &policy.writable_roots {
                    push_path(&mut paths, path.clone());
                }
                (paths, None, "local")
            }
            (Some(files), Some(native)) => {
                let selected: Arc<dyn crate::FileBackend> = native.clone();
                if !Arc::ptr_eq(files, &selected) {
                    return Err(Unknown);
                }
                let (boundary, read_scope) = native
                    .shell_roots(ctx.workspace.as_ref().ok_or(Unknown)?)
                    .ok_or(Unknown)?;
                (boundary.to_vec(), read_scope, "native")
            }
            _ => return Err(Unknown),
        };
        let mut writable = vec![ctx.cwd.clone()];
        for path in &policy.writable_roots {
            push_path(&mut writable, path.clone());
        }
        let mut roots = vec![];
        let mut writes = vec![];
        let mut native_boundary = vec![];
        let mut candidates = declared.clone();
        for path in &writable {
            push_path(&mut candidates, path.clone());
        }
        for path in candidates {
            // Match existing boundary semantics per root. A missing writable
            // root can still be identified by its nearest existing ancestor.
            let Some((physical, missing)) = physical_boundary_path(&path, budget)? else {
                continue;
            };
            if !missing && !physical.is_dir() {
                continue;
            }
            if writable.contains(&path) {
                push_path(&mut writes, physical.clone());
            }
            if declared.contains(&path) {
                push_path(&mut native_boundary, physical.clone());
                if !missing {
                    roots.push(LocalRoot {
                        proves_read: read_scope.is_none_or(|roots| roots.contains(&path)),
                        declared: path,
                        physical,
                    });
                }
            }
        }
        if roots.is_empty() {
            return Err(Unknown);
        }
        Ok(Self {
            roots,
            writes,
            native_boundary,
            enforce: policy.enforce_workspace_boundary,
            authority,
            namespace: if authority == "local" {
                "local".into()
            } else {
                ctx.workspace.as_ref().ok_or(Unknown)?.namespace().into()
            },
        })
    }

    fn roots_for(&self, kind: ShellAccessKind) -> impl Iterator<Item = &LocalRoot> {
        self.roots
            .iter()
            .filter(move |root| kind == ShellAccessKind::Edit || root.proves_read)
    }

    fn outside(&self, path: &Path) -> bool {
        (self.authority == "native"
            && !self
                .native_boundary
                .iter()
                .any(|root| path.starts_with(root)))
            || (self.enforce && !self.writes.iter().any(|r| path.starts_with(r)))
    }

    fn physical_start(&self, path: &Path, kind: ShellAccessKind) -> Option<PathBuf> {
        self.roots_for(kind)
            .flat_map(|root| {
                [
                    (&root.declared, &root.physical),
                    (&root.physical, &root.physical),
                ]
            })
            .filter_map(|(prefix, physical)| {
                path.strip_prefix(prefix)
                    .ok()
                    .map(|tail| (prefix.components().count(), physical.join(tail)))
            })
            .max_by_key(|(n, _)| *n)
            .map(|(_, p)| p)
    }

    fn inspect(
        &self,
        r: &mut ResolvedShellAccess,
        budget: &mut Budget,
    ) -> Result<(), ShellAnalysisIssue> {
        use ShellAnalysisIssue::TargetProofUnavailable as Unknown;
        let path = &r.access.path;
        let access_kind = r.access.kind;
        if !path.is_absolute() {
            return Err(Unknown);
        }
        budget.take()?;
        // Every ancestor of a successfully canonicalized directory root exists
        // as a directory. This covers absolute mkdir -p without probing a sibling.
        if r.access.create_if_missing
            && self
                .roots_for(access_kind)
                .any(|root| root.declared.starts_with(path) || root.physical.starts_with(path))
        {
            let actual = std::fs::canonicalize(path).map_err(|_| Unknown)?;
            self.finish(r, actual, Some(DirectoryEntryKind::Directory));
            return Ok(());
        }
        let mut candidate = self
            .physical_start(path, access_kind)
            .unwrap_or_else(|| path.clone());
        let mut followed = 0;
        loop {
            // Only use outside metadata for the existing write-boundary membership
            // check, including whether a conditional creation is necessary.
            let Some(anchor) = self
                .roots_for(access_kind)
                .map(|root| &root.physical)
                .filter(|root| candidate.starts_with(root))
                .max_by_key(|root| root.components().count())
            else {
                if r.access.kind == ShellAccessKind::Edit && !r.access.identity_invalidated {
                    if let Some((actual, missing)) = physical_boundary_path(&candidate, budget)? {
                        r.outside_write_boundary =
                            self.outside(&actual) && (!r.access.create_if_missing || missing);
                        push_path(&mut r.known_paths, actual);
                    }
                }
                return Err(Unknown);
            };
            let mut current = anchor.clone();
            let mut remaining = candidate
                .strip_prefix(anchor)
                .map_err(|_| Unknown)?
                .components();
            let mut kind = Some(DirectoryEntryKind::Directory);
            let mut restart = None;
            while let Some(component) = remaining.next() {
                use std::path::Component;
                budget.take()?;
                match component {
                    Component::ParentDir if kind == Some(DirectoryEntryKind::Directory) => {
                        current.pop();
                        if !self
                            .roots_for(access_kind)
                            .any(|root| current.starts_with(&root.physical))
                        {
                            restart = Some(current.join(remaining.as_path()));
                            break;
                        }
                    }
                    Component::Normal(name) if kind != Some(DirectoryEntryKind::File) => {
                        current.push(name);
                        if kind.is_none() {
                            continue;
                        }
                        match current.symlink_metadata() {
                            Ok(m) if m.file_type().is_symlink() => {
                                if remaining.as_path().as_os_str().is_empty()
                                    && r.link_entry.is_none()
                                {
                                    r.link_entry = Some(current.clone());
                                    push_path(&mut r.known_paths, current.clone());
                                }
                                followed += 1;
                                if followed > 40 {
                                    return Err(Unknown);
                                }
                                let link = std::fs::read_link(&current).map_err(|_| Unknown)?;
                                let path = current
                                    .parent()
                                    .ok_or(Unknown)?
                                    .join(link)
                                    .join(remaining.as_path());
                                push_path(&mut r.known_paths, path.clone());
                                restart =
                                    Some(self.physical_start(&path, access_kind).unwrap_or(path));
                                break;
                            }
                            Ok(m) if m.is_dir() => kind = Some(DirectoryEntryKind::Directory),
                            Ok(m) if m.is_file() => kind = Some(DirectoryEntryKind::File),
                            Ok(_) => return Err(Unknown),
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => kind = None,
                            Err(_) => return Err(Unknown),
                        }
                    }
                    _ => return Err(Unknown),
                }
            }
            if let Some(next) = restart {
                candidate = next;
                continue;
            }
            if r.access.kind == ShellAccessKind::Edit
                && !(r.access.create_if_missing && kind == Some(DirectoryEntryKind::Directory))
            {
                r.outside_write_boundary = self.outside(&current);
            }
            self.finish(r, current, kind);
            return Ok(());
        }
    }

    fn finish(
        &self,
        r: &mut ResolvedShellAccess,
        actual: PathBuf,
        kind: Option<DirectoryEntryKind>,
    ) {
        let mut paths = vec![r.access.path.clone()];
        for path in &r.known_paths {
            push_path(&mut paths, path.clone());
        }
        // Match rules against known aliases of the already-verified target.
        for root in &self.roots {
            if let Ok(tail) = actual.strip_prefix(&root.physical) {
                push_path(&mut paths, root.declared.join(tail));
            }
        }
        if paths.last() != Some(&actual) {
            paths.push(actual.clone());
        }
        r.identity = Some(PathIdentity {
            authority: self.authority.into(),
            namespace: self.namespace.clone(),
            logical_path: r.access.path.clone(),
            verified: crate::paths::native_entry_identity(&actual),
        });
        r.local_evidence = Some(LocalShellPathEvidence {
            policy_paths: paths,
            kind,
        });
    }
}

// Existing boundary semantics use the nearest existing ancestor. Count each
// attempted path and preserve the OS interpretation of '..' in that ancestor.
fn physical_boundary_path(
    path: &Path,
    budget: &mut Budget,
) -> Result<Option<(PathBuf, bool)>, ShellAnalysisIssue> {
    let mut cursor = path;
    let mut suffix = Vec::new();
    loop {
        budget.take()?;
        match std::fs::canonicalize(cursor) {
            Ok(mut actual) => {
                let missing = !suffix.is_empty();
                for name in suffix.into_iter().rev() {
                    actual.push(name);
                }
                return Ok(Some((actual, missing)));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                // A dangling symlink is an existing entry. We cannot certify
                // absence or its physical target by peeling off that component.
                if !cursor
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                {
                    return Ok(None);
                }
                let (Some(name), Some(parent)) = (cursor.file_name(), cursor.parent()) else {
                    return Ok(None);
                };
                suffix.push(name);
                cursor = parent;
            }
            Err(_) => return Ok(None),
        }
    }
}

fn invalidate_aliases(analysis: &ShellAnalysis, resolved: &mut [ResolvedShellAccess]) {
    // A freed/replaced link can invalidate a later write’s own proof, and that
    // uncertain write in turn may invalidate subsequent records. Iterate the
    // bounded dependency graph until it stops changing.
    loop {
        let mut invalid = vec![];
        for (i, target) in resolved
            .iter()
            .enumerate()
            .filter(|(_, r)| !r.access.identity_invalidated)
        {
            let idx = target.raw_access;
            let Some(mutations) = analysis
                .mutation_prefixes
                .get(idx)
                .and_then(|&n| analysis.mutation_accesses.get(..n))
            else {
                invalid.push(i);
                continue;
            };
            for write in resolved
                .iter()
                .filter(|write| write.raw_access != idx && mutations.contains(&write.raw_access))
            {
                let Some(w) = write.evidence() else {
                    invalid.push(i);
                    break;
                };
                if write.access.create_if_missing && w.kind == Some(DirectoryEntryKind::Directory) {
                    continue;
                }
                let overlaps = |a: &Path, b: &Path| a.starts_with(b) || b.starts_with(a);
                let related = if let Some(t) = target.evidence() {
                    t.policy_paths
                        .iter()
                        .any(|a| w.policy_paths.iter().any(|b| overlaps(a, b)))
                } else if target.outside_write_boundary {
                    std::iter::once(&target.access.path)
                        .chain(&target.known_paths)
                        .any(|a| w.policy_paths.iter().any(|b| overlaps(a, b)))
                } else {
                    true
                };
                if related {
                    invalid.push(i);
                    break;
                }
            }
        }
        if invalid.is_empty() {
            break;
        }
        for i in invalid {
            resolved[i].access.identity_invalidated = true;
        }
    }
}

impl ToolContext {
    /// The concrete handle must be the very Arc selected as the file backend.
    /// The caller also binds the actual command executor (native or external).
    pub fn resolve_shell_accesses(
        &self,
        analysis: &ShellAnalysis,
        policy: &SessionPolicy,
        native: Option<&Arc<NativeFileBackend>>,
        native_command: bool,
    ) -> ShellPathResolution {
        let mut result = ShellPathResolution::default();
        if analysis.files.is_empty() {
            return result;
        }
        let remote =
            policy.policy.uses_remote_paths() || !self.is_local_native_file_io() || !native_command;
        let mut budget = Budget(CANDIDATE_LIMIT.saturating_sub(analysis.candidate_count));
        let roots = if remote || self.cancel.is_cancelled() {
            None
        } else {
            match LocalRoots::new(self, policy, native, &mut budget) {
                Ok(roots) => Some(roots),
                Err(err) => {
                    issue(&mut result.issues, err);
                    None
                }
            }
        };
        let logical = policy.policy.clone().with_remote_paths();
        let resolve = |raw_access: usize,
                       access: &ShellFileAccess,
                       budget: &mut Budget,
                       result: &mut ShellPathResolution| {
            let mut record = ResolvedShellAccess {
                access: access.clone(),
                raw_access,
                link_entry: None,
                identity: None,
                local_evidence: None,
                known_paths: vec![],
                outside_write_boundary: false,
            };
            if !access.identity_invalidated {
                if let Some(roots) = &roots {
                    if let Err(err) = roots.inspect(&mut record, budget) {
                        issue(&mut result.issues, err);
                    } else if analysis.possible_edits.contains(&raw_access) {
                        // A verified read target can still be outside writable roots.
                        record.outside_write_boundary = record
                            .evidence()
                            .and_then(|e| e.policy_paths.last())
                            .is_some_and(|path| roots.outside(path));
                    }
                } else if remote
                    && policy.enforce_workspace_boundary
                    && access.kind == ShellAccessKind::Edit
                    && !access.create_if_missing
                    && access.path.is_absolute()
                    && !logical.contains_write_path(&access.path, &self.cwd, &policy.writable_roots)
                {
                    record.outside_write_boundary = true;
                }
            }
            result.resolved.push(record);
        };
        for (index, access) in analysis.files.iter().enumerate() {
            resolve(index, access, &mut budget, &mut result);
        }
        if roots.is_some() {
            invalidate_aliases(analysis, &mut result.resolved);
        }
        let destinations = destination_evidence(analysis, &result.resolved, remote);
        let materialized = materialize(analysis, &destinations, &mut budget);
        for reason in materialized.issues {
            issue(&mut result.issues, reason);
        }
        for (idx, access) in materialized
            .destination_accesses
            .into_iter()
            .zip(materialized.additional)
        {
            resolve(idx, &access, &mut budget, &mut result);
        }
        if roots.is_some() {
            invalidate_aliases(analysis, &mut result.resolved);
        }
        result.outside_write_boundary = result
            .resolved
            .iter()
            .any(|r| r.outside_write_boundary && !r.access.identity_invalidated);
        result
    }
}
