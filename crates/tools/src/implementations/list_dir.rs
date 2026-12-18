use std::collections::{HashMap, VecDeque};
use std::path::Path;

use async_trait::async_trait;
use ignore::WalkBuilder;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::backends::{BackendErrorKind, FileIntent};
use crate::paths::resolve_session_path;
use crate::rules::{ReadGuardPhase, ReadPathGuard};
use crate::tool::{ClassifierProjection, Tool, ToolContext, ToolRunResult};
use crate::{clamp_display_text, ListDisplay, ListRow, ToolDisplayData, MAX_DISPLAY_BYTES};

const DEFAULT_MAX_OUTPUT_CHARS: usize = 10_000;
const TOP_K_EXTENSIONS: usize = 3;
const MAX_GLOBAL_ITEMS: usize = 100_000;
const MAX_SEED_ITEMS: usize = 100_000;
const ROOT_TRUNCATION_NOTICE: &str = "    ...\n\n\
    Note: this directory is too large to list fully. Try list_dir on a narrower subdirectory, or \
    use grep.";

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListDirArgs {
    #[schemars(description = "Directory path, relative to the workspace root or absolute.")]
    pub file_path: String,
}

pub struct ListDirTool;

#[async_trait]
impl Tool for ListDirTool {
    type Args = ListDirArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "list_dir"
    }

    fn search_hint(&self) -> &'static str {
        "list directory ls tree files folder"
    }

    fn description(&self) -> &'static str {
        "Lists files and directories in a given path.\n\
         The 'file_path' parameter can be relative to the workspace root or absolute.\n\n\
         Other details:\n    \
         - The result does not display dot-files and dot-directories.\n    \
         - Respects .gitignore patterns (files/directories ignored by git are not shown).\n    \
         - Large directories are summarized with file counts and extension breakdowns instead of listing all files.\n    \
         - On remote workspace backends, lists direct non-hidden entries of file_path without gitignore filtering or recursive summary."
    }

    fn classifier_input(&self, args: &Self::Args) -> String {
        self.classifier_projection(args).text
    }

    fn classifier_projection(&self, args: &Self::Args) -> ClassifierProjection {
        let file_path = crate::classifier_input::redact_and_bound(
            &args.file_path,
            crate::classifier_input::MAX_STRING_CHARS,
        );
        ClassifierProjection {
            text: serde_json::json!({
                "file_path": file_path.text,
            })
            .to_string(),
            truncated: file_path.truncated,
        }
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let root = resolve_session_path(&ctx.cwd, ctx.home_dir.as_deref(), &args.file_path);
        let summary_path = ctx.format_display_path(&root);
        if ctx
            .read_guard
            .as_ref()
            .is_some_and(|g| g.blocks_read(&root, &ctx.read_phase))
        {
            let mut res = crate::tool::permission_denied("");
            res.summary = crate::path_failure_summary(&summary_path, "permission denied");
            return res;
        }
        let authority = ctx.file_backend().authority();
        if authority != "native" && authority != "local" {
            return list_via_backend(ctx, &args, &root, &summary_path).await;
        }
        if ctx.cancel.is_cancelled() {
            return ToolRunResult::from_outcome(
                protocol::InvocationOutcome::Cancelled,
                "cancelled",
                crate::path_failure_summary(&summary_path, "cancelled"),
            );
        }
        if authority == "native" {
            if let Err(err) = ctx
                .file_backend()
                .resolve(&root, FileIntent::Read, &ctx.backend_operation())
                .await
            {
                return match err.kind {
                    BackendErrorKind::Cancelled => ToolRunResult::from_outcome(
                        protocol::InvocationOutcome::Cancelled,
                        "cancelled",
                        crate::path_failure_summary(&summary_path, "cancelled"),
                    ),
                    BackendErrorKind::Denied => {
                        let mut res = crate::tool::permission_denied("");
                        res.summary =
                            crate::path_failure_summary(&summary_path, "permission denied");
                        res
                    }
                    BackendErrorKind::NotFound => ToolRunResult::new(
                        false,
                        format!("not a directory: {summary_path}"),
                        crate::path_failure_summary(&summary_path, "not a directory"),
                    ),
                    _ => ToolRunResult::new(
                        false,
                        format!("Error calling tool: {}", err.message),
                        crate::path_failure_summary(&summary_path, &err.message),
                    ),
                };
            }
        }
        let anchor = ctx.anchored_open_root(&root).or_else(|| {
            ctx.workspace.as_ref().and_then(|ws| {
                crate::rules::anchored_workspace_root(&root, ws.roots()).map(Path::to_path_buf)
            })
        });
        enum WalkOutcome {
            Ready(DirNode, bool),
            Failed(Box<ToolRunResult>),
        }
        let walk_root = root.clone();
        let walk_summary = summary_path.clone();
        let read_guard = ctx.read_guard.clone();
        let read_phase = ctx.read_phase.clone();
        let cancel = ctx.cancel.clone();
        let walk_res = tokio::task::spawn_blocking(move || -> WalkOutcome {
            if cancel.is_cancelled() {
                return WalkOutcome::Failed(Box::new(ToolRunResult::from_outcome(
                    protocol::InvocationOutcome::Cancelled,
                    "cancelled",
                    crate::path_failure_summary(&walk_summary, "cancelled"),
                )));
            }
            let meta = match std::fs::symlink_metadata(&walk_root) {
                Ok(meta) => meta,
                Err(_) => {
                    return WalkOutcome::Failed(Box::new(ToolRunResult::new(
                        false,
                        format!("not a directory: {walk_summary}"),
                        crate::path_failure_summary(&walk_summary, "not a directory"),
                    )));
                }
            };
            if meta.file_type().is_symlink() {
                return WalkOutcome::Failed(Box::new(ToolRunResult::new(
                    false,
                    format!("Path is a symlink: {walk_summary}"),
                    crate::path_failure_summary(&walk_summary, "symlink"),
                )));
            }
            if !meta.is_dir() {
                return WalkOutcome::Failed(Box::new(ToolRunResult::new(
                    false,
                    format!("not a directory: {walk_summary}"),
                    crate::path_failure_summary(&walk_summary, "not a directory"),
                )));
            }
            if let Some(anchor) = anchor {
                if let Err(err) = crate::anchored::verify_dir_nofollow(&anchor, &walk_root) {
                    if crate::anchored::is_nofollow_err(&err) {
                        return WalkOutcome::Failed(Box::new(ToolRunResult::new(
                            false,
                            format!("Path traverses a symlink: {walk_summary}"),
                            crate::path_failure_summary(&walk_summary, "traverses symlink"),
                        )));
                    }
                    return WalkOutcome::Failed(Box::new(ToolRunResult::new(
                        false,
                        format!("not a directory: {walk_summary}"),
                        crate::path_failure_summary(&walk_summary, "not a directory"),
                    )));
                }
            }
            let (tree, truncated) =
                build_tree_with_guard(&walk_root, read_guard.as_ref(), &read_phase, &cancel);
            if cancel.is_cancelled() {
                return WalkOutcome::Failed(Box::new(ToolRunResult::from_outcome(
                    protocol::InvocationOutcome::Cancelled,
                    "cancelled",
                    crate::path_failure_summary(&walk_summary, "cancelled"),
                )));
            }
            WalkOutcome::Ready(tree, truncated)
        })
        .await;
        let (mut tree, truncated) = match walk_res {
            Ok(WalkOutcome::Ready(tree, truncated)) => (tree, truncated),
            Ok(WalkOutcome::Failed(result)) => return *result,
            Err(err) => {
                let err_msg = err.to_string();
                return ToolRunResult::new(
                    false,
                    format!("list_dir failed: {err_msg}"),
                    crate::path_failure_summary(&summary_path, &err_msg),
                );
            }
        };

        let display_path = compute_display_path(ctx, &args.file_path, &root);
        let entry_count = tree.files.len().saturating_add(tree.subdirs.len());
        let (body, rows) = budget_expand(
            &mut tree,
            DEFAULT_MAX_OUTPUT_CHARS,
            TOP_K_EXTENSIONS,
            truncated,
            ROOT_TRUNCATION_NOTICE,
        );
        let trimmed_body = body.trim_end();
        let prompt_text = if trimmed_body.is_empty() {
            format!("- {display_path}/")
        } else {
            format!("- {display_path}/\n{trimmed_body}")
        };
        let noun = if entry_count == 1 { "entry" } else { "entries" };
        let summary = if truncated || prompt_text.contains("too large to list fully") {
            format!("{summary_path} (truncated) ({entry_count} {noun})")
        } else {
            format!("{summary_path} ({entry_count} {noun})")
        };
        ToolRunResult::new(true, prompt_text, summary).with_display(ToolDisplayData::List(
            ListDisplay {
                root: clamp_display_text(&summary_path, MAX_DISPLAY_BYTES),
                rows,
                entry_count,
                truncated,
            },
        ))
    }
}

