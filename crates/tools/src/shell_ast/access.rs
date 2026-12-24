//! Syntax evidence for approval. This pass never executes words or probes paths.
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use sha2::{Digest, Sha256};
use tree_sitter::Node;

use super::catastrophic::{self, Effect, ProtectedPaths};
use super::{
    access_commands, classify_parsed, node_text, parse_shell_tree, unquote_argument,
    GitConfigProbe, ShellCommandSafety,
};
use crate::shell_state::{
    has_unsafe_shell_env_override_with, parse_shell_exports, READONLY_STARTUP_ENV_KEYS,
};
use crate::{BackendShell, CommandBackend, ReadonlyEnvPolicy, ShellStateSnapshot};

const MAX_DEPTH: usize = 8;
pub(crate) const CANDIDATE_LIMIT: usize = 256;
const MAX_BYTES: usize = 64 * 1024;
const MAX_NODES: usize = 8192;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellAnalysisIssue {
    DynamicPath,
    UnknownCommand,
    UnsupportedOptions,
    GitConfiguration,
    SearchConfiguration,
    OutsideDirectory,
    UnknownCwd,
    IdentityMutation,
    UnsupportedDialect,
    AnalysisLimit,
    StartupEnvironmentUnverified,
    TargetProofUnavailable,
}

impl ShellAnalysisIssue {
    pub fn code(&self) -> &'static str {
        match self {
            Self::DynamicPath => "dynamic_path",
            Self::UnknownCommand => "unknown_command",
            Self::UnsupportedOptions => "unsupported_options",
            Self::GitConfiguration => "git_configuration",
            Self::SearchConfiguration => "search_configuration",
            Self::OutsideDirectory => "outside_directory",
            Self::UnknownCwd => "unknown_cwd",
            Self::IdentityMutation => "identity_mutation",
            Self::UnsupportedDialect => "unsupported_dialect",
            Self::AnalysisLimit => "analysis_limit",
            Self::StartupEnvironmentUnverified => "startup_environment_unverified",
            Self::TargetProofUnavailable => "target_proof_unavailable",
        }
    }
    pub fn message(&self) -> &'static str {
        match self {
            Self::DynamicPath => "A shell word cannot be resolved statically.",
            Self::UnknownCommand => "The shell command has unverified execution semantics.",
            Self::UnsupportedOptions => "Auto cannot verify the effects of these command options.",
            Self::GitConfiguration => {
                "Git or its configured helpers could not be verified for this directory."
            }
            Self::UnknownCwd => "The working directory could not be verified.",
            Self::SearchConfiguration => {
                "Ripgrep configuration may change which files are searched."
            }
            Self::OutsideDirectory => {
                "Changing to a directory outside the workspace requires confirmation."
            }
            Self::IdentityMutation => {
                "An earlier or concurrent operation may change a path's identity."
            }
            Self::UnsupportedDialect => "The backend shell dialect is unverified.",
            Self::AnalysisLimit => "The shell analysis exceeded its work limit.",
            Self::StartupEnvironmentUnverified => {
                "The shell startup environment could not be verified."
            }
            Self::TargetProofUnavailable => "The effective file target could not be verified.",
        }
    }
}