async fn list_via_backend(
    ctx: &ToolContext,
    args: &ListDirArgs,
    root: &Path,
    summary_path: &str,
) -> ToolRunResult {
    let entries = match ctx.list_backend_dir(root).await {
        Ok(entries) => entries,
        Err(err) => {
            let reason = err.user_message();
            return ToolRunResult::new(
                false,
                format!("failed to list {summary_path}: {reason}"),
                crate::path_failure_summary(summary_path, &reason),
            );
        }
    };
    let mut names = Vec::new();
    for entry in entries {
        if blocked(ctx, &entry.path) {
            continue;
        }
        let Some(name) = entry.path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let rendered = match entry.kind {
            crate::DirectoryEntryKind::Directory => format!("{name}/"),
            _ => name.to_string(),
        };
        names.push(rendered);
    }
    names.sort();
    let entry_count = names.len();
    let display_path = compute_display_path(ctx, &args.file_path, root);
    let header = format!("- {display_path}/");
    let mut out = header.clone();
    let mut truncated = false;
    let notice_overhead = 1usize + ROOT_TRUNCATION_NOTICE.len();
    let line_budget = DEFAULT_MAX_OUTPUT_CHARS.saturating_sub(notice_overhead);
    for name in &names {
        let line = format!("\n  - {name}");
        if out.len().saturating_add(line.len()) > line_budget.max(header.len()) {
            truncated = true;
            break;
        }
        out.push_str(&line);
    }
    if truncated {
        out.push('\n');
        out.push_str(ROOT_TRUNCATION_NOTICE);
    }
    let noun = if entry_count == 1 { "entry" } else { "entries" };
    let summary = if truncated {
        format!("{summary_path} (truncated) ({entry_count} {noun})")
    } else {
        format!("{summary_path} ({entry_count} {noun})")
    };
    ToolRunResult::new(true, out, summary).with_display(ToolDisplayData::List(ListDisplay {
        root: clamp_display_text(summary_path, MAX_DISPLAY_BYTES),
        rows: Vec::new(),
        entry_count,
        truncated,
    }))
}

fn compute_display_path(ctx: &ToolContext, target: &str, root: &Path) -> String {
    let resolved = if target.trim().is_empty() || target.trim() == "." {
        ctx.cwd.clone()
    } else {
        root.to_path_buf()
    };
    ctx.format_display_path(&resolved)
}

fn blocked(ctx: &ToolContext, path: &Path) -> bool {
    blocked_with_guard(ctx.read_guard.as_ref(), &ctx.read_phase, path)
}

fn blocked_with_guard(guard: Option<&ReadPathGuard>, phase: &ReadGuardPhase, path: &Path) -> bool {
    guard.is_some_and(|g| g.blocks_read(path, phase))
}

fn list_dir_walk_builder_with_guard(
    root: &Path,
    guard: Option<ReadPathGuard>,
    phase: ReadGuardPhase,
) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    builder
        .standard_filters(true)
        .follow_links(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true);
    if let Some(guard) = guard {
        builder.filter_entry(move |entry| !guard.blocks_read(entry.path(), &phase));
    }
    builder
}

#[derive(Debug, Default)]
struct DirAccum {
    total_files: usize,
    by_ext: HashMap<String, usize>,
}

impl DirAccum {
    fn add_ext(&mut self, ext: &str) {
        self.total_files += 1;
        *self.by_ext.entry(ext.to_owned()).or_default() += 1;
    }

    fn to_summary(&self, top_n: usize) -> String {
        if self.by_ext.is_empty() {
            return String::new();
        }
        let mut items: Vec<(String, usize)> =
            self.by_ext.iter().map(|(k, v)| (k.clone(), *v)).collect();
        items.sort_by(|a, b| match b.1.cmp(&a.1) {
            std::cmp::Ordering::Equal => a.0.cmp(&b.0),
            other => other,
        });
        let mut parts: Vec<String> = Vec::new();
        let mut top_sum: usize = 0;
        for (ext, count) in items.iter().take(top_n) {
            top_sum += *count;
            if ext == "no-ext" {
                parts.push(format!("{count} *no-ext"));
            } else {
                parts.push(format!("{count} *.{ext}"));
            }
        }
        let ellipsis = if top_sum < self.total_files {
            ", ..."
        } else {
            ""
        };
        let file_word = if self.total_files == 1 {
            "file"
        } else {
            "files"
        };
        format!(
            "[{} {} in subtree: {}{ellipsis}]",
            self.total_files,
            file_word,
            parts.join(", ")
        )
    }
}

fn ext_key_from_path(path: &Path) -> String {
    path.extension().map_or("no-ext".to_string(), |s| {
        s.to_string_lossy().to_ascii_lowercase()
    })
}

#[derive(Debug)]
struct DirNode {
    depth: usize,
    files: Vec<String>,
    subdirs: Vec<String>,
    children: HashMap<String, DirNode>,
    subtree: DirAccum,
    is_expanded: bool,
}

impl DirNode {
    fn new(depth: usize) -> Self {
        Self {
            depth,
            files: Vec::new(),
            subdirs: Vec::new(),
            children: HashMap::new(),
            subtree: DirAccum::default(),
            is_expanded: false,
        }
    }