#[derive(Clone, Debug, Copy, Eq, PartialEq)]
pub enum DangerousShellKind {
    GitDiscard,
    GitRewrite,
    GitForcePush,
    GitRemoteDelete,
    InfrastructureDestroy,
}
impl DangerousShellKind {
    pub fn message(&self) -> &'static str {
        match self {
            Self::GitDiscard => "Git may discard local work.",
            Self::GitRewrite => "Git may rewrite a commit.",
            Self::GitForcePush => "Git may overwrite remote history.",
            Self::GitRemoteDelete => "Git may delete a remote reference.",
            Self::InfrastructureDestroy => "This operation may destroy infrastructure.",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DangerousShellOperation {
    pub kind: DangerousShellKind,
    pub source: Range<usize>,
}

/// Captured startup configuration for one approved shell launch. Only a backend
/// that can use the captured environment at dispatch provides verified evidence.
#[derive(Clone, Eq, PartialEq)]
pub struct ShellEnvironmentEvidence {
    policy: ReadonlyEnvPolicy,
    issue: Option<ShellAnalysisIssue>,
    fingerprint: [u8; 32],
    session_fingerprint: [u8; 32],
    native_inherited: Option<BTreeMap<OsString, OsString>>,
}

impl ShellEnvironmentEvidence {
    /// Capture the inherited environment after native readonly cleanup, and
    /// check the restored exports against it.
    pub fn capture(
        backend: &dyn CommandBackend,
        state: &ShellStateSnapshot,
        clean_readonly_env: bool,
    ) -> Self {
        Self::capture_for_exports(backend, &state.exports, clean_readonly_env)
    }

    pub(crate) fn capture_for_exports(
        backend: &dyn CommandBackend,
        exports: &str,
        clean_readonly_env: bool,
    ) -> Self {
        let native = backend.native_shell_environment_backend();
        let policy = backend.readonly_env_policy();
        let shell = backend.shell_capability();
        let accepts_shell_wrapper = backend.accepts_shell_wrapper();
        let native_inherited = native.map(|_| {
            let mut env: BTreeMap<_, _> = std::env::vars_os()
                .filter(|(k, _)| !crate::shell_state::is_internal_env_key(k))
                .collect();
            if clean_readonly_env {
                for key in READONLY_STARTUP_ENV_KEYS {
                    env.remove(OsStr::new(key));
                }
            }
            env
        });
        let parsed = parse_shell_exports(exports);
        let verified = native_inherited.as_ref().is_some_and(|env| {
            policy == ReadonlyEnvPolicy::InheritsHostProcess
                && accepts_shell_wrapper
                && &shell == crate::shell_state::resolve_posix_shell()
                && !env
                    .keys()
                    .any(|key| key.as_encoded_bytes().starts_with(b"BASH_FUNC_"))
                && !env
                    .values()
                    .any(|value| value.as_encoded_bytes().starts_with(b"() {"))
                && parsed.as_ref().is_some_and(|parsed| {
                    !parsed.iter().any(|(_, value)| value.starts_with("() {"))
                        && !has_unsafe_shell_env_override_with(
                            parsed,
                            Some(|key: &str| env.get(OsStr::new(key)).cloned()),
                        )
                })
        });
        let issue = (!verified).then_some(ShellAnalysisIssue::StartupEnvironmentUnverified);
        let mut hash = Sha256::new();
        hash.update(b"tandrio shell environment v1");
        hash.update([
            policy as u8,
            u8::from(clean_readonly_env),
            u8::from(accepts_shell_wrapper),
            u8::from(native_inherited.is_some()),
            u8::from(verified),
        ]);
        hash.update([match &shell {
            BackendShell::Bash { .. } => 0,
            BackendShell::PosixSh { .. } => 1,
            BackendShell::Unknown => 2,
        }]);
        hash_env_part(&mut hash, shell.binary_path().as_bytes());
        let mut session_hash = hash.clone();
        hash_env_part(&mut hash, exports.as_bytes());
        if let Some(env) = &native_inherited {
            for (key, value) in env {
                hash_env_part(&mut hash, key.as_encoded_bytes());
                hash_env_part(&mut hash, value.as_encoded_bytes());
                hash_env_part(&mut session_hash, key.as_encoded_bytes());
                hash_env_part(&mut session_hash, value.as_encoded_bytes());
            }
        }
        let fingerprint = hash.finalize().into();
        // The first native dump makes inherited variables and launch defaults
        // explicit. Compare effective overrides, independent of env dump order.
        // Keep opaque backends and malformed export scripts byte-exact.
        let session_fingerprint = match (&native_inherited, parsed) {
            (Some(env), Some(mut values)) => {
                if exports.is_empty() {
                    values.extend(
                        crate::implementations::bash::ANTI_HANG_DEFAULTS
                            .into_iter()
                            .filter(|(key, _)| !env.contains_key(OsStr::new(key)))
                            .map(|(key, value)| (key.to_owned(), value.to_owned())),
                    );
                }
                let overrides: BTreeMap<_, _> = values.into_iter().collect();
                session_hash.update(b"effective exports");
                for (key, value) in overrides {
                    if env
                        .get(OsStr::new(&key))
                        .is_some_and(|v| v == OsStr::new(&value))
                    {
                        continue;
                    }
                    hash_env_part(&mut session_hash, key.as_bytes());
                    hash_env_part(&mut session_hash, value.as_bytes());
                }
                session_hash.finalize().into()
            }
            _ => fingerprint,
        };
        Self {
            policy,
            issue,
            fingerprint,
            session_fingerprint,
            native_inherited,
        }
    }

    /// Whether the backend binds the environment and its startup checks passed.
    pub fn is_verified(&self) -> bool {
        self.native_inherited.is_some() && self.issue.is_none()
    }

    /// The backend policy observed when the startup evidence was captured.
    pub fn readonly_env_policy(&self) -> ReadonlyEnvPolicy {
        self.policy
    }

    /// Digest for internal approval receipts. Keep it out of logs and tool output.
    pub fn fingerprint(&self) -> [u8; 32] {
        self.fingerprint
    }

    /// Stable reusable grant key. Never use it to validate a single dispatch.
    pub fn session_fingerprint(&self) -> [u8; 32] {
        self.session_fingerprint
    }

    pub(crate) fn native_inherited(&self) -> Option<&BTreeMap<OsString, OsString>> {
        self.native_inherited.as_ref()
    }

    /// Supply synthetic inputs for isolated shell analysis tests.
    #[cfg(feature = "test-support")]
    pub fn for_analysis_test(policy: ReadonlyEnvPolicy, issue: Option<ShellAnalysisIssue>) -> Self {
        Self {
            policy,
            issue,
            fingerprint: [0; 32],
            session_fingerprint: [0; 32],
            native_inherited: None,
        }
    }
}

fn hash_env_part(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

impl fmt::Debug for ShellEnvironmentEvidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShellEnvironmentEvidence")
            .field("policy", &self.policy)
            .field("issue", &self.issue)
            .finish_non_exhaustive()
    }
}

pub struct ShellAnalysisContext<'a> {
    pub cwd: &'a Path,
    pub exports: &'a [(String, String)],
    pub shell: &'a BackendShell,
    pub environment: &'a ShellEnvironmentEvidence,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellAccessKind {
    Read,
    Edit,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellPathExtent {
    Entry,
    Tree,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShellFileAccess {
    pub(crate) effect: Effect,
    /// Conditional mkdir -p creation. Local metadata must establish whether this edit occurs.
    pub create_if_missing: bool,
    pub kind: ShellAccessKind,
    pub path: PathBuf,
    pub extent: ShellPathExtent,
    pub source: Range<usize>,
    pub identity_invalidated: bool,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellTransferKind {
    Copy,
    Move,
    Install,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellDestinationMode {
    Infer,
    Directory,
    Exact,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShellDeferredWrite {
    pub kind: ShellTransferKind,
    pub source_accesses: Vec<usize>,
    pub destination: PathBuf,
    pub(crate) destination_access: usize,
    pub mode: ShellDestinationMode,
    pub source: Range<usize>,
    pub identity_invalidated: bool,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShellAnalysis {
    pub(crate) protected_paths: ProtectedPaths,
    pub(crate) expanded_denial: Option<String>,
    /// Budget already charged for accesses, deferred operations and control-flow candidates.
    pub candidate_count: usize,
    pub files: Vec<ShellFileAccess>,
    /// Raw operand indices whose role is unknown. Require both Read and
    /// Edit policy checks against the same resolved identity and aliases.
    pub(crate) possible_edits: BTreeSet<usize>,
    // A prefix of the mutation log for each access. Concurrent scopes widen
    // this prefix to include the whole group. Sorted indices address files.
    pub(crate) mutation_accesses: Vec<usize>,
    pub(crate) mutation_prefixes: Vec<usize>,
    pub deferred_writes: Vec<ShellDeferredWrite>,
    pub command_spans: Vec<Range<usize>>,
    pub issues: Vec<ShellAnalysisIssue>,
    pub dangerous: Vec<DangerousShellOperation>,
    pub requires_classifier: bool,
    /// Candidate only. Approval must still verify the workspace, paths and Git configuration.
    pub git_inspection: bool,
    pub git_cwd: Option<PathBuf>,
    pub(crate) git_queries: Vec<super::inspection::GitQuery>,
    pub directories: Vec<PathBuf>,
    pub(crate) uses_rg: bool,
    pub(crate) search_hidden: bool,
    pub(crate) search_no_ignore: bool,
    /// A simple read with fully modeled operands, subject to read-only lock proof.
    pub file_inspection: Option<String>,
    pub safety: ShellCommandSafety,
}

#[derive(Clone)]
pub(super) struct Word {
    pub value: Option<String>,
    pub span: Range<usize>,
}
impl Word {
    pub fn text(&self) -> Option<&str> {
        self.value.as_deref()
    }
}
#[derive(Clone, PartialEq)]
pub(super) struct Scope {
    pub cwd: PathBuf,
    pub(super) alternate_cwd: Option<PathBuf>,
    stack: Vec<PathBuf>,
    vars: Rc<BTreeMap<String, String>>,
    exported: Rc<BTreeSet<String>>,
}

#[derive(Clone)]
pub(super) struct Analyzer {
    pub(super) deny_only: bool,
    pub(super) needs_expansion: bool,
    initial_cwd: PathBuf,
    auto: bool,
    model_gap: Option<ShellAnalysisIssue>,
    pub(super) reviewable_leaf: Option<Range<usize>>,
    pub result: ShellAnalysis,
    candidates: usize,
    nodes: usize,
    decoded_bytes: usize,
    // Identity changes are published after recording the operands of their own command.
    mutations: Vec<usize>,
}

impl Analyzer {
    pub(super) fn issue(&mut self, i: ShellAnalysisIssue) {
        if !self.result.issues.contains(&i) {
            self.result.issues.push(i);
        }
    }
    // Only a missing command/option model can take this path. Structural
    // failures (including an identically named issue elsewhere in the AST)
    // still call issue() and always take precedence over model review.
    pub(super) fn model_gap(&mut self, reason: ShellAnalysisIssue) -> bool {
        if !self.auto {
            self.issue(reason);
            return false;
        }
        self.model_gap.get_or_insert(reason);
        self.result.requires_classifier = true;
        true
    }

    pub(super) fn reserve(&mut self) -> bool {
        if self.candidates >= CANDIDATE_LIMIT {
            self.issue(ShellAnalysisIssue::AnalysisLimit);
            return false;
        }
        self.candidates += 1;
        true
    }
    pub(super) fn add(
        &mut self,
        scope: &Scope,
        w: &Word,
        kind: ShellAccessKind,
        extent: ShellPathExtent,
    ) -> Option<usize> {
        self.add_effect(scope, w, kind, extent, Effect::Write)
    }

    pub(super) fn add_effect(
        &mut self,
        scope: &Scope,
        w: &Word,
        kind: ShellAccessKind,
        extent: ShellPathExtent,
        effect: Effect,
    ) -> Option<usize> {
        let Some(v) = w.text().filter(|s| !s.is_empty()) else {
            self.issue(ShellAnalysisIssue::DynamicPath);
            return None;
        };
        if !Path::new(v).is_absolute() {
            if let Some(other) = &scope.alternate_cwd {
                self.issue(ShellAnalysisIssue::UnknownCwd);
                let candidate = other.join(v);
                if candidate != scope.cwd.join(v) && self.reserve() {
                    self.result.mutation_prefixes.push(self.mutations.len());
                    self.result.files.push(ShellFileAccess {
                        effect,
                        create_if_missing: false,
                        kind,
                        extent,
                        path: candidate,
                        source: w.span.clone(),
                        identity_invalidated: true,
                    });
                }
            }
        }
        if !self.reserve() {
            return None;
        }
        let path = scope.cwd.join(v);
        let invalid = self
            .mutations
            .iter()
            .any(|&i| related(&self.result.files[i].path, &path));
        if invalid {
            self.issue(ShellAnalysisIssue::IdentityMutation);
        }
        let idx = self.result.files.len();
        self.result.mutation_prefixes.push(self.mutations.len());
        self.result.files.push(ShellFileAccess {
            effect,
            create_if_missing: false,
            kind,
            extent,
            path,
            source: w.span.clone(),
            identity_invalidated: invalid,
        });
        Some(idx)
    }
    pub(super) fn mutate(&mut self, idx: usize) {
        if self.mutations.len() < CANDIDATE_LIMIT {
            self.mutations.push(idx);
        }
    }
    fn concurrent(&mut self, files: usize, writes: usize, mutations: usize) {
        let paths: Vec<_> = self.mutations[mutations..]
            .iter()
            .map(|&i| (i, self.result.files[i].path.clone()))
            .collect();
        self.result.mutation_prefixes[files..].fill(self.mutations.len());
        let mut invalid = false;
        for (index, f) in self.result.files.iter_mut().enumerate().skip(files) {
            // Read and possible edit describe one operand. It cannot race
            // with itself, but still conflicts with every other access.
            if paths.iter().any(|(write, p)| {
                (*write != index || !self.result.possible_edits.contains(&index))
                    && related(p, &f.path)
            }) {
                f.identity_invalidated = true;
                invalid = true;
            }
        }
        for op in &mut self.result.deferred_writes[writes..] {
            if paths.iter().any(|(_, p)| related(p, &op.destination)) {
                op.identity_invalidated = true;
                invalid = true;
            }
        }
        if invalid {
            self.issue(ShellAnalysisIssue::IdentityMutation);
        }
    }

    fn walk(
        &mut self,
        n: Node<'_>,
        src: &str,
        scope: &mut Scope,
        depth: usize,
        outer: Option<&Range<usize>>,
        success: bool,
    ) {
        if depth > MAX_DEPTH || self.nodes >= MAX_NODES || self.decoded_bytes > MAX_BYTES * 4 {
            self.issue(ShellAnalysisIssue::AnalysisLimit);
            return;
        }
        self.nodes += 1;
        match n.kind() {
            "program"
            | "compound_statement"
            | "command_substitution"
            | "process_substitution"
            | "subshell" => {
                // A subshell owns its state no matter which parent grammar node contains it.
                let mut isolated;
                let scope = if n.kind() == "subshell" {
                    isolated = scope.clone();
                    &mut isolated
                } else {
                    scope
                };
                let mut c = n.walk();
                let concurrent = n.children(&mut c).any(|child| child.kind() == "&");
                let marks = (
                    self.result.files.len(),
                    self.result.deferred_writes.len(),
                    self.mutations.len(),
                );
                let mut c = n.walk();
                for child in n.named_children(&mut c) {
                    if child.next_sibling().is_some_and(|s| s.kind() == "&") {
                        self.walk(child, src, &mut scope.clone(), depth + 1, outer, false);
                    } else {
                        self.walk(
                            child,
                            src,
                            scope,
                            depth
                                + usize::from(matches!(
                                    n.kind(),
                                    "compound_statement" | "subshell"
                                )),
                            outer,
                            false,
                        );
                    }
                }
                if concurrent {
                    self.concurrent(marks.0, marks.1, marks.2);
                }
            }
            "list" => {
                if !self.reserve() {
                    return;
                }
                let before = scope.clone();
                let and = n.child(1).is_some_and(|op| op.kind() == "&&");
                if let Some(left) = n.named_child(0) {
                    self.walk(left, src, scope, depth + 1, outer, and);
                }
                if let Some(right) = n.named_child(1) {
                    self.walk(right, src, scope, depth + 1, outer, success);
                }
                if !success && before != *scope {
                    // Either side may have failed. Keep lexical candidates for subsequent Deny evaluation.
                    if before.cwd != scope.cwd {
                        scope.alternate_cwd = Some(before.cwd);
                    }
                    Rc::make_mut(&mut scope.vars).retain(|k, v| before.vars.get(k) == Some(v));
                }
            }
            "pipeline" => {
                let marks = (
                    self.result.files.len(),
                    self.result.deferred_writes.len(),
                    self.mutations.len(),
                );
                let mut c = n.walk();
                for child in n.named_children(&mut c) {
                    if !self.reserve() {
                        break;
                    }
                    self.walk(child, src, &mut scope.clone(), depth + 1, outer, false);
                }
                self.concurrent(marks.0, marks.1, marks.2);
            }
            "redirected_statement" => {
                let mut extra = Vec::new();
                let mut c = n.walk();
                for redirect in n
                    .named_children(&mut c)
                    .filter(|ch| ch.kind().ends_with("_redirect"))
                {
                    self.walk(redirect, src, scope, depth, outer, false);
                    // tree-sitter-bash places argv following a redirect inside that redirect.
                    let mut cur = redirect.walk();
                    let field = if redirect.kind() == "file_redirect" {
                        "destination"
                    } else {
                        "argument"
                    };
                    for ch in redirect
                        .children_by_field_name(field, &mut cur)
                        .skip(usize::from(field == "destination"))
                    {
                        extra.push(self.word(ch, src, scope, outer));
                    }
                }
                if let Some(body) = n.child_by_field_name("body") {
                    if body.kind() == "command" {
                        let (span, mut words) = self.command_words(body, src, scope, depth, outer);
                        words.extend(extra);
                        self.argv(&words, scope, depth, &span, success);
                    } else {
                        if !extra.is_empty() {
                            self.issue(ShellAnalysisIssue::UnsupportedOptions);
                        }
                        self.walk(body, src, scope, depth + 1, outer, success);
                    }
                } else if !extra.is_empty() {
                    self.argv(
                        &extra,
                        scope,
                        depth,
                        &outer.cloned().unwrap_or_else(|| n.byte_range()),
                        success,
                    );
                }
            }
            "command" => {
                let (span, words) = self.command_words(n, src, scope, depth, outer);
                let simple = outer.is_none()
                    && super::inspection::simple_invocation(n, src, &self.initial_cwd, scope);
                let chain = outer.is_none()
                    && scope.cwd == self.initial_cwd
                    && super::inspection::literal_chain(n, src);
                if simple || chain {
                    if super::inspection::git(self, scope, &words) {
                        self.result.requires_classifier |= !simple;
                        return;
                    }
                    let name = words.first().and_then(Word::text);
                    if simple {
                        self.result.file_inspection = name
                            .filter(|name| {
                                matches!(
                                    *name,
                                    "cat" | "head" | "tail" | "wc" | "grep" | "rg" | "ls" | "find"
                                )
                            })
                            .map(str::to_owned);
                    } else if matches!(name, Some("rg" | "grep"))
                        && super::inspection::search_pipeline(n, src)
                    {
                        self.result.file_inspection = name.map(str::to_owned);
                        self.result.requires_classifier = true;
                    }
                    if super::inspection::reviewable_command(&words) {
                        self.reviewable_leaf = Some(span.clone());
                    }
                }
                self.argv(&words, scope, depth, &span, success);
            }
            "file_redirect" => {
                self.substitutions(n, src, scope, depth, outer);
                let mut c = n.walk();
                let op = n.children(&mut c).find(|c| !c.is_named()).map(|c| c.kind());
                let mut c = n.walk();
                let mut ds = n.children_by_field_name("destination", &mut c);
                if let Some(dest) = ds.next() {
                    let w = self.word(dest, src, scope, outer);
                    let fd = w.text().is_some_and(|s| {
                        s == "-"
                            || !s.is_empty()
                                && s.strip_suffix('-')
                                    .unwrap_or(s)
                                    .bytes()
                                    .all(|b| b.is_ascii_digit())
                    });
                    match op {
                        Some(">&" | "<&") if fd => {}
                        Some("<") => {
                            self.add(scope, &w, ShellAccessKind::Read, ShellPathExtent::Entry);
                        }
                        Some(">" | ">>" | "&>" | "&>>" | ">|" | ">&") => {
                            if let Some(idx) =
                                self.add(scope, &w, ShellAccessKind::Edit, ShellPathExtent::Entry)
                            {
                                self.mutate(idx);
                            }
                        }
                        _ => self.issue(ShellAnalysisIssue::UnsupportedOptions),
                    }
                }
            }
            "herestring_redirect" => self.substitutions(n, src, scope, depth, outer),
            "heredoc_redirect" => {
                let mut c = n.walk();
                for (i, child) in n.children(&mut c).enumerate() {
                    if !child.is_named() {
                        continue;
                    }
                    if n.field_name_for_child(i as u32) == Some("argument") {
                        self.substitutions(child, src, scope, depth, outer);
                        continue;
                    }
                    match child.kind() {
                        "heredoc_start" | "heredoc_end" | "file_descriptor" => {}
                        "heredoc_body" => self.substitutions(child, src, scope, depth, outer),
                        _ => self.walk(child, src, scope, depth + 1, outer, false),
                    }
                }
            }
            "declaration_command"
                if self.deny_only && n.child(0).is_some_and(|c| c.kind() == "export") =>
            {
                let mut cursor = n.walk();
                for child in n.named_children(&mut cursor) {
                    if child.kind() == "variable_assignment" {
                        self.walk(child, src, scope, depth + 1, outer, false);
                        if let Some(key) = child.child_by_field_name("name") {
                            Rc::make_mut(&mut scope.exported).insert(node_text(key, src).into());
                        }
                    }
                }
            }
            "variable_assignment" => {
                self.substitutions(n, src, scope, depth, outer);
                let key = n
                    .child_by_field_name("name")
                    .map(|c| node_text(c, src))
                    .unwrap_or("");
                // Assignment values undergo tilde and parameter expansion, but
                // pathname expansion only happens at an unquoted use site.
                let val = n
                    .child_by_field_name("value")
                    .and_then(|c| literal(c, src, &scope.vars, self.deny_only, 0, self.deny_only));
                if !ordinary_key(key)
                    || !node_text(n, src)
                        .strip_prefix(key)
                        .is_some_and(|s| s.starts_with('='))
                {
                    self.issue(ShellAnalysisIssue::UnknownCommand);
                    scope.vars = Rc::default();
                } else if scope.vars.len() < CANDIDATE_LIMIT
                    && val.as_ref().is_some_and(|s| s.len() <= 4096)
                {
                    Rc::make_mut(&mut scope.vars).insert(key.into(), val.unwrap_or_default());
                } else {
                    Rc::make_mut(&mut scope.vars).remove(key);
                    self.issue(ShellAnalysisIssue::DynamicPath);
                }
            }
            "comment" => {}
            "negated_command" | "variable_assignments" => {
                let mut c = n.walk();
                for child in n.named_children(&mut c) {
                    self.walk(child, src, scope, depth + 1, outer, false);
                }
            }
            _ => {
                self.issue(ShellAnalysisIssue::UnknownCommand);
                let mut c = n.walk();
                for child in n.named_children(&mut c) {
                    self.walk(child, src, &mut scope.clone(), depth + 1, outer, false);
                }
                scope.vars = Rc::default();
            }
        }
    }

    fn command_words(
        &mut self,
        n: Node<'_>,
        src: &str,
        scope: &mut Scope,
        depth: usize,
        outer: Option<&Range<usize>>,
    ) -> (Range<usize>, Vec<Word>) {
        let range = outer.cloned().unwrap_or_else(|| n.byte_range());
        self.result.command_spans.push(range.clone());
        let mut words = Vec::new();
        let mut c = n.walk();
        for (idx, child) in n.children(&mut c).enumerate() {
            match n.field_name_for_child(idx as u32) {
                Some("name" | "argument") => {
                    self.substitutions(child, src, scope, depth, outer);
                    let v = child
                        .named_child(0)
                        .filter(|_| child.kind() == "command_name")
                        .unwrap_or(child);
                    words.push(self.word(v, src, scope, outer));
                }
                _ if child.kind().ends_with("_redirect") => {
                    self.walk(child, src, scope, depth, outer, false)
                }
                _ if child.is_named() => {
                    self.issue(ShellAnalysisIssue::UnknownCommand);
                    self.substitutions(child, src, scope, depth, outer);
                }
                _ => {}
            }
        }
        (range, words)
    }
    fn substitutions(
        &mut self,
        n: Node<'_>,
        src: &str,
        scope: &Scope,
        depth: usize,
        outer: Option<&Range<usize>>,
    ) {
        self.find_substitutions(n, src, scope, depth, outer, 0);
    }
    fn find_substitutions(
        &mut self,
        n: Node<'_>,
        src: &str,
        scope: &Scope,
        depth: usize,
        outer: Option<&Range<usize>>,
        syntax_depth: usize,
    ) {
        if syntax_depth > 32 || self.nodes >= MAX_NODES {
            self.issue(ShellAnalysisIssue::AnalysisLimit);
            return;
        }
        self.nodes += 1;
        if matches!(n.kind(), "command_substitution" | "process_substitution") {
            self.walk(n, src, &mut scope.clone(), depth + 1, outer, false);
            return;
        }
        let mut c = n.walk();
        for ch in n.named_children(&mut c) {
            self.find_substitutions(ch, src, scope, depth, outer, syntax_depth + 1);
        }
    }
    fn word(
        &mut self,
        n: Node<'_>,
        src: &str,
        scope: &Scope,
        outer: Option<&Range<usize>>,
    ) -> Word {
        let value = if self.decoded_bytes > MAX_BYTES * 4 {
            self.issue(ShellAnalysisIssue::AnalysisLimit);
            None
        } else {
            literal(n, src, &scope.vars, false, 0, self.deny_only)
        };
        self.decoded_bytes += value.as_ref().map_or(0, String::len);
        if value.is_none() {
            self.issue(ShellAnalysisIssue::DynamicPath);
        }
        Word {
            value,
            span: outer.cloned().unwrap_or_else(|| n.byte_range()),
        }
    }

    fn argv(
        &mut self,
        words: &[Word],
        scope: &mut Scope,
        depth: usize,
        span: &Range<usize>,
        success: bool,
    ) {
        if depth > MAX_DEPTH {
            self.issue(ShellAnalysisIssue::AnalysisLimit);
            return;
        }
        let Some((cmd, args)) = words.split_first() else {
            self.issue(ShellAnalysisIssue::UnknownCommand);
            return;
        };
        let Some(name) = cmd.text() else {
            self.issue(ShellAnalysisIssue::UnknownCommand);
            return;
        };
        let executable_path = name.contains('/');
        let name = if name == "/usr/local/bin/git" {
            "git"
        } else {
            name.strip_prefix("/usr/bin/")
                .or_else(|| name.strip_prefix("/bin/"))
                .filter(|v| !v.contains('/'))
                .unwrap_or(name)
        };
        if executable_path && matches!(name, "cd" | "pushd" | "popd" | "command") {
            self.issue(ShellAnalysisIssue::UnknownCommand);
            return;
        }
        // Extra destructive-command models only feed the mandatory deny.
        // Preserve the normal approval requirements of unfamiliar commands.
        if matches!(
            name,
            "sudo" | "xargs" | "exec" | "truncate" | "unlink" | "shred"
        ) {
            self.needs_expansion = true;
            if self.deny_only && matches!(name, "sudo" | "xargs" | "exec") {
                if let Some(inner) = catastrophic::wrapped_args(name, args) {
                    self.argv(inner, &mut scope.clone(), depth + 1, span, false);
                }
                return;
            }
        }
        match name {
            "cd" | "pushd" | "popd" => {
                let args = args.strip_prefix_option("--");
                let old = scope.cwd.clone();
                let next = if name == "popd" && args.is_empty() {
                    scope.stack.pop()
                } else if name != "popd" && args.len() == 1 {
                    args[0]
                        .text()
                        .filter(|s| !s.is_empty() && !s.starts_with('-'))
                        .map(|v| scope.cwd.join(v))
                } else {
                    None
                };
                if let Some(next) = next {
                    if name == "pushd" && scope.stack.len() < MAX_DEPTH {
                        scope.stack.push(scope.cwd.clone());
                    }
                    if self.reserve() {
                        self.result.directories.push(next.clone());
                    }
                    scope.cwd = next;
                } else {
                    self.issue(ShellAnalysisIssue::UnknownCwd);
                }
                if !success {
                    scope.alternate_cwd = Some(old);
                }
            }
            "sh" | "bash" | "/bin/sh" | "/bin/bash" => {
                let flag = args.first().and_then(Word::text);
                let login = matches!(flag, Some("-lc" | "-cl"));
                self.needs_expansion |= login;
                if flag == Some("-c") || (login && self.deny_only) {
                    if let Some(body) = args.get(1).and_then(Word::text) {
                        if let Some(tree) = parse_shell_tree(body) {
                            if tree.root_node().has_error() {
                                self.issue(ShellAnalysisIssue::UnknownCommand);
                            }
                            let mut inner = scope.clone();
                            // Local shell variables may not be exported to the interpreter.
                            Rc::make_mut(&mut inner.vars).retain(|k, _| inner.exported.contains(k));
                            self.walk(
                                tree.root_node(),
                                body,
                                &mut inner,
                                depth + 1,
                                Some(&args[1].span),
                                false,
                            );
                            return;
                        }
                    }
                }
                self.issue(ShellAnalysisIssue::UnknownCommand);
            }
            "command"
                if self.reviewable_leaf.as_ref() == Some(span)
                    && args.first().and_then(Word::text) == Some("-v") =>
            {
                self.result.requires_classifier = true;
            }
            "command" | "env" | "nice" | "nohup" | "timeout" => {
                let mut args = args;
                if name == "nice" && args.first().and_then(Word::text) == Some("-n") {
                    if args
                        .get(1)
                        .and_then(Word::text)
                        .and_then(|s| s.parse::<i64>().ok())
                        .is_none()
                    {
                        self.issue(ShellAnalysisIssue::UnsupportedOptions);
                        return;
                    }
                    args = &args[2..];
                }
                args = args.strip_prefix_option("--");
                if name == "timeout" {
                    if !args.first().and_then(Word::text).is_some_and(|s| {
                        s.trim_end_matches(['s', 'm', 'h', 'd'])
                            .parse::<f64>()
                            .is_ok()
                    }) {
                        self.issue(ShellAnalysisIssue::UnsupportedOptions);
                        return;
                    }
                    args = &args[1..];
                }
                let mut child_scope = scope.clone();
                if name == "env" {
                    while let Some((key, value)) = args
                        .first()
                        .and_then(Word::text)
                        .and_then(|s| s.split_once('='))
                    {
                        if !ordinary_key(key) || key == "PATH" {
                            self.issue(ShellAnalysisIssue::StartupEnvironmentUnverified);
                        } else if child_scope.vars.len() < CANDIDATE_LIMIT && value.len() <= 4096 {
                            Rc::make_mut(&mut child_scope.vars).insert(key.into(), value.into());
                            Rc::make_mut(&mut child_scope.exported).insert(key.into());
                        } else {
                            self.issue(ShellAnalysisIssue::AnalysisLimit);
                        }
                        args = &args[1..];
                    }
                }
                if args
                    .first()
                    .and_then(Word::text)
                    .is_none_or(|s| s.starts_with('-'))
                {
                    self.issue(ShellAnalysisIssue::UnsupportedOptions);
                    return;
                }
                if name == "nohup" {
                    self.issue(ShellAnalysisIssue::TargetProofUnavailable);
                }
                if name == "command" {
                    self.argv(args, scope, depth + 1, span, success);
                } else {
                    self.argv(args, &mut child_scope, depth + 1, span, false);
                }
            }
            _ => access_commands::leaf(self, name, args, scope, span),
        }
    }
}

trait WordSlice {
    fn strip_prefix_option(&self, value: &str) -> &[Word];
}
impl WordSlice for [Word] {
    fn strip_prefix_option(&self, value: &str) -> &[Word] {
        if self.first().and_then(Word::text) == Some(value) {
            &self[1..]
        } else {
            self
        }
    }
}

fn related(a: &Path, b: &Path) -> bool {
    a.starts_with(b)
        || b.starts_with(a)
        || [a, b]
            .iter()
            .any(|p| p.components().any(|c| c == std::path::Component::ParentDir))
}

fn ordinary_key(k: &str) -> bool {
    !k.is_empty()
        && !k.as_bytes()[0].is_ascii_digit()
        && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !crate::is_unsafe_startup_env_key(k)
        && !matches!(
            k,
            "RANDOM"
                | "SRANDOM"
                | "SECONDS"
                | "LINENO"
                | "BASHPID"
                | "PPID"
                | "UID"
                | "EUID"
                | "PWD"
                | "OLDPWD"
                | "_"
                | "IFS"
                | "CDPATH"
                | "GLOBIGNORE"
                | "OPTIND"
                | "HISTCMD"
                | "EPOCHSECONDS"
                | "EPOCHREALTIME"
                | "SHELLOPTS"
                | "DIRSTACK"
                | "FUNCNAME"
                | "GROUPS"
                | "PIPESTATUS"
                | "SHLVL"
        )
        && !k.starts_with("BASH")
        && k != "PATH"
}
fn literal(
    n: Node<'_>,
    src: &str,
    vars: &BTreeMap<String, String>,
    quoted: bool,
    level: usize,
    deny_only: bool,
) -> Option<String> {
    if level > MAX_DEPTH {
        return None;
    }
    let t = node_text(n, src);
    match n.kind() {
        "raw_string" => Some(unquote_argument(n, src)),
        "word" if deny_only && n.named_child_count() == 0 => catastrophic::expand_word(
            t,
            vars.get("HOME"),
            level == 0 || n.prev_sibling().is_none(),
            !quoted,
        ),
        "word" | "number"
            if n.named_child_count() == 0
                && !t.starts_with('~')
                && !super::safety_rules::has_shell_pattern_expansion(t) =>
        {
            Some(unquote_argument(n, src))
        }
        "string_content" => Some(super::unquote_double_quoted(t)),
        "string" | "concatenation" => {
            if !deny_only && n.kind() == "concatenation" {
                let mut raw = String::new();
                super::collect_unquoted_pattern_text(n, src, &mut raw);
                if super::safety_rules::has_shell_pattern_expansion(&raw) {
                    return None;
                }
            }
            let mut out = String::new();
            let mut cursor = n.walk();
            for child in n.children(&mut cursor) {
                if n.kind() == "string" && child.kind() == "\"" {
                    continue;
                }
                let part = literal(
                    child,
                    src,
                    vars,
                    quoted || n.kind() == "string",
                    level + 1,
                    deny_only,
                )?;
                if out.len() + part.len() > MAX_BYTES {
                    return None;
                }
                out.push_str(&part);
            }
            Some(out)
        }
        "expansion" | "simple_expansion" => {
            let k = t
                .strip_prefix("${")
                .and_then(|s| s.strip_suffix('}'))
                .or_else(|| t.strip_prefix('$'))?;
            let v = vars.get(k)?;
            if deny_only
                && !quoted
                && !v.contains(char::is_whitespace)
                && v.contains(['*', '?', '['])
            {
                return catastrophic::expand_word(v, None, false, true);
            }
            (quoted
                || !v.is_empty()
                    && !v.contains(char::is_whitespace)
                    && !v.contains(['*', '?', '[']))
            .then(|| v.clone())
        }
        _ => None,
    }
}

/// Analyze shell syntax against the supplied snapshot without inspecting host state.
pub fn analyze_shell_command(command: &str, context: &ShellAnalysisContext<'_>) -> ShellAnalysis {
    analyze(command, context, false)
}

impl ShellAnalysis {
    /// Preserve mandatory evidence checks while routing unmodeled, literal
    /// invocations to Auto's reviewer. This never grants execution or a read lock.
    pub fn for_auto(command: &str, context: &ShellAnalysisContext<'_>) -> Self {
        analyze(command, context, true)
    }
}

fn analyze(command: &str, context: &ShellAnalysisContext<'_>, auto: bool) -> ShellAnalysis {
    let mut a = Analyzer {
        deny_only: false,
        needs_expansion: false,
        initial_cwd: context.cwd.to_owned(),
        auto,
        model_gap: None,
        reviewable_leaf: None,
        result: ShellAnalysis {
            protected_paths: ProtectedPaths::new(context),
            expanded_denial: None,
            candidate_count: 0,
            files: vec![],
            possible_edits: BTreeSet::new(),
            mutation_accesses: vec![],
            mutation_prefixes: vec![],
            deferred_writes: vec![],
            command_spans: vec![],
            issues: vec![],
            dangerous: vec![],
            requires_classifier: false,
            git_inspection: false,
            git_cwd: None,
            git_queries: Vec::new(),
            directories: Vec::new(),
            uses_rg: false,
            search_hidden: false,
            search_no_ignore: false,
            file_inspection: None,
            safety: ShellCommandSafety::Unknown,
        },
        candidates: 0,
        nodes: 0,
        decoded_bytes: 0,
        mutations: vec![],
    };
    if let Some(i) = context.environment.issue {
        a.issue(i);
    }
    if context.environment.policy == ReadonlyEnvPolicy::Untrusted {
        a.issue(ShellAnalysisIssue::StartupEnvironmentUnverified);
    }
    if matches!(context.shell, BackendShell::Unknown) {
        a.issue(ShellAnalysisIssue::UnsupportedDialect);
    }
    if !context.cwd.is_absolute() {
        a.issue(ShellAnalysisIssue::UnknownCwd);
    }
    if command.len() > MAX_BYTES || context.exports.len() > CANDIDATE_LIMIT {
        a.issue(ShellAnalysisIssue::AnalysisLimit);
        return a.result;
    }
    let Some(t) = parse_shell_tree(command) else {
        a.issue(ShellAnalysisIssue::UnknownCommand);
        return a.result;
    };
    let root = t.root_node();
    if root.has_error() {
        a.issue(ShellAnalysisIssue::UnknownCommand);
    }
    let vars: BTreeMap<_, _> = context
        .exports
        .iter()
        .filter(|(k, v)| ordinary_key(k) && k.len() <= 256 && v.len() <= 4096)
        .cloned()
        .collect();
    let mut scope = Scope {
        cwd: context.cwd.to_owned(),
        alternate_cwd: None,
        exported: Rc::new(vars.keys().cloned().collect()),
        vars: Rc::new(vars),
        stack: vec![],
    };
    // Replay unresolved words and extra command models against the same AST. This projection
    // can refuse a command, never discharge DynamicPath or grant approval. Its
    // symbolic paths must never reach filesystem probes or the ordinary policy.
    let mut initial = a.clone();
    let mut initial_scope = scope.clone();
    a.walk(root, command, &mut scope, 0, None, false);
    if a.needs_expansion || a.result.issues.contains(&ShellAnalysisIssue::DynamicPath) {
        initial.deny_only = true;
        let home = a.result.protected_paths.expansion_home();
        Rc::make_mut(&mut initial_scope.vars)
            .entry("HOME".into())
            .or_insert(home);
        Rc::make_mut(&mut initial_scope.exported).insert("HOME".into());
        initial.walk(root, command, &mut initial_scope, 0, None, false);
        a.result.expanded_denial = initial.result.static_refusal();
    }
    if !a.result.issues.contains(&ShellAnalysisIssue::AnalysisLimit) {
        a.result.safety = classify_parsed(root, command, GitConfigProbe::Skip, true);
    }
    if !a.result.directories.is_empty()
        && (context
            .exports
            .iter()
            .any(|(k, v)| k == "CDPATH" && !v.is_empty())
            || context
                .environment
                .native_inherited()
                .and_then(|env| env.get(OsStr::new("CDPATH")))
                .is_some_and(|v| !v.is_empty()))
    {
        a.issue(ShellAnalysisIssue::UnknownCwd);
    }
    if a.result.uses_rg
        && (context
            .exports
            .iter()
            .any(|(k, v)| k == "RIPGREP_CONFIG_PATH" && !v.is_empty())
            || context
                .environment
                .native_inherited()
                .and_then(|env| env.get(OsStr::new("RIPGREP_CONFIG_PATH")))
                .is_some_and(|s| !s.is_empty()))
    {
        a.issue(ShellAnalysisIssue::SearchConfiguration);
    }
    if let Some(reason) = a.model_gap {
        if !context.environment.is_verified()
            || a.result.safety == ShellCommandSafety::Write
            || a.result
                .files
                .iter()
                .any(|f| f.kind == ShellAccessKind::Edit)
            || !a.result.deferred_writes.is_empty()
        {
            a.issue(reason);
        }
    }
    // Never downgrade a known write just because its arguments look simple.
    if a.reviewable_leaf.is_some() && a.result.safety == ShellCommandSafety::Write {
        a.issue(ShellAnalysisIssue::TargetProofUnavailable);
    }
    a.result.candidate_count = a.candidates;
    // Keep public evidence in source order while preserving the transfer-to-source relation.
    let mut ordered: Vec<_> = a.result.files.into_iter().enumerate().collect();
    ordered.sort_by_key(|(_, f)| f.source.start);
    let mut new_index = vec![0; ordered.len()];
    for (new, (old, _)) in ordered.iter().enumerate() {
        new_index[*old] = new;
    }
    a.result.possible_edits = a
        .result
        .possible_edits
        .into_iter()
        .map(|old| new_index[old])
        .collect();
    a.result.mutation_prefixes = ordered
        .iter()
        .map(|(old, _)| a.result.mutation_prefixes[*old])
        .collect();
    a.result.mutation_accesses = a.mutations.into_iter().map(|old| new_index[old]).collect();
    a.result.files = ordered.into_iter().map(|(_, f)| f).collect();
    for op in &mut a.result.deferred_writes {
        op.destination_access = new_index[op.destination_access];
        for i in &mut op.source_accesses {
            *i = new_index[*i];
        }
    }
    a.result.command_spans.sort_by_key(|r| r.start);
    a.result.dangerous.sort_by_key(|d| d.source.start);
    a.result
}