    fn add_item(&mut self, rel_parts: &[&str], is_dir: bool) {
        if rel_parts.is_empty() {
            return;
        }
        if rel_parts.len() == 1 {
            let name = rel_parts[0].to_owned();
            if is_dir {
                let key = format!("{name}/");
                if !self.children.contains_key(&key) {
                    self.children
                        .insert(key.clone(), DirNode::new(self.depth + 1));
                    self.subdirs.push(key);
                }
            } else {
                let ext = ext_key_from_path(Path::new(&name));
                self.files.push(name);
                self.subtree.add_ext(&ext);
            }
            return;
        }
        let subdir = rel_parts[0];
        let key = format!("{subdir}/");
        if !self.children.contains_key(&key) {
            self.children
                .insert(key.clone(), DirNode::new(self.depth + 1));
            self.subdirs.push(key.clone());
        }
        let child = self.children.get_mut(&key).expect("just inserted");
        child.add_item(&rel_parts[1..], is_dir);
        if !is_dir {
            let ext = ext_key_from_path(Path::new(rel_parts.last().unwrap()));
            self.subtree.add_ext(&ext);
        }
    }

    fn sort_recursive(&mut self) {
        self.files.sort_by_key(|a| a.to_ascii_lowercase());
        self.subdirs.sort_by_key(|a| a.to_ascii_lowercase());
        for child in self.children.values_mut() {
            child.sort_recursive();
        }
    }

    fn all_subitems_sorted(&self) -> Vec<&str> {
        let mut items: Vec<&str> = self
            .files
            .iter()
            .map(String::as_str)
            .chain(self.subdirs.iter().map(String::as_str))
            .collect();
        items.sort_by_key(|a| a.to_ascii_lowercase());
        items
    }

    fn subitem_line(&self, name: &str) -> String {
        let indent = "  ".repeat(self.depth + 1);
        format!("{indent}- {name}")
    }

    fn summary_str(&self, top_k: usize) -> String {
        self.subtree.to_summary(top_k)
    }

    fn summary_char_cost(&self, top_k: usize) -> usize {
        let s = self.summary_str(top_k);
        if s.is_empty() {
            return 0;
        }
        (self.depth + 1) * 2 + s.len() + 1
    }

    fn render_expanded(&self, top_k: usize, mut rows: Option<&mut Vec<ListRow>>) -> String {
        let mut out = String::new();
        for name in self.all_subitems_sorted() {
            out.push_str(&self.subitem_line(name));
            out.push('\n');
            if let Some(rows) = rows.as_deref_mut() {
                rows.push(list_entry_row(name, self.depth + 1));
            }
            if let Some(child) = self.children.get(name) {
                out.push_str(&child.render_subtree(top_k, rows.as_deref_mut()));
            }
        }
        out
    }

    fn render_subtree(&self, top_k: usize, mut rows: Option<&mut Vec<ListRow>>) -> String {
        if self.is_expanded {
            return self.render_expanded(top_k, rows);
        }
        let summary = self.summary_str(top_k);
        if summary.is_empty() {
            return String::new();
        }
        let indent = "  ".repeat(self.depth + 1);
        if let Some(rows) = rows.as_mut() {
            rows.push(ListRow::Summary {
                depth: self.depth + 1,
                text: summary.clone(),
            });
        }
        format!("{indent}{summary}\n")
    }
}

fn seed_depth1_children(
    root: &Path,
    root_node: &mut DirNode,
    guard: Option<&ReadPathGuard>,
    phase: &ReadGuardPhase,
    cancel: &CancellationToken,
) -> bool {
    let walker = list_dir_walk_builder_with_guard(root, guard.cloned(), phase.clone())
        .max_depth(Some(1))
        .build();
    let mut seed_count: usize = 0;
    for entry in walker {
        if cancel.is_cancelled() {
            return false;
        }
        let Ok(entry) = entry else { continue };
        if entry.depth() != 1 {
            continue;
        }
        if blocked_with_guard(guard, phase, entry.path()) {
            continue;
        }
        let Some(ft) = entry.file_type() else {
            continue;
        };
        let Some(name) = entry.file_name().to_str() else {
            continue;
        };
        seed_count += 1;
        if seed_count > MAX_SEED_ITEMS {
            return true;
        }
        root_node.add_item(&[name], ft.is_dir());
    }
    false
}

fn build_tree_with_guard(
    root: &Path,
    guard: Option<&ReadPathGuard>,
    phase: &ReadGuardPhase,
    cancel: &CancellationToken,
) -> (DirNode, bool) {
    let mut root_node = DirNode::new(0);
    let seed_truncated = seed_depth1_children(root, &mut root_node, guard, phase, cancel);
    let walker = list_dir_walk_builder_with_guard(root, guard.cloned(), phase.clone()).build();
    let mut item_count: usize = 0;
    let mut walk_truncated = false;
    for entry in walker {
        if cancel.is_cancelled() {
            break;
        }
        let Ok(entry) = entry else { continue };
        let Some(ft) = entry.file_type() else {
            continue;
        };
        if entry.depth() <= 1 {
            continue;
        }
        if blocked_with_guard(guard, phase, entry.path()) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(root) else {
            continue;
        };
        let parts: Vec<&str> = rel.iter().filter_map(|c| c.to_str()).collect();
        if parts.is_empty() {
            continue;
        }
        item_count += 1;
        if item_count > MAX_GLOBAL_ITEMS {
            walk_truncated = true;
            break;
        }
        root_node.add_item(&parts, ft.is_dir());
    }
    root_node.sort_recursive();
    (root_node, seed_truncated || walk_truncated)
}

fn budget_expand(
    root: &mut DirNode,
    max_chars: usize,
    top_k: usize,
    truncated: bool,
    truncation_notice: &str,
) -> (String, Vec<ListRow>) {
    let cutoff_msg = if truncated {
        format!(
            "\nNote: there are more than {MAX_GLOBAL_ITEMS} items in the directory, \
             so not all files may be shown.\n"
        )
    } else {
        String::new()
    };
    if root.files.is_empty() && root.subdirs.is_empty() {
        let mut out = String::new();
        let mut rows = Vec::new();
        push_notice(&mut out, &mut rows, &cutoff_msg);
        return (out, rows);
    }
    root.is_expanded = true;
    let root_expanded = root.render_expanded(top_k, None);
    if root_expanded.len() > max_chars {
        let (mut out, mut rows) = render_truncated_root(root, max_chars, top_k, truncation_notice);
        push_notice(&mut out, &mut rows, &cutoff_msg);
        return (out, rows);
    }
    let mut remaining = max_chars - root_expanded.len();
    let mut queue: VecDeque<Vec<String>> = VecDeque::new();
    for name in &root.subdirs {
        queue.push_back(vec![name.clone()]);
    }
    while let Some(node_path) = queue.pop_front() {
        let Some(node) = navigate_mut(root, &node_path) else {
            continue;
        };
        node.is_expanded = true;
        let expanded = node.render_expanded(top_k, None);
        let summary_cost = node.summary_char_cost(top_k);
        if expanded.len() > remaining + summary_cost {
            node.is_expanded = false;
            continue;
        }
        remaining += summary_cost;
        remaining -= expanded.len();
        let child_names: Vec<String> = node.subdirs.clone();
        for child_name in child_names {
            let mut child_path = node_path.clone();
            child_path.push(child_name);
            queue.push_back(child_path);
        }
    }
    let mut rows = Vec::new();
    let mut out = root.render_expanded(top_k, Some(&mut rows));
    push_notice(&mut out, &mut rows, &cutoff_msg);
    (out, rows)
}

fn navigate_mut<'a>(root: &'a mut DirNode, path: &[String]) -> Option<&'a mut DirNode> {
    let mut node = root;
    for key in path {
        node = node.children.get_mut(key)?;
    }
    Some(node)
}

fn render_truncated_root(
    root: &DirNode,
    max_chars: usize,
    top_k: usize,
    notice: &str,
) -> (String, Vec<ListRow>) {
    let mut out = String::new();
    let mut rows = Vec::new();
    let mut remaining = max_chars;
    let child_summary_indent = "  ".repeat(root.depth + 2);
    for name in root.all_subitems_sorted() {
        let mut chunk = root.subitem_line(name);
        chunk.push('\n');
        let child_summary = root.children.get(name).and_then(|child| {
            let summary = child.summary_str(top_k);
            (!summary.is_empty()).then_some(summary)
        });
        if let Some(summary) = child_summary.as_deref() {
            chunk.push_str(&format!("{child_summary_indent}{summary}\n"));
        }
        if chunk.len() > remaining {
            break;
        }
        out.push_str(&chunk);
        remaining -= chunk.len();
        rows.push(list_entry_row(name, root.depth + 1));
        if let Some(summary) = child_summary {
            rows.push(ListRow::Summary {
                depth: root.depth + 2,
                text: summary,
            });
        }
    }
    push_notice(&mut out, &mut rows, notice);
    (out, rows)
}

fn list_entry_row(name: &str, depth: usize) -> ListRow {
    if name.ends_with('/') {
        ListRow::Directory {
            path: name.to_string(),
            depth,
        }
    } else {
        ListRow::File {
            path: name.to_string(),
            depth,
        }
    }
}

fn push_notice(out: &mut String, rows: &mut Vec<ListRow>, notice: &str) {
    if notice.is_empty() {
        return;
    }
    out.push_str(notice);
    let text = notice.trim();
    if !text.is_empty() {
        rows.push(ListRow::Notice {
            text: text.to_string(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::{
        PermissionPolicy, PermissionRule, ReadGuardPhase, ReadPathGuard, RuleAction, RuleTool,
        SessionPolicy,
    };
    use crate::tool::Tool;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn list_dir_rejects_legacy_target_directory_alias() {
        assert!(serde_json::from_value::<ListDirArgs>(serde_json::json!({
            "target_directory": "."
        }))
        .is_err());
    }

    #[tokio::test]
    async fn list_dir_skips_denied_children() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ok.txt"), "ok").unwrap();
        std::fs::write(dir.path().join("secret.txt"), "SECRET=1").unwrap();
        let policy = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Read,
            pattern: Some("**/secret.txt".into()),
        }])
        .unwrap();
        let session = SessionPolicy {
            policy,
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: crate::rules::BashEnforcement::Unrestricted,
            sandbox_available: false,
        };
        let ctx = ToolContext {
            cwd: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
            output: None,
            output_observer: None,
            workspace: None,
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
            file_read_path_mode: crate::FileReadPathMode::default(),
            file_reads: None,
            read_phase: ReadGuardPhase::Preview,
            write_guard: None,
            snapshot: None,
            image_store: None,
            changes: None,
            change_call: None,
            execution_owner: crate::ExecutionOwner {
                session_id: String::new(),
                executor_id: None,
                turn_id: None,
            },
            sandbox: crate::SandboxRequirement::NotRequired,
            acp_confirmed: false,
            files: None,
            discovery: None,
            terminal_observer: None,
            call_id: None,
            turn_id: None,
            output_pump_slot: None,
            tool_snapshot: None,
            read_only_bash: false,
            approved_shell_state: None,
            approved_shell_environment: None,
            shell_dispatch_check: None,
            home_dir: None,
        };
        let listed = ListDirTool
            .run(
                &ctx,
                ListDirArgs {
                    file_path: ".".into(),
                },
            )
            .await;
        assert!(listed.ok, "{}", listed.prompt_text);
        assert!(!listed.prompt_text.contains("secret.txt"));
        assert!(listed.prompt_text.contains("ok.txt"));
        assert!(!listed.prompt_text.contains(".env"));
    }

    #[tokio::test]
    async fn list_dir_does_not_descend_into_an_exactly_denied_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("public.txt"), "public").unwrap();
        let private = dir.path().join("private");
        std::fs::create_dir(&private).unwrap();
        std::fs::write(private.join("secret.txt"), "secret").unwrap();
        let policy = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Read,
            pattern: Some("private".into()),
        }])
        .unwrap();
        let session = SessionPolicy {
            policy,
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: crate::rules::BashEnforcement::Unrestricted,
            sandbox_available: false,
        };
        let ctx = ToolContext {
            cwd: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
            output: None,
            output_observer: None,
            workspace: None,
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
            file_read_path_mode: crate::FileReadPathMode::default(),
            file_reads: None,
            read_phase: ReadGuardPhase::Preview,
            write_guard: None,
            snapshot: None,
            image_store: None,
            changes: None,
            change_call: None,
            execution_owner: crate::ExecutionOwner {
                session_id: String::new(),
                executor_id: None,
                turn_id: None,
            },
            sandbox: crate::SandboxRequirement::NotRequired,
            acp_confirmed: false,
            files: None,
            discovery: None,
            terminal_observer: None,
            call_id: None,
            turn_id: None,
            output_pump_slot: None,
            tool_snapshot: None,
            read_only_bash: false,
            approved_shell_state: None,
            approved_shell_environment: None,
            shell_dispatch_check: None,
            home_dir: None,
        };

        let listed = ListDirTool
            .run(
                &ctx,
                ListDirArgs {
                    file_path: ".".into(),
                },
            )
            .await;

        assert!(listed.ok, "{}", listed.prompt_text);
        assert!(listed.prompt_text.contains("public.txt"));
        assert!(
            !listed.prompt_text.contains("private"),
            "{}",
            listed.prompt_text
        );
        assert!(
            !listed.prompt_text.contains("secret.txt"),
            "{}",
            listed.prompt_text
        );
    }

    #[tokio::test]
    async fn list_dir_hides_dotfiles_and_summarizes_large_dirs() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".hidden"), "x").unwrap();
        std::fs::write(dir.path().join("visible.rs"), "x").unwrap();
        let nested = dir.path().join("src");
        std::fs::create_dir(&nested).unwrap();
        for i in 0..20 {
            std::fs::write(nested.join(format!("f{i}.rs")), "x").unwrap();
        }
        let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());
        let listed = ListDirTool
            .run(
                &ctx,
                ListDirArgs {
                    file_path: ".".into(),
                },
            )
            .await;
        assert!(listed.ok, "{}", listed.prompt_text);
        assert!(listed.prompt_text.contains("visible.rs"));
        assert!(!listed.prompt_text.contains(".hidden"));
        assert!(
            listed.prompt_text.contains("src/"),
            "{}",
            listed.prompt_text
        );
        assert!(
            !listed.prompt_text.contains(".hidden"),
            "{}",
            listed.prompt_text
        );
    }

    #[tokio::test]
    async fn list_dir_summary_reports_zero_entries_for_empty_directory() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());

        let listed = ListDirTool
            .run(
                &ctx,
                ListDirArgs {
                    file_path: ".".into(),
                },
            )
            .await;

        assert!(listed.ok, "{}", listed.prompt_text);
        assert!(
            listed.summary.ends_with("(0 entries)"),
            "{}",
            listed.summary
        );
    }

    #[tokio::test]
    async fn list_dir_summary_counts_direct_directory_entries() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "a").unwrap();
        std::fs::write(dir.path().join("b.rs"), "b").unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());

        let listed = ListDirTool
            .run(
                &ctx,
                ListDirArgs {
                    file_path: ".".into(),
                },
            )
            .await;

        assert!(listed.ok, "{}", listed.prompt_text);
        assert!(
            listed.summary.ends_with("(3 entries)"),
            "{}",
            listed.summary
        );
    }

    #[tokio::test]
    async fn list_dir_summary_count_ignores_subtree_summary_lines() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("src");
        std::fs::create_dir(&nested).unwrap();
        for index in 0..400 {
            std::fs::write(
                nested.join(format!("file-{index:03}-with-a-long-name.rs")),
                "x",
            )
            .unwrap();
        }
        let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());

        let listed = ListDirTool
            .run(
                &ctx,
                ListDirArgs {
                    file_path: ".".into(),
                },
            )
            .await;

        assert!(listed.ok, "{}", listed.prompt_text);
        assert!(
            listed.prompt_text.contains("files in subtree"),
            "{}",
            listed.prompt_text
        );
        assert!(listed.summary.ends_with("(1 entry)"), "{}", listed.summary);
    }

    #[test]
    fn subtree_summary_lists_top_extensions() {
        let mut acc = DirAccum::default();
        for _ in 0..5 {
            acc.add_ext("rs");
        }
        for _ in 0..2 {
            acc.add_ext("toml");
        }
        acc.add_ext("md");
        acc.add_ext("lock");
        let summary = acc.to_summary(3);
        assert_eq!(
            summary,
            "[9 files in subtree: 5 *.rs, 2 *.toml, 1 *.lock, ...]"
        );
    }

    #[test]
    fn budget_expand_summarizes_when_child_listing_exceeds_budget() {
        let mut root = DirNode::new(0);
        for i in 0..40 {
            let name = format!("file_{i:02}_aaaaaaaaaaaaaaaa.rs");
            root.add_item(&["nested", &name], false);
        }
        root.sort_recursive();
        let (body, rows) = budget_expand(&mut root, 180, 3, false, "NOTICE");
        assert!(
            body.contains("files in subtree") && body.contains("*.rs"),
            "expected subtree summary, got: {body}"
        );
        assert!(!body.contains("file_00_aaaaaaaaaaaaaaaa.rs"), "{body}");
        assert!(rows
            .iter()
            .any(|row| matches!(row, ListRow::Summary { .. })));
        assert!(!rows.iter().any(|row| matches!(
            row,
            ListRow::File { path, .. } if path.contains("file_00_aaaaaaaaaaaaaaaa.rs")
        )));
    }

    #[tokio::test]
    async fn list_dir_native_backend_blocks_outside_workspace_and_symlinks() {
        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(outside.path().join("sub")).unwrap();
        std::fs::write(outside.path().join("sub/leak.txt"), "secret").unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), ws.path().join("link_dir")).unwrap();

        let identity =
            protocol::WorkspaceIdentity::new("native".into(), ws.path().to_path_buf(), vec![])
                .unwrap();
        let policy = crate::SessionPolicy {
            policy: crate::PermissionPolicy::compile(&crate::default_sensitive_rules()).unwrap(),
            enforce_workspace_boundary: true,
            ..crate::SessionPolicy::default()
        };
        let backend = std::sync::Arc::new(crate::NativeFileBackend::new(
            identity.clone(),
            policy.clone(),
            crate::FileOpLock::new(),
        ));
        let ctx = ToolContext::new(ws.path().to_path_buf(), CancellationToken::new())
            .with_workspace(identity)
            .with_files(backend);

        let outside_res = ListDirTool
            .run(
                &ctx,
                ListDirArgs {
                    file_path: outside.path().to_string_lossy().into_owned(),
                },
            )
            .await;
        assert!(!outside_res.ok);

        #[cfg(unix)]
        {
            let link_root_res = ListDirTool
                .run(
                    &ctx,
                    ListDirArgs {
                        file_path: "link_dir".into(),
                    },
                )
                .await;
            assert!(!link_root_res.ok);

            let link_sub_res = ListDirTool
                .run(
                    &ctx,
                    ListDirArgs {
                        file_path: "link_dir/sub".into(),
                    },
                )
                .await;
            assert!(!link_sub_res.ok);
            assert!(!link_sub_res.prompt_text.contains("leak.txt"));
        }
    }

    #[tokio::test]
    async fn list_via_backend_truncates_oversized_remote_listing() {
        struct ManyEntriesBackend(usize);

        #[async_trait]
        impl crate::backends::FileBackend for ManyEntriesBackend {
            fn authority(&self) -> crate::backends::BackendAuthorityId {
                "remote".into()
            }
            async fn resolve(
                &self,
                path: &Path,
                _intent: FileIntent,
                _op: &crate::backends::BackendOperationContext,
            ) -> crate::backends::BackendResult<crate::backends::PathIdentity> {
                Ok(crate::backends::PathIdentity {
                    authority: "remote".into(),
                    namespace: "remote".into(),
                    logical_path: path.to_path_buf(),
                    verified: path.to_string_lossy().into_owned(),
                })
            }
            async fn read_text(
                &self,
                _path: &crate::backends::PathIdentity,
                _op: &crate::backends::BackendOperationContext,
            ) -> crate::backends::BackendResult<crate::backends::TextSnapshot> {
                Err(crate::backends::BackendError::unsupported("unused"))
            }
            async fn read_binary(
                &self,
                _path: &crate::backends::PathIdentity,
                _op: &crate::backends::BackendOperationContext,
            ) -> crate::backends::BackendResult<Vec<u8>> {
                Err(crate::backends::BackendError::unsupported("unused"))
            }
            async fn list_dir(
                &self,
                path: &crate::backends::PathIdentity,
                _op: &crate::backends::BackendOperationContext,
            ) -> crate::backends::BackendResult<Vec<crate::backends::DirectoryEntry>> {
                Ok((0..self.0)
                    .map(|i| crate::backends::DirectoryEntry {
                        path: path
                            .logical_path
                            .join(format!("very_long_entry_name_{i:05}.txt")),
                        kind: crate::backends::DirectoryEntryKind::File,
                    })
                    .collect())
            }
            async fn write_text(
                &self,
                _path: &crate::backends::PathIdentity,
                _text: &str,
                _precondition: crate::backends::WritePrecondition,
                _op: &crate::backends::BackendOperationContext,
            ) -> crate::backends::BackendResult<crate::backends::WriteReceipt> {
                Err(crate::backends::BackendError::unsupported("unused"))
            }
        }

        let ctx = ToolContext::new(
            std::path::PathBuf::from("/remote"),
            CancellationToken::new(),
        )
        .with_files(std::sync::Arc::new(ManyEntriesBackend(600)));
        let res = ListDirTool
            .run(
                &ctx,
                ListDirArgs {
                    file_path: ".".into(),
                },
            )
            .await;
        assert!(res.ok);
        assert!(res.prompt_text.len() <= DEFAULT_MAX_OUTPUT_CHARS);
        assert!(res.summary.contains("(truncated)"));
        let Some(ToolDisplayData::List(display)) = res.display else {
            panic!("expected ListDisplay");
        };
        assert!(display.truncated);
        assert_eq!(display.entry_count, 600);
    }

    #[tokio::test]
    async fn list_dir_failure_summaries_include_path_and_reason() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_path_buf();
        std::fs::write(cwd.join("plain.txt"), "hello").unwrap();
        let link_target = cwd.join("target_dir");
        std::fs::create_dir(&link_target).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&link_target, cwd.join("link_dir")).unwrap();

        let ctx = ToolContext::new(cwd.clone(), CancellationToken::new());

        let missing = ListDirTool
            .run(
                &ctx,
                ListDirArgs {
                    file_path: "src/nope".into(),
                },
            )
            .await;
        assert!(!missing.ok);
        assert_eq!(missing.summary, "src/nope (not a directory)");

        let file_res = ListDirTool
            .run(
                &ctx,
                ListDirArgs {
                    file_path: "plain.txt".into(),
                },
            )
            .await;
        assert!(!file_res.ok);
        assert_eq!(file_res.summary, "plain.txt (not a directory)");

        #[cfg(unix)]
        {
            let sym_res = ListDirTool
                .run(
                    &ctx,
                    ListDirArgs {
                        file_path: "link_dir".into(),
                    },
                )
                .await;
            assert!(!sym_res.ok);
            assert_eq!(sym_res.summary, "link_dir (symlink)");
        }

        let session = crate::rules::SessionPolicy {
            policy: crate::rules::PermissionPolicy::compile(&[crate::rules::PermissionRule {
                action: crate::rules::RuleAction::Deny,
                tool: crate::rules::RuleTool::Read,
                pattern: Some("private/*".into()),
            }])
            .unwrap(),
            ..crate::rules::SessionPolicy::default()
        };
        let guarded_ctx = ToolContext::new(cwd.clone(), CancellationToken::new())
            .with_guards(Some(ReadPathGuard::from_policy(&session, cwd)), None);
        let denied = ListDirTool
            .run(
                &guarded_ctx,
                ListDirArgs {
                    file_path: "private/sub".into(),
                },
            )
            .await;
        assert!(!denied.ok);
        assert_eq!(denied.summary, "private/sub (permission denied)");
    }
}
